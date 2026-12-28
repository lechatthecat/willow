#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! End-to-end scalar ABI contract and deterministic adapter scaling evidence.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use willow_compiler::BuildMode;
use willow_compiler::project::ProjectManifest;
use willow_compiler::rust_bridge_ir::{RustBridgeSymbol, Scalar, wrappers};
use willow_compiler::toolchain::rust_bridge_build::{BridgeOptions, build_bridge};

static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
struct Fixture {
    temp: PathBuf,
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let temp = std::env::temp_dir().join(format!(
            "willow-scalar-bridge-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let root = temp.join("project with spaces");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_bridge/path");
        for file in [
            "project.toml",
            "src/native.rs",
            "native/Cargo.toml",
            "native/src/lib.rs",
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::copy(source.join(file), root.join(file)).unwrap();
        }
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(temp.join("home")).unwrap();
        Self { temp, root }
    }
    fn sources(&self, willow: &str, rust: &str) {
        fs::write(self.root.join("src/main.wi"), willow).unwrap();
        fs::write(self.root.join("src/native.rs"), rust).unwrap();
    }
    fn bind_input_lease_probe(&self) {
        let entry = self.root.join("src/main.wi");
        let snapshot = willow_compiler::CompilerSession::new(
            entry.to_str().unwrap(),
            "",
            &willow_compiler::CompilerOptions::debug(),
            Some(self.root.clone()),
        )
        .analysis_with_emitter(&mut willow_compiler::diagnostics::HumanEmitter)
        .unwrap();
        let make = snapshot
            .semantic
            .rust_bridges
            .iter()
            .find(|s| s.willow_function == "make" || s.willow_function.ends_with("::make"))
            .unwrap();
        let Scalar::Opaque(tag) = &make.output_type else {
            panic!("expected opaque input");
        };
        let path = self.root.join("src/native.rs");
        let source = fs::read_to_string(&path).unwrap().replace(
            "crate::opaque_tags::Input>",
            &format!("crate::opaque_tags::{tag}>"),
        );
        fs::write(path, source).unwrap();
    }
    fn command(&self, args: &[&str]) -> Output {
        self.command_env(args, &[])
    }
    fn command_env(&self, args: &[&str], environment: &[(&str, &str)]) -> Output {
        let original_home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .unwrap();
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.root)
            .args(args)
            .envs(environment.iter().copied())
            .env("WILLOW_KEEP_OBJECT", "1")
            .env("HOME", self.temp.join("home"))
            .env("USERPROFILE", self.temp.join("home"))
            .env(
                "RUSTUP_HOME",
                std::env::var_os("RUSTUP_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(&original_home).join(".rustup")),
            )
            .env(
                "CARGO_HOME",
                std::env::var_os("CARGO_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(&original_home).join(".cargo")),
            )
            .output()
            .unwrap()
    }
    /// Resolve and download the project's registry dependencies online, so
    /// the later `--offline` commands do not depend on another test (or CI
    /// lane) having filled the shared cargo cache first.
    fn fetch_dependencies(&self) {
        self.successful(&["run"]);
    }
    fn successful(&self, args: &[&str]) -> Output {
        let output = self.command(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp);
    }
}
const ADD: &str = "pub fn add(a: i64, b: i64) -> i64 { a + b }";
const DECL: &str = "import native::add;";

fn native_symbols(path: &Path, source: &str) -> Vec<RustBridgeSymbol> {
    let f = Fixture::new();
    f.sources("import native; fn main() {}", source);
    let entry = f.root.join("src/main.wi");
    let snapshot = willow_compiler::CompilerSession::new(
        entry.to_str().unwrap(),
        "",
        &willow_compiler::CompilerOptions::debug(),
        Some(f.root.clone()),
    )
    .analysis_with_emitter(&mut willow_compiler::diagnostics::HumanEmitter)
    .unwrap();
    let mut symbols = snapshot.semantic.rust_bridges;
    for symbol in &mut symbols {
        if let Some(native) = &mut symbol.native {
            native.source_path = path.to_owned();
        }
    }
    symbols
}

fn reviewed_rust(source: &str) -> String {
    if source.contains("#[willow::assume(no_block)]") {
        return source.to_owned();
    }
    source
        .replace("pub fn ", "#[willow::assume(no_block)] pub fn ")
        .replace("pub struct ", "#[willow::assume(no_block)] pub struct ")
}

#[test]
fn scalar_values_void_namespace_and_indirect_calls() {
    // Ten independent executable perspectives: integer result/sign/limits,
    // float argument/result, both booleans, void, namespace, function value.
    for (name, willow, rust, expected) in [
        (
            "add",
            format!("{DECL} fn main() {{ println(add(20, 22)); }}"),
            ADD,
            "42\n",
        ),
        (
            "negative",
            format!("{DECL} fn main() {{ println(add(-50, 8)); }}"),
            ADD,
            "-42\n",
        ),
        (
            "i64_boundary",
            format!("{DECL} fn main() {{ println(add(9223372036854775806, 1)); }}"),
            ADD,
            "9223372036854775807\n",
        ),
        (
            "float",
            "import native::half; fn main() { println(half(5.0) == 2.5); }".into(),
            "pub fn half(x: f64) -> f64 { x / 2.0 }",
            "true\n",
        ),
        (
            "bool_true",
            "import native::invert; fn main() { println(invert(false)); }".into(),
            "pub fn invert(x: bool) -> bool { !x }",
            "true\n",
        ),
        (
            "bool_false",
            "import native::invert; fn main() { println(invert(true)); }".into(),
            "pub fn invert(x: bool) -> bool { !x }",
            "false\n",
        ),
        (
            "void",
            "import native::touch; fn main() { touch(); println(42); }".into(),
            "pub fn touch() {}",
            "42\n",
        ),
        (
            "explicit_void",
            "import native::touch; fn main() { touch(); println(42); }".into(),
            "pub fn touch() {}",
            "42\n",
        ),
        (
            "namespace",
            "import native as math; fn main() { println(math::add(20, 22)); }".into(),
            ADD,
            "42\n",
        ),
        (
            "indirect",
            format!("{DECL} fn main() {{ let f = add; println(f(20, 22)); }}"),
            ADD,
            "42\n",
        ),
    ] {
        let f = Fixture::new();
        f.sources(&willow, rust);
        let result = f.successful(&["run", "--offline"]);
        assert_eq!(String::from_utf8_lossy(&result.stdout), expected, "{name}");
    }
}

#[test]
fn check_build_and_frozen_reuse_preserve_authoritative_locks() {
    let f = Fixture::new();
    f.sources(
        &format!("{DECL} fn main() {{ println(add(20, 22)); }}"),
        ADD,
    );
    f.successful(&["check", "--offline"]);
    f.successful(&["build", "--offline", "-o", "app"]);
    let cargo = fs::read(f.root.join(".willow/rust/Cargo.lock")).unwrap();
    let project = fs::read(f.root.join("project.lock")).unwrap();
    let output = f.successful(&["run", "--frozen"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
    assert_eq!(
        cargo,
        fs::read(f.root.join(".willow/rust/Cargo.lock")).unwrap()
    );
    assert_eq!(project, fs::read(f.root.join("project.lock")).unwrap());
}

#[test]
fn missing_symbols_and_rust_signature_mismatches_are_diagnostics() {
    for (name, rust) in [
        ("missing", "pub fn other() {}"),
        (
            "argument_type",
            "pub fn add(a: f64, b: f64) -> i64 { (a + b) as i64 }",
        ),
        (
            "return_type",
            "pub fn add(a: i64, b: i64) -> f64 { (a + b) as f64 }",
        ),
        ("arity", "pub fn add(a: i64) -> i64 { a }"),
    ] {
        let f = Fixture::new();
        f.sources(
            &format!("{DECL} fn main() {{ let result: i64 = add(20, 22); println(result); }}"),
            rust,
        );
        let output = f.command(&["build", "--offline", "-o", "app"]);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{name}");
        assert!(error.contains("error"), "{name}: {error}");
        assert!(!f.root.join("app").exists());
        assert!(!f.root.join("app.exe").exists());
    }
}

#[test]
fn removed_extern_declarations_always_report_module_migration() {
    for (name, declaration) in [
        ("i128_parameter", "extern rust { fn bad(x: i128); }"),
        ("usize_parameter", "extern rust { fn bad(x: usize); }"),
        ("f32_return", "extern rust { fn bad() -> f32; }"),
        (
            "raw_module_namespace",
            "extern rust native::module { fn bad(); }",
        ),
        ("reserved_namespace", "extern rust std { fn bad(); }"),
        ("object_parameter", "extern rust { fn bad(x: Object); }"),
        (
            "array_parameter",
            "extern rust { fn bad(x: Array<Option<i64>>); }",
        ),
        ("void_parameter", "extern rust { fn bad(x: void); }"),
        ("reference_parameter", "extern rust { fn bad(x: &i64); }"),
        ("object_return", "extern rust { fn bad() -> Object; }"),
        ("duplicate", "extern rust { fn bad(); fn bad(); }"),
        ("local_collision", "extern rust { fn bad(); } fn bad() {}"),
        ("body_forbidden", "extern rust { fn bad() {} }"),
        ("missing_semicolon", "extern rust { fn bad() }"),
        ("missing_brace", "extern rust { fn bad();"),
        ("main_forbidden", "extern rust { fn main(); }"),
    ] {
        let f = Fixture::new();
        f.sources(&format!("{declaration} fn main() {{}}"), "pub fn bad() {}");
        let output = f.command(&["check", "--offline"]);
        assert!(!output.status.success(), "{name}: declaration was accepted");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("rust_module_migration_required")
                && error.contains("import")
                && error.contains("src/"),
            "{name}: {error}"
        );
    }
}

#[test]
fn rust_panic_stops_before_continuation_without_crossing_ffi() {
    let f = Fixture::new();
    f.sources(
        "import native::fail; fn main() { fail(); println(987654321); }",
        "pub fn fail() { panic!(\"bridge panic fixture\"); }",
    );
    let output = f.command(&["run", "--offline"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.contains("RustPanic"), "{error}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("987654321"));
    assert!(
        !error.contains("panic in a function that cannot unwind"),
        "{error}"
    );
}

#[test]
fn scheduler_task_routes_foreign_call_and_continues() {
    let f = Fixture::new();
    f.sources(
        "import native::touch; fn main() { touch(); println(987654321); }",
        "pub fn touch() { assert!(std::thread::current().name().unwrap_or(\"\").starts_with(\"willow-rust-blocking\")); }",
    );
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "987654321\n");
}

#[test]
fn bindings_include_project_identity_namespace_and_signature() {
    let original = RustBridgeSymbol::new("add".into(), vec![Scalar::I64, Scalar::I64], Scalar::I64);
    let a = original.bind("project-a");
    assert_eq!(a.abi_symbol, original.bind("project-a").abi_symbol);
    assert_ne!(a.abi_symbol, original.bind("project-b").abi_symbol);
    assert_ne!(
        a.abi_symbol,
        RustBridgeSymbol::new(
            "math::add".into(),
            vec![Scalar::I64, Scalar::I64],
            Scalar::I64
        )
        .bind("project-a")
        .abi_symbol
    );
    assert_ne!(
        a.abi_symbol,
        RustBridgeSymbol::new("add".into(), vec![Scalar::F64, Scalar::F64], Scalar::I64)
            .bind("project-a")
            .abi_symbol
    );
    assert_ne!(
        a.abi_symbol,
        RustBridgeSymbol::new("add".into(), vec![Scalar::I64, Scalar::I64], Scalar::F64)
            .bind("project-a")
            .abi_symbol
    );
}

#[test]
fn adapter_counts_scale_once_per_declaration() {
    let mut previous = None;
    for count in [16, 64, 256, 1024] {
        let symbols: Vec<_> = (0..count)
            .map(|i| {
                RustBridgeSymbol::new(
                    format!("f{i:04}"),
                    vec![Scalar::I64, Scalar::Bool],
                    Scalar::F64,
                )
                .bind("fixture")
            })
            .collect();
        let source = wrappers(&symbols, Path::new("ffi.rs"), 1);
        assert_eq!(source.matches("#[unsafe(no_mangle)]").count(), count);
        assert_eq!(source.matches("let adapter:").count(), count);
        // The three shared blocking catches are emitted once. The lock-policy
        // tests live out of line, so the embedded source carries none of theirs.
        assert_eq!(
            source.matches("std::panic::catch_unwind").count(),
            count + 3
        );
        assert_eq!(source.matches("mod willow_sync {").count(), 1);
        assert_eq!(source.matches("pub fn recover_lock<").count(), 1);
        assert_eq!(source.matches("pub fn recover_try_lock<").count(), 1);
        assert_eq!(source.matches("BridgeRegion::enter()").count(), 2);
        assert_eq!(source.matches("struct BridgeRegion").count(), 1);
        let one = wrappers(&symbols[..1], Path::new("ffi.rs"), 1).len();
        let two = wrappers(
            &[symbols[0].clone(), symbols[0].clone()],
            Path::new("ffi.rs"),
            1,
        )
        .len();
        let bytes_per_wrapper = two - one;
        assert_eq!(source.len(), one + bytes_per_wrapper * (count - 1));
        if let Some(previous) = previous {
            assert_eq!(bytes_per_wrapper, previous);
        }
        previous = Some(bytes_per_wrapper);
        eprintln!(
            "rust_scalar_wrappers declarations={count} wrappers={count} generated_bytes={} bytes_per_wrapper={bytes_per_wrapper}",
            source.len()
        );
    }
}

#[test]
fn abi_revision_mismatch_is_rejected_before_cargo() {
    let f = Fixture::new();
    let manifest = ProjectManifest::load(&f.root.join("project.toml")).unwrap();
    let mut options = BridgeOptions::new(BuildMode::Debug).unwrap();
    options.cache_root = f.temp.join("cache");
    options.offline = true;
    f.sources(&format!("{DECL} fn main() {{}}"), ADD);
    options.symbols = native_symbols(&f.root.join("src/native.rs"), ADD)
        .into_iter()
        .map(|s| s.bind("fixture"))
        .collect();
    let built = build_bridge(&manifest, &f.root, &options, false)
        .unwrap()
        .unwrap();
    let archive = built.staticlib.clone().unwrap();
    let before = fs::read(&archive).unwrap();
    let generated = fs::read_to_string(built.directory.join("src/lib.rs")).unwrap();
    assert!(!generated.contains(env!("CARGO_MANIFEST_DIR")));
    assert_eq!(
        fs::read(built.directory.join("src/willow_bridge_abi.rs")).unwrap(),
        include_bytes!("../crates/willow_abi/src/ffi.rs")
    );
    drop(built);
    options.cargo = f.temp.join("must-not-execute-cargo");
    options.abi_revision = "999999".into();
    let error = build_bridge(&manifest, &f.root, &options, false).unwrap_err();
    assert!(
        format!("{error:#}").contains("rust_bridge_abi_mismatch"),
        "{error:#}"
    );
    assert_eq!(before, fs::read(archive).unwrap());
}

#[test]
fn namespaced_function_value_executes() {
    let f = Fixture::new();
    f.sources(
        "import native as math; import helpers as wi; import nested::other as other; fn main() { let operation = math::add; let willow = wi::add; let nested = other::add; println(operation(20, 22)); println(willow(20, 22)); println(nested(20, 22)); }",
        ADD,
    );
    fs::write(
        f.root.join("src/helpers.wi"),
        "pub fn add(a: i64, b: i64) -> i64 { return a - b; }",
    )
    .unwrap();
    fs::create_dir_all(f.root.join("src/nested")).unwrap();
    fs::write(
        f.root.join("src/nested/other.wi"),
        "pub fn add(a: i64, b: i64) -> i64 { return a * b; }",
    )
    .unwrap();
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n-2\n440\n");
}

#[test]
fn direct_and_indirect_foreign_calls_are_rejected_under_mutex_lock() {
    for (name, declaration, binding, call) in [
        ("plain_direct", "import native::touch;", "", "touch()"),
        (
            "namespace_direct",
            "import native as math;",
            "",
            "math::touch()",
        ),
        (
            "plain_indirect",
            "import native::touch;",
            "let operation = touch;",
            "operation()",
        ),
        (
            "namespace_indirect",
            "import native as math;",
            "let operation = math::touch;",
            "operation()",
        ),
    ] {
        let f = Fixture::new();
        f.sources(&format!("{declaration} fn main() {{ let m = Mutex::new(0); {binding} lock m as value {{ {call}; }} }}"), "pub fn touch() {}");
        let output = f.command(&["check", "--offline"]);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{name}: lock-held foreign call accepted"
        );
        // Indirect forms call a waiting function value.
        assert!(error.contains("E2604"), "{name}: {error}");
    }
}

#[test]
fn imported_modules_keep_same_named_bridge_declarations_distinct() {
    for differing_signature in [false, true] {
        let f = Fixture::new();
        f.sources("import first; import second; fn main() { println(first::answer()); println(second::answer()); }", "");
        fs::write(
            f.root.join("src/first.wi"),
            "import first_native::identity; pub fn answer() -> i64 { return identity(42); }",
        )
        .unwrap();
        fs::write(
            f.root.join("src/first_native.rs"),
            "pub fn identity(value:i64)->i64 {value}",
        )
        .unwrap();
        let (willow, rust) = if differing_signature {
            (
                "import second_native::identity; pub fn answer() -> bool { return identity(2.5) == 2.5; }",
                "pub fn identity(value:f64)->f64 {value}",
            )
        } else {
            (
                "import second_native::identity; pub fn answer() -> i64 { return identity(43); }",
                "pub fn identity(value:i64)->i64 {value}",
            )
        };
        fs::write(f.root.join("src/second.wi"), willow).unwrap();
        fs::write(f.root.join("src/second_native.rs"), rust).unwrap();
        let output = f.successful(&["run", "--offline"]);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            if differing_signature {
                "42\ntrue\n"
            } else {
                "42\n43\n"
            }
        );
    }
}

#[test]
fn mixed_scalar_arguments_cross_register_and_stack_abi_boundaries() {
    let f = Fixture::new();
    // Nine integers and nine floating-point values overflow native argument
    // register banks on each supported ABI; bool crosses the boundary too.
    let params: Vec<_> = (0..9)
        .flat_map(|i| [format!("n{i}: i64"), format!("f{i}: f64")])
        .chain(["flag: bool".into()])
        .collect();
    let args: Vec<_> = (0..9)
        .flat_map(|i| [(i + 1).to_string(), format!("{}.5", i + 1)])
        .chain(["true".into()])
        .collect();
    let sum = (0..9)
        .map(|i| format!("n{i} as f64 + f{i}"))
        .collect::<Vec<_>>()
        .join(" + ");
    f.sources(
        &format!(
            "import native::mixed; fn main() {{ println(mixed({}) == 95.5); }}",
            args.join(", ")
        ),
        &format!(
            "pub fn mixed({}) -> f64 {{ {sum} + if flag {{ 1.0 }} else {{ 0.0 }} }}",
            params.join(", ")
        ),
    );
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n");
}

#[test]
fn rust_panic_payload_drop_is_not_executed_at_ffi_boundary() {
    let f = Fixture::new();
    f.reviewed_sources(
        r#"import native::fail; fn main() { fail(); println(987654321); }"#,
        r#"
        struct Payload;
        impl Drop for Payload {
            fn drop(&mut self) {
                eprintln!("PAYLOAD_DROP_MUST_NOT_RUN");
                panic!("payload destructor panic");
            }
        }
        pub fn fail() { std::panic::panic_any(Payload); }
    "#,
    );
    let output = f.command(&["run", "--offline"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(error.contains("RustPanic"), "{error}");
    assert!(!error.contains("PAYLOAD_DROP_MUST_NOT_RUN"), "{error}");
    assert!(
        !error.contains("panic in a destructor during cleanup"),
        "{error}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("987654321"));
}

#[test]
fn ai_snapshot_exposes_scalar_signature_symbol_and_foreign_effects() {
    let f = Fixture::new();
    f.sources(
        &format!("{DECL} fn main() {{ println(add(20, 22)); }}"),
        ADD,
    );
    let entry = f.root.join("src/main.wi");
    let snapshot = willow_compiler::CompilerSession::new(
        entry.to_str().unwrap(),
        "",
        &willow_compiler::CompilerOptions::debug(),
        Some(f.root.clone()),
    )
    .analysis_with_emitter(&mut willow_compiler::diagnostics::HumanEmitter)
    .unwrap();
    snapshot.validate().unwrap();
    assert_eq!(snapshot.semantic.rust_bridges.len(), 1);
    let symbol = &snapshot.semantic.rust_bridges[0];
    assert!(
        symbol.willow_function.ends_with("::native::add"),
        "{}",
        symbol.willow_function
    );
    assert_eq!(symbol.input_types, [Scalar::I64, Scalar::I64]);
    assert_eq!(symbol.output_type, Scalar::I64);
    assert!(symbol.abi_symbol.starts_with("__willow_rust_"));
    assert!(!symbol.rust_crate.is_empty());
    assert_ne!(symbol.effects & u16::from(willow_abi::ffi::FOREIGN_CALL), 0);
    for effect in [
        willow_abi::RuntimeEffects::MAY_PANIC,
        willow_abi::RuntimeEffects::MAY_SUSPEND,
        willow_abi::RuntimeEffects::MAY_ALLOCATE,
    ] {
        assert_ne!(symbol.effects & effect.bits(), 0);
    }
    let restored: willow_compiler::ai::Snapshot =
        serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
    assert_eq!(
        restored.semantic.rust_bridges[0].abi_symbol,
        symbol.abi_symbol
    );
}

#[test]
fn independent_project_archives_keep_same_named_rust_functions_distinct() {
    let first = Fixture::new();
    let second = Fixture::new();
    first.sources("fn main() {}", ADD);
    second.sources(
        "fn main() {}",
        "pub fn add(a: i64, b: i64) -> i64 { a - b }",
    );
    let first_symbol = native_symbols(&first.root.join("src/native.rs"), ADD)
        .remove(0)
        .bind(first.root.to_str().unwrap());
    let second_rust = fs::read_to_string(second.root.join("src/native.rs")).unwrap();
    let second_symbol = native_symbols(&second.root.join("src/native.rs"), &second_rust)
        .remove(0)
        .bind(second.root.to_str().unwrap());
    assert_ne!(first_symbol.abi_symbol, second_symbol.abi_symbol);
    let mut options = BridgeOptions::new(BuildMode::Debug).unwrap();
    options.offline = true;
    options.cache_root = first.temp.join("bridge-cache");
    options.symbols = vec![first_symbol.clone()];
    let toolchain = willow_compiler::toolchain::rust_bridge_build::RustToolchain::detect(
        options.cargo.clone(),
        options.rustc.clone(),
        &first.root,
    )
    .unwrap();
    let manifest = ProjectManifest::load(&first.root.join("project.toml")).unwrap();
    let first_build = build_bridge(&manifest, &first.root, &options, false)
        .unwrap()
        .unwrap();
    options.cache_root = second.temp.join("bridge-cache");
    options.symbols = vec![second_symbol.clone()];
    let manifest = ProjectManifest::load(&second.root.join("project.toml")).unwrap();
    let second_build = build_bridge(&manifest, &second.root, &options, false)
        .unwrap()
        .unwrap();
    // Inspect the actual archive index, not just the IR's chosen name.
    use sha2::{Digest, Sha256};
    for (build, fixture, symbol) in [
        (&first_build, &first, &first_symbol),
        (&second_build, &second, &second_symbol),
    ] {
        let bytes = fs::read(build.staticlib.as_ref().unwrap()).unwrap();
        let archive = object::read::archive::ArchiveFile::parse(&*bytes).unwrap();
        let prefix = format!(
            "__willow_rust_{}_add_",
            Sha256::digest(fixture.root.to_str().unwrap().as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let names: Vec<_> = archive
            .symbols()
            .unwrap()
            .unwrap()
            .map(|symbol| {
                let symbol = symbol.unwrap();
                let name = std::str::from_utf8(symbol.name()).unwrap();
                if cfg!(target_vendor = "apple") {
                    name.strip_prefix('_').unwrap_or(name)
                } else {
                    name
                }
            })
            .filter(|name| name.starts_with("__willow_rust_"))
            .collect();
        assert_eq!(names, [symbol.abi_symbol.as_str()]);
        let suffix = names[0]
            .strip_prefix(&prefix)
            .expect("required bridge-package hash and readable symbol");
        assert_eq!(suffix.len(), 64);
        assert!(suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    let driver = first.temp.join("archive_driver.rs");
    // These runtime stubs isolate adapter/archive symbol identity. The Willow
    // runtime's scheduler and panic behavior are exercised by separate tests.
    fs::write(
        &driver,
        format!(
            r#"
        unsafe extern "C" {{
            #[link_name = "{}"] fn first(a: i64, b: i64) -> i64;
            #[link_name = "{}"] fn second(a: i64, b: i64) -> i64;
        }}
        #[unsafe(no_mangle)]
        pub extern "C" fn willow_rust_bridge_enter(revision: u32) {{ assert_eq!(revision, {}); }}
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn willow_rust_bridge_run(context: usize, invoke: unsafe extern "C" fn(usize, u32) -> usize, _: unsafe extern "C" fn(usize)) -> usize {{ unsafe {{ invoke(context, 0) }} }}
        #[unsafe(no_mangle)]
        pub extern "C" fn willow_rust_bridge_fail(_: *const u8, _: usize) {{ std::process::abort() }}
        #[unsafe(no_mangle)]
        pub extern "C" fn willow_rust_bridge_region_enter() -> u32 {{ 0 }}
        #[unsafe(no_mangle)]
        pub extern "C" fn willow_rust_bridge_region_exit(_: u32) {{}}
        #[unsafe(no_mangle)]
        pub extern "C" fn willow_rust_bridge_panic() -> ! {{ std::process::abort() }}
        #[unsafe(no_mangle)]
        pub extern "C" fn willow_rust_bridge_handle_error(_: u32, _: u64) -> ! {{ std::process::abort() }}
        #[unsafe(no_mangle)]
        pub extern "C" fn willow_rust_bridge_panic_message(_: *const u8, _: usize) -> ! {{ std::process::abort() }}
        fn main() {{
            let (a, b) = unsafe {{ (first(20, 22), second(20, 22)) }};
            assert_eq!(a, 42);
            assert_eq!(b, -2);
            println!("{{a}} {{b}}");
        }}
    "#,
            first_symbol.abi_symbol,
            second_symbol.abi_symbol,
            willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION
        ),
    )
    .unwrap();
    let executable = first
        .temp
        .join(format!("archive_driver{}", std::env::consts::EXE_SUFFIX));
    let mut command = Command::new(&toolchain.rustc);
    command
        .arg("--edition=2024")
        .arg(&driver)
        .arg("-o")
        .arg(&executable);
    for archive in [
        first_build.staticlib.as_ref().unwrap(),
        second_build.staticlib.as_ref().unwrap(),
    ] {
        let mut argument = std::ffi::OsString::from("link-arg=");
        argument.push(archive);
        command.arg("-C").arg(argument);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "archive driver link: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = Command::new(&executable).output().unwrap();
    assert!(
        output.status.success(),
        "archive driver run: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42 -2\n");
}

#[test]
fn imported_foreign_call_is_rejected_under_mutex_lock() {
    let f = Fixture::new();
    f.sources("import foreign; fn main() { let m = Mutex::new(0); lock m as value { foreign::touch(); } }", "pub fn touch() {}");
    fs::write(
        f.root.join("src/foreign.wi"),
        "import native; pub fn touch() { native::touch(); }",
    )
    .unwrap();
    let output = f.command(&["check", "--offline"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "imported lock-held foreign call accepted"
    );
    assert!(error.contains("E2604"), "{error}");
}

#[test]
fn indirect_bool_uses_c_abi_in_debug_and_release() {
    for release in [false, true] {
        let f = Fixture::new();
        f.sources("import native::invert; import native::choose; fn main() { let invert_fn = invert; let choose_fn = choose; println(invert_fn(false)); println(invert_fn(true)); println(choose_fn(false, 42, 2.5) == 2.5); println(choose_fn(true, 42, 2.5) == 42.0); }",
            "pub fn invert(value: bool) -> bool { !value } pub fn choose(value: bool, a: i64, b: f64) -> f64 { if value { a as f64 } else { b } }");
        let args: &[&str] = if release {
            &["run", "--offline", "--release"]
        } else {
            &["run", "--offline"]
        };
        let output = f.successful(args);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "true\nfalse\ntrue\ntrue\n"
        );
    }
}

#[test]
fn boolean_abi_shims_are_emitted_once_per_declaration() {
    use object::{Object, ObjectSymbol};
    for count in [8, 32, 128] {
        let f = Fixture::new();
        let declarations: String = (0..count)
            .map(|i| format!("import native::b{i:04};\n"))
            .collect();
        let rust: String = (0..count)
            .map(|i| format!("pub fn b{i:04}(value: bool) -> bool {{ !value }}\n"))
            .collect();
        f.sources(&format!("{declarations} import native::add; fn main() {{ println(b0000(false)); println(add(20, 22)); }}"), &format!("{rust} {ADD}"));
        f.successful(&["build", "--offline", "-o", "app"]);
        let extension = if cfg!(all(windows, target_env = "msvc")) {
            "obj"
        } else {
            "o"
        };
        let bytes = fs::read(f.root.join(format!("app.{extension}"))).unwrap();
        let object = object::File::parse(&*bytes).unwrap();
        let shims = object
            .symbols()
            .filter(|symbol| {
                symbol.is_definition()
                    && symbol.name().is_ok_and(|name| {
                        name.contains("_willow_rust_") && name.ends_with("_willow")
                    })
            })
            .count();
        assert_eq!(shims, count);
        eprintln!(
            "rust_bool_shims declarations={} bool_declarations={count} shims={shims}",
            count + 1
        );
    }
}

#[test]
fn unresolved_native_reference_reports_bridge_link_error() {
    let f = Fixture::new();
    f.sources("import native::touch; fn main() { touch(); }", "unsafe extern \"C\" { fn willow_r2_missing_native_symbol(); } pub fn touch() { unsafe { willow_r2_missing_native_symbol(); } }");
    let output = f.command(&["build", "--offline", "-o", "app"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rust_bridge_link_error"));
}

#[test]
fn rust_check_validates_declared_adapters_with_json_and_human_diagnostics() {
    for (rust, kind, code) in [
        (
            "pub fn add(a:i64,b:i64)->i64 { absent(a,b) }",
            "rust_bridge_compile_error",
            "E0425",
        ),
        (
            "pub fn add(a:i64,b:i64)->i64 { let broken: bool = a; b }",
            "rust_bridge_compile_error",
            "E0308",
        ),
    ] {
        let f = Fixture::new();
        f.sources(
            &format!("{DECL} fn main() {{ println(add(20, 22)); }}"),
            rust,
        );
        let output = f.command(&["rust", "check", "--offline", "--format", "json"]);
        assert!(!output.status.success(), "rust check accepted {kind}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["error"]["kind"], kind);
        assert_eq!(
            output.stdout.iter().filter(|&&byte| byte == b'\n').count(),
            1
        );
        let diagnostic = value["error"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["message"]["code"]["code"] == code)
            .unwrap();
        assert!(
            diagnostic["message"]["rendered"]
                .as_str()
                .unwrap()
                .contains("add")
        );
        assert!(
            diagnostic["message"]["spans"]
                .as_array()
                .unwrap()
                .iter()
                .any(|span| span["is_primary"] == true && span["line_start"].as_u64().unwrap() > 0)
        );
        for args in [
            &["rust", "check", "--offline"][..],
            &["build", "--offline", "-o", "app"][..],
        ] {
            let output = f.command(args);
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(kind)
                    && stderr.contains(code)
                    && stderr.contains("add")
                    // rustc renders the span path with the host separator.
                    && (stderr.contains("src/native.rs:") || stderr.contains("src\\native.rs:")),
                "{stderr}"
            );
        }
    }
}

#[test]
fn rust_check_collects_unreferenced_project_module_declarations() {
    let f = Fixture::new();
    f.sources(
        "import native; fn main() {}",
        "pub fn absent() -> i64 { missing() }",
    );
    let output = f.command(&["rust", "check", "--offline", "--format", "json"]);
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["error"]["kind"], "rust_bridge_compile_error");
    assert!(
        value["error"]["diagnostics"]
            .to_string()
            .contains("missing")
    );
}

#[test]
fn rust_check_success_uses_custom_entry_and_frozen_adapter_cache() {
    let f = Fixture::new();
    f.sources("fn main() {}", ADD);
    let manifest = f.root.join("project.toml");
    let contents = fs::read_to_string(&manifest)
        .unwrap()
        .replace("[project]", "[project]\nentry = \"src/entry.wi\"");
    fs::write(manifest, contents).unwrap();
    fs::write(
        f.root.join("src/entry.wi"),
        format!("{DECL} fn main() {{ println(add(20, 22)); }}"),
    )
    .unwrap();
    // The old default entry must not be discovered as a second main.
    fs::remove_file(f.root.join("src/main.wi")).unwrap();
    for mode in ["--offline", "--frozen"] {
        let output = f.successful(&["rust", "check", mode, "--format", "json"]);
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], true);
        let manifest = Path::new(value["bridge"]["manifest"].as_str().unwrap());
        let source = fs::read_to_string(manifest.parent().unwrap().join("src/lib.rs")).unwrap();
        assert_eq!(source.matches("let adapter:").count(), 1);
        assert!(source.contains("__willow_rust_"));
    }
}

#[test]
fn rust_check_does_not_skip_a_missing_willow_entry() {
    let f = Fixture::new();
    f.sources("fn main() {}", ADD);
    fs::remove_file(f.root.join("src/main.wi")).unwrap();
    let output = f.command(&["rust", "check", "--offline", "--format", "json"]);
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value.to_string().contains("cannot read"), "{value}");
}

#[test]
fn aggregate_bridge_roundtrips_and_indirect_calls() {
    let f = Fixture::new();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("example/rust_value_bridge");
    for file in [
        "project.toml",
        "src/native.rs",
        "native/Cargo.toml",
        "native/src/lib.rs",
        "src/main.wi",
    ] {
        fs::copy(source.join(file), f.root.join(file)).unwrap();
    }
    for (args, environment) in [
        (&["run", "--offline"][..], &[][..]),
        (&["run", "--offline", "--release"][..], &[][..]),
        (
            &["run", "--offline"][..],
            &[("WILLOW_GC_STRESS", "alloc,relocate")][..],
        ),
    ] {
        let output = f.command_env(args, environment);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n".repeat(25));
    }
}

#[test]
fn aggregate_bridge_large_buffers_forced_collection_and_properties() {
    let f = Fixture::new();
    f.sources(
        r#"
        import std::collections::Array;
        import native::text; import native::bytes; import native::collect; import native::collect_nested;
        fn main() {
            for n in [0, 1, 16, 256, 4096, 65536] {
                let input = "🙂é".repeat(n);
                println(text(input) == input);
                println(collect(text(input)) == input);
                println(collect_nested(Some(Some(text(input)))).unwrap().unwrap() == input);
                let data: Array<u8> = [];
                for i in 0..n { data.push((i % 256).checked_to_u8().unwrap()); }
                let output = bytes(data);
                let mut same = output.len() == n;
                for i in 0..n { if output[i].to_i64() != i % 256 { same = false; } }
                println(same);
            }
        }
    "#,
        r#"
        pub fn text(v: &str) -> String { v.to_owned() }
        pub fn bytes(v: &[u8]) -> Vec<u8> { v.to_owned() }
        unsafe extern "C" {
            fn willow_gc_collect();
            fn willow_gc_minor_collect();
            fn willow_gc_major_collections() -> i64;
        }
        pub fn collect_nested(v: Option<Option<&str>>) -> Option<Option<String>> {
            unsafe { willow_gc_minor_collect(); willow_gc_collect(); }
            v.map(|inner| inner.map(str::to_owned))
        }
        pub fn collect(v: &str) -> String {
            let before = unsafe { willow_gc_major_collections() };
            unsafe { willow_gc_minor_collect(); willow_gc_collect(); }
            assert!(unsafe { willow_gc_major_collections() } > before);
            v.to_owned()
        }
    "#,
    );
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n".repeat(24));
}

#[test]
fn aggregate_bridge_panics_and_invalid_bytes_are_diagnostics() {
    for (call, rust, expected) in [
        (
            "fail()",
            "pub fn fail() -> String { panic!(\"panic text 日本語\") }",
            "RustPanic: panic text 日本語",
        ),
        (
            "fail()",
            "pub fn fail() -> Result<bool,String> { panic!(\"result panic\") }",
            "RustPanic: result panic",
        ),
        (
            "fail()",
            "struct Bad; impl Drop for Bad { fn drop(&mut self) { panic!(\"BAD_DROP\") } } pub fn fail() -> Option<i64> { std::panic::panic_any(Bad) }",
            "RustPanic: non-string panic payload",
        ),
        ("fail([-1])", "pub fn fail(_: &[u8]) {}", "u8"),
        ("fail([256])", "pub fn fail(_: &[u8]) {}", "u8"),
    ] {
        let f = Fixture::new();
        f.sources(&format!("import std::collections::Array; import native::fail; fn main() {{ {call}; println(987654321); }}"),rust);
        let output = f.command(&["run", "--offline"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(expected), "{stderr}");
        // Pool calls drain a panicking payload destructor inside the native
        // region; the reported failure stays the original panic.
        assert!(
            stderr
                .lines()
                .filter(|line| line.starts_with("runtime panic:"))
                .all(|line| !line.contains("BAD_DROP")),
            "{stderr}"
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("987654321"));
    }
}

// Link the observer into the test executable. The reviewed Rust bridge keeps the
// addresses and counters, while the host allocator observes actual frees on every path.
fn run_byte_lifetime_probe(f: &Fixture) -> Output {
    use willow_compiler::toolchain::{HostToolchain, Toolchain};

    f.successful(&["build", "--offline", "-o", "byte-lifetime"]);
    let object = f.root.join(if cfg!(target_env = "msvc") {
        "byte-lifetime.obj"
    } else {
        "byte-lifetime.o"
    });
    // Each fixture has a private build cache and builds exactly one bridge archive.
    let archive_name = if cfg!(target_env = "msvc") {
        "willow_generated_bridge.lib"
    } else {
        "libwillow_generated_bridge.a"
    };
    let archives: Vec<_> = fs::read_dir(f.temp.join("home/.willow/build"))
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .path()
                .join("rust-bridge/target")
                .join(target_lexicon::HOST.to_string())
                .join("debug")
                .join(archive_name)
        })
        .filter(|archive| archive.is_file())
        .collect();
    let [archive] = archives.as_slice() else {
        panic!("expected one bridge archive: {archives:?}")
    };
    let toolchain = HostToolchain::new(&willow_compiler::CompilerOptions::debug().target);
    let runtime = toolchain.resolve_runtime_library().unwrap();
    let executable = f
        .temp
        .join(format!("observed{}", std::env::consts::EXE_SUFFIX));
    let mut compiler = Command::new("rustc");
    compiler
        .arg("--edition=2024")
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/rust_bridge/byte_lifetime_allocator.rs"),
        )
        .arg("-o")
        .arg(&executable);
    if cfg!(target_os = "linux") {
        // Willow emits non-PIE objects on Linux.
        compiler.args(["-C", "relocation-model=static"]);
    }
    for input in [&object, archive, &runtime] {
        let mut arg = std::ffi::OsString::from("link-arg=");
        arg.push(input);
        compiler.arg("-C").arg(arg);
    }
    if cfg!(target_env = "msvc") {
        // The same system libraries the Willow MSVC link adds: the runtime
        // calls the C stdio formatters, which `legacy_stdio_definitions` defines.
        compiler.args([
            "-l",
            "psapi",
            "-l",
            "dbghelp",
            "-l",
            "ws2_32",
            "-l",
            "legacy_stdio_definitions",
        ]);
    }
    if cfg!(target_os = "macos") {
        compiler.args(["-l", "iconv"]);
    }
    let link = compiler.output().unwrap();
    assert!(
        link.status.success(),
        "{}",
        String::from_utf8_lossy(&link.stderr)
    );
    Command::new(executable)
        .current_dir(&f.root)
        .env("WILLOW_GC_STRESS", "alloc,relocate")
        .output()
        .unwrap()
}

#[test]
fn packed_byte_bridge_gc_task_and_panic_release_exactly_once() {
    let rust = include_str!("fixtures/rust_bridge/byte_lifetime.rs").replace(
        "pub extern \"C\" fn observe_bridge_deallocation",
        "pub(crate) extern \"C\" fn observe_bridge_deallocation",
    );
    for kind in ["sync", "task", "async"] {
        for fail in [false, true] {
            let f = Fixture::new();
            let invoke = if kind == "task" {
                "(spawn work()).join();"
            } else {
                "work();"
            };
            let entry = if kind == "async" {
                "owned"
            } else {
                "transform"
            };
            let rust = if kind == "async" {
                format!(
                    "{rust}\npub async fn owned(bytes: Vec<u8>, fail: bool) -> Vec<u8> {{ transform(&bytes, fail) }}\npub async fn done() -> bool {{ released() }}"
                )
            } else {
                rust.to_owned()
            };
            let done = if kind == "async" { "done" } else { "released" };
            let input = if kind == "async" {
                "[0, 128, 255]"
            } else {
                "bytes"
            };
            let willow = format!(
                "import std::collections::Array; import native::{entry}; import native::{done};
                 fn work() {{ let bytes: Array<u8> = [0, 128, 255]; gc_minor_collect();
                 let output = {entry}({input}, {fail}); gc_collect();
                 println(output.content_equals(bytes)); println({done}()); }} fn main() {{ {invoke} }}"
            );
            if kind == "task" {
                f.reviewed_sources(&willow, &rust);
            } else {
                f.sources(&willow, &rust);
            }
            let output = run_byte_lifetime_probe(&f);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), !fail, "{stderr}");
            assert_eq!(stderr.matches("BYTE_INPUT_RELEASED").count(), 1, "{stderr}");
            assert_eq!(
                stderr.matches("BYTE_OUTPUT_RELEASED").count(),
                1,
                "{stderr}"
            );
            if fail {
                assert!(stderr.contains("byte lifetime panic"), "{stderr}");
            } else {
                assert_eq!(String::from_utf8_lossy(&output.stdout), "true\ntrue\n");
            }
        }
    }
}

#[test]
fn packed_byte_bridge_type_mapping_and_owned_copy_emission() {
    for (rust, mapped) in [
        ("pub fn value(v: Vec<u8>) -> Vec<u8> {v}", Scalar::Bytes),
        (
            "pub fn value(v: &[u8]) -> Vec<u8> {v.to_vec()}",
            Scalar::Bytes,
        ),
        (
            "pub fn value(v: Vec<i64>) -> Vec<i64> {v}",
            Scalar::Array(Box::new(Scalar::I64)),
        ),
    ] {
        let symbols = native_symbols(Path::new("src/native.rs"), rust);
        assert_eq!(symbols[0].input_types, [mapped]);
    }
    let abi = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/willow_abi/src/ffi.rs");
    for count in [1, 4, 16, 64] {
        let symbols: Vec<_> = (0..count)
            .map(|i| {
                let mut symbol =
                    RustBridgeSymbol::new(format!("bytes{i}"), vec![Scalar::Bytes], Scalar::Bytes);
                symbol.is_async = true;
                symbol
            })
            .collect();
        let source = wrappers(
            &symbols,
            &abi,
            willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION,
        );
        assert_eq!(source.matches("= frame.owned_bytes(").count(), count);
        assert_eq!(
            source
                .matches("willow_rust_bridge_bytes_copy(object,")
                .count(),
            1
        );
        assert!(!source.contains(".to_vec()"));
        assert!(!source.contains("frame.array_get("));
        eprintln!("byte adapters={count} owned_decodes={count} shared_bulk_copy_sites=1");
    }
}

#[test]
fn aggregate_wrapper_emission_is_linear_and_shared_per_declaration() {
    let abi = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/willow_abi/src/ffi.rs");
    let mut previous = None;
    for count in [8, 32, 128] {
        let symbols: Vec<_> = (0..count)
            .map(|i| {
                RustBridgeSymbol::new(
                    format!("v{i:04}"),
                    vec![Scalar::String, Scalar::Bytes],
                    Scalar::Result(Box::new(Scalar::Bytes), Box::new(Scalar::String)),
                )
            })
            .collect();
        let source = wrappers(
            &symbols,
            &abi,
            willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION,
        );
        let baseline = wrappers(
            &symbols[..1],
            &abi,
            willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION,
        );
        let per = (source.len() - baseline.len()) / (count - 1);
        assert_eq!(source.matches("let adapter:").count(), count);
        assert_eq!(source.matches("struct BridgeFrame").count(), 1);
        assert_eq!(source.matches("catch_unwind(").count(), count + 3);
        // Native execution/disposal, caller-frame handle release and the
        // consumed-handle drop guard are shared.
        assert_eq!(source.matches("BridgeRegion::enter()").count(), 4);
        // The region holds only the foreign body: decoding reads managed
        // objects before it, and encoding allocates them after it.
        let body = source.find("let adapter:").unwrap();
        let region = source[body..].find("blocking_call(move ||").unwrap();
        let handles = source[body..].find("frame.release_handles()").unwrap();
        let decoded = source[..body].rfind("frame.owned_bytes(").unwrap();
        let encoded = source[body..].find("frame.output_").unwrap();
        assert!(decoded < body && region < handles && handles < encoded);
        if let Some(prior) = previous {
            assert_eq!(per, prior);
        }
        previous = Some(per);
        eprintln!(
            "aggregate declarations={count} adapters={count} shared_frames=1 bytes_per_adapter={per}"
        );
    }
}

#[test]
fn aggregate_bridge_simultaneous_scalar_option_calls_keep_frames_isolated() {
    let f = Fixture::new();
    let rust = r#"
        static BARRIER: std::sync::OnceLock<std::sync::Barrier> = std::sync::OnceLock::new();
        pub fn echo(value: Option<i64>) -> Option<i64> {
            BARRIER.get().unwrap().wait();
            value
        }
        pub fn drive() -> i64 {
            BARRIER.set(std::sync::Barrier::new(8)).unwrap();
            let threads: Vec<_> = (0..8).map(|i| std::thread::spawn(move || {
                // This test invokes generated wrappers with scalar-only data.
                // No Willow GC pointer or object is given to a Rust worker.
                use super::willow_bridge_abi::WillowBridgeValue;
                for round in 0..32 {
                    let input = WillowBridgeValue { low: (round % 2) as u64, high: i };
                    let mut output = WillowBridgeValue::default();
                    unsafe { super::WRAPPER(&input, &mut output) };
                    assert_eq!(output.low, input.low);
                    assert_eq!(output.high, if input.low == 0 { i } else { 0 });
                }
                1
            })).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).sum()
        }
    "#;
    let willow = "import native::echo; import native::drive; fn main() { println(drive()); }";
    f.sources(willow, rust);
    let query = f.successful(&["query", "rust-bridge", "--format", "json"]);
    let query: serde_json::Value = serde_json::from_slice(&query.stdout).unwrap();
    let symbol = query["bridges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| {
            s["symbol"]
                .as_str()
                .is_some_and(|name| name.ends_with("::echo"))
        })
        .unwrap()["abi_symbol"]
        .as_str()
        .unwrap();
    f.sources(willow, &rust.replace("WRAPPER", symbol));
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "8\n");
}

#[test]
fn aggregate_abi_shims_are_shared_across_repeated_calls() {
    use object::{Object, ObjectSymbol};
    for count in [8, 32, 128] {
        let f = Fixture::new();
        let declarations: String = (0..count)
            .map(|i| format!("import native::o{i:04};\n"))
            .collect();
        let rust: String = (0..count)
            .map(|i| format!("pub fn o{i:04}(value: Option<i64>) -> Option<i64> {{ value }}\n"))
            .collect();
        let calls: String = (0..count)
            .map(|_| "println(o0000(Some(7)).unwrap());")
            .collect();
        f.sources(&format!("{declarations} fn main() {{ {calls} }}"), &rust);
        f.successful(&["build", "--offline", "-o", "app"]);
        let extension = if cfg!(all(windows, target_env = "msvc")) {
            "obj"
        } else {
            "o"
        };
        let bytes = fs::read(f.root.join(format!("app.{extension}"))).unwrap();
        let object = object::File::parse(&*bytes).unwrap();
        let shims = object
            .symbols()
            .filter(|symbol| {
                symbol.is_definition()
                    && symbol.name().is_ok_and(|name| {
                        name.contains("_willow_rust_") && name.ends_with("_willow")
                    })
            })
            .count();
        assert_eq!(shims, count);
        eprintln!("aggregate declarations={count} calls={count} shims={shims}");
    }
}

const OPAQUE_DECL: &str = "import native::Handle; import native::handle_new; import native::read; import native::Handle_close;";
const OPAQUE_RUST: &str = "pub struct Handle(i64); pub fn handle_new(value: i64) -> Box<Handle> { Box::new(Handle(value)) } pub fn read(handle: &Handle) -> i64 { handle.0 }";

#[test]
fn opaque_handles_roundtrip_aliases_defer_collections_and_indirect_calls() {
    for (name, body, expected) in [
        (
            "roundtrip",
            "let h = handle_new(42); println(read(h)); Handle_close(h);",
            "42\n",
        ),
        (
            "alias",
            "let h = handle_new(7); let copy = h; println(read(copy)); Handle_close(h);",
            "7\n",
        ),
        (
            "defer",
            "let h = handle_new(8); defer Handle_close(h); println(read(h));",
            "8\n",
        ),
        (
            "indirect",
            "let make = handle_new; let get = read; let close = Handle_close; let h = make(9); println(get(h)); close(h);",
            "9\n",
        ),
        (
            "array",
            "let a = [handle_new(10), handle_new(11)]; println(read(a[1])); Handle_close(a[0]); Handle_close(a[1]);",
            "11\n",
        ),
    ] {
        let f = Fixture::new();
        f.sources(
            &format!("{OPAQUE_DECL} fn main() {{ {body} }}"),
            OPAQUE_RUST,
        );
        let output = f.successful(&["run", "--offline"]);
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{name}");
    }
}

#[test]
fn opaque_handles_closed_diagnostics_and_nominal_type_rejection() {
    for body in [
        "let h = handle_new(1); Handle_close(h); Handle_close(h);",
        "let h = handle_new(1); let copy = h; Handle_close(h); println(read(copy));",
        "let h = handle_new(1); Handle_close(h); let next = handle_new(2); println(read(h)); Handle_close(next);",
    ] {
        let f = Fixture::new();
        f.sources(
            &format!("{OPAQUE_DECL} fn main() {{ {body} }}"),
            OPAQUE_RUST,
        );
        let output = f.command(&["run", "--offline"]);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("rust_handle_closed"), "{error}");
    }
    for (source, rust) in [
        (
            "import native; fn main() { native::use_b(native::make()); }",
            "pub struct A(i64); pub struct B(i64); pub fn make()->Box<A> {Box::new(A(1))} pub fn use_b(b:&B) {}",
        ),
        (
            "import native; fn main() { native::use_a(1); }",
            "pub struct A(i64); pub fn use_a(a:&A) {}",
        ),
        ("import native; fn main() {}", "pub struct A; pub struct A;"),
        ("import native; fn main() {}", "pub struct String;"),
        (
            "import native; fn main() {}",
            "pub struct A; pub fn make()->Box<A> {Box::new(A)} pub fn A_close(a:&A) {}",
        ),
        ("import native; fn main() {}", "pub fn bad(a:Missing) {}"),
    ] {
        let f = Fixture::new();
        f.sources(source, rust);
        assert!(
            !f.command(&["check", "--offline"]).status.success(),
            "{source}: {rust}"
        );
    }
}

#[test]
fn opaque_nested_option_result_and_rust_type_contract() {
    let f = Fixture::new();
    f.sources(
        "import native::Handle; import native::make; import native::read; import native::Handle_close; fn main() { let h = make(); println(read(h)); match h { Some(value) => { Handle_close(value); } None => {} } }",
        "pub struct Handle(i64); pub fn make() -> Option<Box<Handle>> { Some(Box::new(Handle(42))) } pub fn read(h: Option<&Handle>) -> i64 { h.map_or(0, |v| v.0) }",
    );
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "42\n"
    );
    let f = Fixture::new();
    f.sources(&format!("{OPAQUE_DECL} fn main() {{}}"), "pub struct Handle(std::rc::Rc<i64>); pub fn handle_new(value:i64)->Box<Handle> {Box::new(Handle(std::rc::Rc::new(value)))} pub fn read(h:&Handle)->i64 {*h.0}");
    let output = f.command(&["rust", "check", "--offline"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("Send") || error.contains("Sync"), "{error}");
}

#[test]
fn opaque_regex_example_runs() {
    let f = Fixture::new();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("example/rust_opaque_bridge");
    for file in ["project.toml", "src/native.rs", "src/main.wi"] {
        fs::copy(example.join(file), f.root.join(file)).unwrap();
    }
    f.fetch_dependencies();
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "true\nfalse\n"
    );
    let query = f.successful(&["query", "rust-bridge", "--format", "json"]);
    let all: serde_json::Value = serde_json::from_slice(&query.stdout).unwrap();
    for name in ["::Regex_new", "::Regex_close"] {
        let selector = all["bridges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["symbol"].as_str().is_some_and(|s| s.ends_with(name)))
            .unwrap()["symbol"]
            .as_str()
            .unwrap();
        let output = f.successful(&[
            "query",
            "rust-bridge",
            selector,
            "--offline",
            "--format",
            "json",
        ]);
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["status"], "ok");
        assert!(
            value["bridges"][0]["signature"]
                .to_string()
                .contains("Opaque"),
            "{value}"
        );
    }
}

#[test]
fn opaque_forward_cross_block_namespace_and_drop_contract() {
    for source in [
        "import native::handle_new; import native::Handle; import native::read; import native::Handle_close; fn main() { let h = handle_new(42); println(read(h)); Handle_close(h); }",
        "import native::Handle; import native::Handle_close; import native::handle_new; import native::read; fn main() { let h = handle_new(42); println(read(h)); Handle_close(h); }",
        "import native; fn main() { let h = native::handle_new(42); println(native::read(h)); native::Handle_close(h); }",
    ] {
        let f = Fixture::new();
        f.sources(source, OPAQUE_RUST);
        assert_eq!(
            String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
            "42\n"
        );
    }
    let f = Fixture::new();
    f.sources("import native::Handle; import native::handle_new; import native::drops; import native::Handle_close; fn main() { let h = handle_new(1); println(drops()); Handle_close(h); println(drops()); }",
        "use std::sync::atomic::{AtomicI64, Ordering}; static DROPS: AtomicI64 = AtomicI64::new(0); pub struct Handle; impl Drop for Handle { fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); } } pub fn handle_new(_: i64) -> Box<Handle> {Box::new(Handle)} pub fn drops() -> i64 {DROPS.load(Ordering::SeqCst)}");
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "0\n1\n"
    );
}

#[test]
fn opaque_handle_survives_gc_and_destructor_panic_is_structured() {
    let f = Fixture::new();
    f.sources("import native::Handle; import native::handle_new; import native::read; import native::collect; import native::Handle_close; fn main() { let h = handle_new(42); collect(); println(read(h)); Handle_close(h); }",
        &format!("{OPAQUE_RUST} pub fn collect() {{ unsafe extern \"C\" {{ fn willow_gc_collect(); }} unsafe {{ willow_gc_collect(); }} }}"));
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "42\n"
    );
    let f = Fixture::new();
    f.sources("import native::Handle; import native::make; import native::Handle_close; fn main() { let h = make(); Handle_close(h); }",
        "pub struct Handle; impl Drop for Handle { fn drop(&mut self) {panic!(\"handle destructor\");} } pub fn make() -> Box<Handle> {Box::new(Handle)}");
    let output = f.command(&["run", "--offline"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("RustPanic: handle destructor"), "{error}");
}

#[test]
fn opaque_wrapper_counts_share_table_and_nominal_tags() {
    let abi = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/willow_abi/src/ffi.rs");
    let mut previous = None;
    let mut slope = None;
    for count in [16, 64, 256, 1024] {
        let symbols: Vec<_> = (0..count)
            .map(|_| {
                RustBridgeSymbol::new(
                    "read".into(),
                    vec![Scalar::Opaque("Handle".into())],
                    Scalar::I64,
                )
            })
            .collect();
        let source = wrappers(
            &symbols,
            &abi,
            willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION,
        );
        assert_eq!(source.matches("pub struct r#Handle;").count(), 1);
        assert_eq!(source.matches("pub struct Table {").count(), 1);
        assert_eq!(source.matches("let adapter:").count(), count);
        // Unreviewed calls run on the blocking pool, so each one decodes
        // its handle into an owned lease that outlives the caller frame.
        assert_eq!(
            source
                .matches("AsyncHandle::<bridge::r#Handle>::new(")
                .count(),
            count
        );
        let base = wrappers(&[], &abi, willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION).len();
        if let Some((old_count, old_len)) = previous {
            assert_eq!((source.len() - old_len) % (count - old_count), 0);
            let step = (source.len() - old_len) / (count - old_count);
            assert_eq!(*slope.get_or_insert(step), step);
        }
        eprintln!(
            "opaque_wrappers declarations={count} tables=1 tags=1 calls={count} bytes={} base={base}",
            source.len()
        );
        previous = Some((count, source.len()));
    }
}

/// Holds a foreign frame open until a second mutator finishes a collection.
/// That collection stops every registered thread, so it can only finish if
/// this frame already counts as stopped. `main` is not registered by default.
const WAIT_FOR_COLLECTION: &str = r#"
    unsafe extern "C" {
        fn willow_gc_register_mutator();
        fn willow_gc_unregister_mutator();
        fn willow_gc_collect();
    }
    fn wait_for_collection() {
        let (finished, done) = std::sync::mpsc::channel();
        let collector = std::thread::spawn(move || {
            unsafe {
                willow_gc_register_mutator();
                willow_gc_collect();
                willow_gc_unregister_mutator();
            }
            finished.send(()).unwrap();
        });
        if done.recv_timeout(std::time::Duration::from_secs(30)).is_err() {
            eprintln!("COLLECTION_STALLED");
            std::process::abort();
        }
        collector.join().unwrap();
    }
"#;

#[test]
fn unknown_and_blocking_foreign_calls_preserve_task_gc_and_native_affinity() {
    let f = Fixture::new();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("example/rust_foreign_region");
    for file in [
        "project.toml",
        "src/native.rs",
        "src/main.wi",
        "native/Cargo.toml",
        "native/src/lib.rs",
    ] {
        fs::copy(example.join(file), f.root.join(file)).unwrap();
    }
    for workers in ["1", "2"] {
        let output = f.command_env(&["run", "--offline"], &[("WILLOW_WORKERS", workers)]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "42\nunknown input survives\n42\nblocking input survives\n"
        );
    }
}

#[test]
fn foreign_admission_effects_and_generated_paths_agree() {
    use willow_abi::RuntimeEffects;
    // Unknown and known Blocking bodies have the same unreviewed declaration.
    // Also cover inactive/revoked claims: neither may select task admission.
    for class in ["unknown", "blocking", "inactive", "nonblocking", "revoked"] {
        for ty in [Scalar::I64, Scalar::String] {
            let mut previous = None;
            let mut slope = None;
            for count in [1, 16, 256] {
                let symbols: Vec<_> = (0..count)
                    .map(|_| {
                        let mut symbol =
                            RustBridgeSymbol::new("call".into(), vec![ty.clone()], ty.clone());
                        if matches!(class, "inactive" | "nonblocking" | "revoked") {
                            symbol.declare_no_block();
                            symbol.apply_review(class != "inactive");
                            if class == "revoked" {
                                symbol.apply_review(false);
                            }
                        }
                        assert_eq!(
                            symbol.effects & RuntimeEffects::MAY_SUSPEND.bits() == 0,
                            class == "nonblocking"
                        );
                        symbol
                    })
                    .collect();
                let source = wrappers(&symbols, Path::new("ffi.rs"), 1);
                let bounded = class == "nonblocking";
                assert_eq!(
                    source
                        .matches("willow_rust_bridge_enter_nonblocking(1)")
                        .count(),
                    if bounded { count } else { 0 }
                );
                assert_eq!(
                    source.matches("willow_rust_bridge_enter(1)").count(),
                    if bounded { 0 } else { count }
                );
                assert_eq!(source.matches("let adapter:").count(), count);
                // Aggregate support includes shared handle-release and
                // consumed-handle drop regions.
                assert_eq!(
                    source.matches("BridgeRegion::enter()").count(),
                    (if bounded { count } else { 2 }) + 2 * usize::from(ty == Scalar::String)
                );
                assert_eq!(
                    source.matches("std::panic::catch_unwind").count(),
                    count + if bounded { 0 } else { 3 }
                );
                assert_eq!(source.contains("fn blocking_call<"), !bounded);
                assert!(!source.contains("willow_blocking_"));
                if let Some((old_count, old_len)) = previous {
                    let increment = source.len() - old_len;
                    assert_eq!(increment % (count - old_count), 0);
                    assert_eq!(
                        *slope.get_or_insert(increment / (count - old_count)),
                        increment / (count - old_count)
                    );
                }
                previous = Some((count, source.len()));
                eprintln!(
                    "class={class} type={ty:?} declarations={count} guards={count} calls={count} bytes={}",
                    source.len()
                );
            }
        }
    }
}

#[test]
fn blocking_destructors_leave_collections_running() {
    let input = "pub struct Input; pub struct Output; impl Drop for Input { fn drop(&mut self) { wait_for_collection(); } } pub fn make() -> Box<Input> { unsafe { willow_gc_register_mutator(); } Box::new(Input) }";
    let close_input = "crate::handles::close((1u64 << 32) | 1, std::any::TypeId::of::<crate::opaque_tags::Input>()).unwrap();";
    let convert = "import native::Input; import native::Output; import native::make; import native::convert; import native::Input_close; import native::Output_close; fn main() { let h = make(); let output = convert(h); Output_close(output); println(1); }";
    // Explicit close, the last lease released after the body, and the same
    // lease released while the body unwinds.
    for (willow, rust, succeeds) in [
        (
            "import native::Input; import native::make; import native::Input_close; fn main() { let h = make(); Input_close(h); println(1); }",
            String::new(),
            true,
        ),
        (
            convert,
            format!(
                "pub fn convert(_: &Input) -> Box<Output> {{ {close_input} Box::new(Output) }}"
            ),
            true,
        ),
        (
            convert,
            format!(
                "pub fn convert(_: &Input) -> Box<Output> {{ {close_input} panic!(\"unwinding body\") }}"
            ),
            false,
        ),
    ] {
        let f = Fixture::new();
        f.sources(willow, &format!("{WAIT_FOR_COLLECTION} {input} {rust}"));
        f.bind_input_lease_probe();
        let output = f.command(&["run", "--offline"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("COLLECTION_STALLED"), "{stderr}");
        assert_eq!(output.status.success(), succeeds, "{stderr}");
    }
}

#[test]
fn opaque_last_lease_destructor_precedes_output_conversion() {
    let f = Fixture::new();
    f.sources("import native::Input; import native::Output; import native::make; import native::convert; import native::value; import native::Input_close; import native::Output_close; fn main() { let h = make(); let output = convert(h); println(value(output)); Output_close(output); }",
        r#"use std::sync::atomic::{AtomicBool, Ordering};
        static DROPPED: AtomicBool = AtomicBool::new(false);
        pub struct Input; pub struct Output(i64);
        impl Drop for Input { fn drop(&mut self) {
            unsafe extern "C" { fn willow_gc_collect(); }
            unsafe { willow_gc_collect(); }
            DROPPED.store(true, Ordering::SeqCst);
        } }
        pub fn make() -> Box<Input> { Box::new(Input) }
        pub fn convert(_: &Input) -> Box<Output> {
            crate::handles::close((1u64 << 32) | 1, std::any::TypeId::of::<crate::opaque_tags::Input>()).unwrap();
            assert!(!DROPPED.load(Ordering::SeqCst));
            Box::new(Output(42))
        }
        pub fn value(h: &Output) -> i64 { assert!(DROPPED.load(Ordering::SeqCst)); h.0 }
        "#);
    f.bind_input_lease_probe();
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "42\n"
    );
}

impl Fixture {
    fn reviewed_sources(&self, willow: &str, rust: &str) -> String {
        self.sources(willow, &reviewed_rust(rust));
        let output = self.successful(&["query", "rust-bridge", "--offline", "--format", "json"]);
        let query: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let fingerprint = query["review_fingerprint"].as_str().unwrap();
        fs::write(
            self.root.join("rust-review.toml"),
            format!("fingerprint = \"{fingerprint}\"\n"),
        )
        .unwrap();
        willow.to_owned()
    }
}

#[test]
fn nonblocking_task_scalar_aggregate_indirect_lock_and_no_wait() {
    let f = Fixture::new();
    let rust = "pub fn add(a:i64,b:i64)->i64 {a+b} pub fn echo(s:&str)->String {s.into()} pub fn maybe()->Option<i64> {Some(7)}";
    f.reviewed_sources(
        r#"
        import native;
        @effects(no_wait) fn helper()->i64 { return native::add(20,22); }
        fn main() {
            println(helper());
            let f = native::add; println(f(-2, 3));
            println(native::echo("task string"));
            match native::maybe() { Some(x)=>{println(x);} None=>{println(0);} }
            let m = Mutex::new(0);
            lock m as value { println(native::add(1,2)); }
        }
    "#,
        rust,
    );
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "42\n1\ntask string\n7\n3\n"
    );
    let output = f.successful(&["query", "rust-bridge", "--offline", "--format", "json"]);
    let q: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let bridge = q["bridges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["symbol"].as_str().is_some_and(|s| s.ends_with("::add")))
        .unwrap();
    assert_eq!(bridge["trust"], "developer_declared");
    assert_eq!(bridge["official_verified"], false);
    assert_eq!(bridge["review_current"], true);
    let effects = bridge["effects"].as_u64().unwrap() as u16;
    assert_eq!(effects & willow_abi::RuntimeEffects::MAY_BLOCK.bits(), 0);
    assert_ne!(effects & willow_abi::RuntimeEffects::MAY_ALLOCATE.bits(), 0);
    assert_ne!(effects & willow_abi::RuntimeEffects::MAY_PANIC.bits(), 0);
    assert_ne!(effects & u16::from(willow_abi::ffi::FOREIGN_CALL), 0);
}

#[test]
fn nonblocking_reviews_expire_on_source_manifest_and_dependency_changes() {
    let f = Fixture::new();
    let template = r#"import native::add; fn main() {println(add(20,22));}"#;
    let source = f.reviewed_sources(template, ADD);
    f.successful(&["check", "--offline"]);
    // Bridge edits, dependency version updates, and feature changes all require review.
    for change in ["bridge", "version", "manifest"] {
        match change {
            "bridge" => {
                fs::write(f.root.join("src/native.rs"), format!("{ADD} // revised")).unwrap()
            }
            "version" => {
                let path = f.root.join("native/Cargo.toml");
                let text = fs::read_to_string(&path).unwrap().replace("1.2.3", "1.2.4");
                fs::write(path, text).unwrap();
            }
            _ => {
                let path = f.root.join("project.toml");
                let text = fs::read_to_string(&path)
                    .unwrap()
                    .replace("default-features = false", "default-features = true");
                fs::write(path, text).unwrap();
            }
        }
        let output = f.command(&["check", "--offline"]);
        assert!(!output.status.success(), "{change}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("rust_nonblocking_review_required"),
            "{change}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let current_rust = fs::read_to_string(f.root.join("src/native.rs")).unwrap();
        f.reviewed_sources(template, &current_rust);
        f.successful(&["check", "--offline"]);
    }
    f.sources(&source, ADD);
    assert!(!f.command(&["check", "--offline"]).status.success());
}

#[test]
fn nonblocking_malformed_and_pure_assertions_fail_closed() {
    for attribute in [
        "#[willow::assume]",
        "#[willow::assume(no_wait)]",
        "#[willow::assume(no_block = true)]",
        "#[willow::assume(\"no_block\")]",
        "#[willow::assume(pure)]",
    ] {
        let f = Fixture::new();
        f.sources(
            "import native; fn main() {}",
            &format!("{attribute} pub fn touch() {{}}"),
        );
        let output = f.command(&["check", "--offline"]);
        assert!(!output.status.success(), "{attribute}");
    }
    let f = Fixture::new();
    f.reviewed_sources(
        "import native::touch; @pure fn claim() {touch();} fn main() {}",
        "pub fn touch() {}",
    );
    assert!(!f.command(&["check", "--offline"]).status.success());
}

#[test]
fn nonblocking_task_panic_is_contained() {
    let f = Fixture::new();
    f.reviewed_sources(
        r#"import native::fail; fn main() {fail(); println(987654321);}"#,
        "pub fn fail() {panic!(\"task bridge panic\");}",
    );
    let output = f.command(&["run", "--offline"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("RustPanic"), "{stderr}");
    assert!(
        !stderr.contains("panic in a function that cannot unwind"),
        "{stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("987654321"));
}

#[test]
fn nonblocking_adapter_admission_counts_are_constant_per_call() {
    for count in [1, 16, 256, 1024] {
        let symbols: Vec<_> = (0..count)
            .map(|_| {
                let mut symbol = RustBridgeSymbol::new("f".into(), vec![Scalar::I64], Scalar::I64);
                symbol.declare_no_block();
                symbol.apply_review(true);
                symbol
            })
            .collect();
        let source = wrappers(&symbols, Path::new("ffi.rs"), 1);
        assert_eq!(
            source
                .matches("willow_rust_bridge_enter_nonblocking(1)")
                .count(),
            count
        );
        assert_eq!(
            source
                .matches("let _region = BridgeRegion::enter()")
                .count(),
            count
        );
        assert_eq!(source.matches("std::panic::catch_unwind").count(), count);
        assert!(!source.contains("willow_rust_bridge_enter(1)"));
        eprintln!("declarations={count} admission={count} region={count} panic_boundary={count}");
    }
}

#[test]
fn nonblocking_many_tasks_gc_and_native_stack() {
    let f = Fixture::new();
    let rust = format!(
        r#"
        {WAIT_FOR_COLLECTION}
        unsafe extern "C" {{
            fn willow_sched_current_task() -> u64;
            fn willow_blocking_completed_jobs() -> i64;
        }}
        #[inline(never)]
        pub fn work(value:i64)->i64 {{
            assert_ne!(unsafe {{ willow_sched_current_task() }}, 0);
            assert_eq!(unsafe {{ willow_blocking_completed_jobs() }}, 0);
            let mut stack = [0u8; 256 * 1024];
            for (i, byte) in stack.iter_mut().enumerate() {{ *byte = i as u8; }}
            std::hint::black_box(&mut stack);
            value + i64::from(stack[42])
        }}
        pub fn collect_during_call(text:&str)->String {{
            let thread = std::thread::current().id();
            let task = unsafe {{ willow_sched_current_task() }};
            assert_ne!(task, 0);
            wait_for_collection();
            assert_eq!(std::thread::current().id(), thread);
            assert_eq!(unsafe {{ willow_sched_current_task() }}, task);
            text.to_owned()
        }}
    "#
    );
    f.reviewed_sources(
        r#"
        import std::collections::Array;
        import native::work; import native::collect_during_call;
        fn worker(value:i64)->i64 { return work(value); }
        fn heartbeat()->i64 { yield(); return 99; }
        fn main() {
            let beat = spawn heartbeat();
            let tasks: Array<Task<i64>> = [];
            let mut i = 0;
            while i < 128 { tasks.push(spawn worker(i)); i = i + 1; }
            let mut total = 0;
            let mut j = 0;
            while j < tasks.len() { total = total + tasks[j].join(); j = j + 1; }
            println(total);
            println(beat.join());
            println(collect_during_call("root survives collection"));
        }
    "#,
        &rust,
    );
    let output = f.command_env(&["run", "--offline"], &[("WILLOW_WORKERS", "4")]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "13504\n99\nroot survives collection\n"
    );
}

#[test]
fn nonblocking_and_default_entry_validate_revision_on_tasks() {
    let f = Fixture::new();
    f.reviewed_sources(r#"import native::attempt; fn main() {attempt();}"#,
        &format!("pub fn attempt() {{ unsafe extern \"C\" {{ fn willow_rust_bridge_enter(revision:u32); }} unsafe {{ willow_rust_bridge_enter({}); }} }}", willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION));
    f.successful(&["run", "--offline"]);
}

#[test]
fn nonblocking_imported_declaration_under_lock_and_no_wait() {
    let f = Fixture::new();
    fs::write(f.root.join("src/foreign.wi"), "import native; @effects(no_wait) pub fn add(a:i64,b:i64)->i64 { return native::add(a,b); }").unwrap();
    f.reviewed_sources("import foreign; @effects(no_wait) fn invoke()->i64 { return foreign::add(20,22); } fn main() { let m = Mutex::new(0); lock m as value { println(invoke()); } }", ADD);
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "42\n"
    );
}

#[test]
fn nonblocking_foreign_body_allows_other_worker_and_gc_progress() {
    let f = Fixture::new();
    // An intentionally prolonged native body probes GC/scheduler isolation,
    // rather than claiming that busy waiting is a valid production declaration.
    let rust = format!(
        r#"
        {WAIT_FOR_COLLECTION}
        use std::sync::atomic::{{AtomicBool, Ordering}};
        static STARTED:AtomicBool = AtomicBool::new(false);
        static NOTIFIED:AtomicBool = AtomicBool::new(false);
        pub fn started()->bool {{STARTED.load(Ordering::SeqCst)}}
        pub fn notify() {{NOTIFIED.store(true,Ordering::SeqCst);}}
        pub fn hold()->i64 {{
            STARTED.store(true, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !NOTIFIED.load(Ordering::SeqCst) {{
                if std::time::Instant::now() >= deadline {{ panic!("OTHER_TASK_STALLED"); }}
                std::hint::spin_loop();
            }}
            wait_for_collection();
            42
        }}
    "#
    );
    f.reviewed_sources(
        r#"
        import native::started; import native::notify; import native::hold;
        fn held()->i64 { return hold(); }
        fn other() { while !started() { yield(); } notify(); }
        fn main() { let h = spawn held(); let o = spawn other(); o.join(); println(h.join()); }
    "#,
        &rust,
    );
    let output = f.command_env(&["run", "--offline"], &[("WILLOW_WORKERS", "2")]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "42\n");
}

#[test]
fn native_module_review_is_portable_across_checkout_and_line_endings() {
    let f = Fixture::new();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("example/rust_task_bridge");
    for file in ["project.toml", "src/native.rs", "src/main.wi"] {
        fs::copy(example.join(file), f.root.join(file)).unwrap();
    }
    f.fetch_dependencies();
    let willow = fs::read_to_string(f.root.join("src/main.wi")).unwrap();
    let native = fs::read_to_string(f.root.join("src/native.rs")).unwrap();
    f.reviewed_sources(&willow, &native);
    let copied = Fixture::new();
    for file in [
        "project.toml",
        "src/native.rs",
        "src/main.wi",
        "rust-review.toml",
    ] {
        fs::copy(f.root.join(file), copied.root.join(file)).unwrap();
    }
    assert_eq!(
        String::from_utf8_lossy(&copied.successful(&["run", "--offline"]).stdout),
        "true\nfalse\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "true\nfalse\n"
    );
    // A CRLF checkout (Windows) keeps the same reviewed fingerprint.
    let bridge = fs::read_to_string(f.root.join("src/native.rs")).unwrap();
    let crlf = bridge.replace("\r\n", "\n").replace('\n', "\r\n");
    fs::write(f.root.join("src/native.rs"), crlf).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&f.successful(&["run", "--offline"]).stdout),
        "true\nfalse\n"
    );
}

#[test]
fn widened_bridge_values_roundtrip() {
    let f = Fixture::new();
    f.sources(
        include_str!("../example/rust_record_bridge/src/main.wi"),
        include_str!("../example/rust_record_bridge/src/native.rs"),
    );
    for args in [
        &["run", "--offline"][..],
        &["run", "--offline", "--release"][..],
    ] {
        let output = f.successful(args);
        assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n".repeat(22));
    }
    let output = f.command_env(
        &["run", "--offline"],
        &[("WILLOW_GC_STRESS", "alloc,relocate")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n".repeat(22));
}

#[test]
fn widened_bridge_schema_fingerprint_and_diagnostics() {
    for rust in [
        "pub struct R { x:i64 } pub fn echo(v:R)->R {v}",
        "pub struct R { pub x:() } pub fn echo(v:R)->R {v}",
        "pub struct R { pub x:Vec<Option<i64>> } pub fn echo(v:R)->R {v}",
        "pub struct R { pub x:R } pub fn echo(v:R)->R {v}",
        "pub struct R { pub x:i64, pub x:bool } pub fn echo(v:R)->R {v}",
        "pub struct R<T> { pub x:T }",
        "pub struct R {} impl R { pub fn value<T>(&self,v:T)->T {v} }",
        "pub struct String {}",
        "pub struct R {} pub struct R {}",
    ] {
        let fixture = Fixture::new();
        fixture.sources("import native; fn main() {}", rust);
        let output = fixture.command(&["check", "--offline"]);
        assert!(!output.status.success(), "{rust}");
    }
    let f = Fixture::new();
    f.sources(
        include_str!("../example/rust_record_bridge/src/main.wi"),
        include_str!("../example/rust_record_bridge/src/native.rs"),
    );
    let query = f.successful(&["query", "rust-bridge", "--offline", "--format", "json"]);
    let query: serde_json::Value = serde_json::from_slice(&query.stdout).unwrap();
    let text = query.to_string();
    assert!(text.contains("Record"), "{text}");
    assert!(text.contains("\"Array\":\"String\""), "{text}");
    let record = willow_compiler::rust_bridge_ir::Record {
        name: "R".into(),
        fields: vec![("x".into(), Scalar::String)],
    };
    let mut original = RustBridgeSymbol::new(
        "echo".into(),
        vec![Scalar::Record("R".into())],
        Scalar::Record("R".into()),
    );
    original.records.push(record);
    let mut changed = original.clone();
    changed.records[0].fields[0].1 = Scalar::Bytes;
    let original = original.bind("package");
    let changed = changed.bind("package");
    assert_ne!(original.abi_symbol, changed.abi_symbol);
    assert_eq!(serde_json::to_string(&Scalar::Bytes).unwrap(), "\"Bytes\"");
    for n in [1, 8, 64, 256] {
        let record = willow_compiler::rust_bridge_ir::Record {
            name: "Wide".into(),
            fields: (0..n).map(|i| (format!("f{i}"), Scalar::String)).collect(),
        };
        let mut symbol = RustBridgeSymbol::new(
            "wide".into(),
            vec![Scalar::Record("Wide".into())],
            Scalar::Record("Wide".into()),
        );
        symbol.records.push(record);
        for no_block in [false, true] {
            let mut symbol = symbol.clone();
            if no_block {
                symbol.declare_no_block();
                symbol.apply_review(true);
            }
            let source = wrappers(
                &[symbol],
                Path::new("abi.rs"),
                willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION,
            );
            // Blocking dispatch additionally copies the input frame into an
            // owned record before handing it to its worker.
            let reads = n * if no_block { 1 } else { 2 };
            assert_eq!(source.matches(" = frame.record_get(").count(), reads);
            assert_eq!(source.matches("frame.record_set(object,").count(), n);
            assert_eq!(source.matches("pub struct r#Wide").count(), 1);
            eprintln!(
                "record_fields={n} no_block={no_block} reads={reads} writes={n} source_bytes={}",
                source.len()
            );
        }
    }
}

#[test]
fn widened_bridge_imported_record() {
    let f = Fixture::new();
    f.sources(
        "import foreign; fn main() { let p = foreign::make(); println(p.value == 42); }",
        "pub struct Packet { pub value:i64 } pub fn make() -> Packet { Packet { value: 42 } }",
    );
    fs::write(
        f.root.join("src/foreign.wi"),
        "import native; pub fn make() -> native::Packet { return native::make(); }",
    )
    .unwrap();
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n");
}

#[test]
fn widened_bridge_nested_records_pairs_handles_and_empty() {
    let f = Fixture::new();
    f.sources(r#"
        import std::collections::Array;
        import native::Leaf; import native::Node; import native::Empty; import native::TextList as Vec; import native::echo_vec; import native::WithHandle; import native::Handle; import native::echo; import native::empty; import native::make; import native::read; import native::Handle_close;
        fn main() {
            let leaf = new Leaf("雪", Ok(-42));
            let output = echo(new Node(leaf, Some(new Leaf("other", Err(false)))));
            println(output.first.label == "雪");
            println(output.first.choice.unwrap() == -42);
            println(output.second.unwrap().choice.unwrap_err() == false);
            println(echo(new Node(leaf, None)).second.is_none());
            println(echo_vec(new Vec(["value"])).values[0] == "value");
            let e = empty(new Empty());
            empty(e);
            let h = make();
            println(read(h.handle) == 42);
            Handle_close(h.handle);
        }
    "#, r#"
        pub struct Leaf { pub label: String, pub choice: Result<i64, bool> }
        pub struct Node { pub first: Leaf, pub second: Option<Leaf> }
        pub struct Empty {}
        pub struct TextList { pub values: std::vec::Vec<String> }
        pub struct WithHandle { pub handle: Box<Handle> }
        pub struct Handle(i64);
        pub fn echo(v: Node) -> Node {
            unsafe extern "C" { fn willow_gc_collect(); }
            unsafe { willow_gc_collect(); }
            v
        }
        pub fn echo_vec(v: TextList) -> TextList { v }
        pub fn empty(v: Empty) -> Empty { v }
        pub fn make() -> WithHandle { WithHandle {handle:Box::new(Handle(42))} }
        pub fn read(v: &Handle) -> i64 { v.0 }
    "#);
    let output = f.command_env(
        &["run", "--offline"],
        &[("WILLOW_GC_STRESS", "alloc,relocate")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n".repeat(6));
}

#[test]
fn widened_bridge_shared_record_generation_is_linear() {
    for n in [1, 8, 32, 64] {
        let mut source = String::from("pub struct R0 { pub text: String }\n");
        for i in 1..=n {
            source.push_str(&format!(
                "pub struct R{i} {{ pub left: R{}, pub right: R{} }}\n",
                i - 1,
                i - 1
            ));
        }
        source.push_str(&format!("pub fn echo(v: R{n}) -> R{n} {{v}}"));
        let symbol = native_symbols(Path::new("src/native.rs"), &source)
            .into_iter()
            .find(|s| s.willow_function.ends_with("::echo"))
            .unwrap();
        assert_eq!(symbol.records.len(), n + 1);
        let source = wrappers(
            std::slice::from_ref(&symbol),
            Path::new("abi.rs"),
            willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION,
        );
        assert_eq!(source.matches("fn decode_record_").count(), n + 1);
        assert_eq!(source.matches("fn decode_owned_record_").count(), n + 1);
        assert_eq!(source.matches("fn borrow_record_").count(), n + 1);
        assert_eq!(source.matches("fn encode_record_").count(), n + 1);
        assert_eq!(
            source.matches(" = frame.record_get(").count(),
            2 * (2 * n + 1)
        );
        assert_eq!(
            source.matches("frame.record_set(object,").count(),
            2 * n + 1
        );
        let metadata = serde_json::to_string(&symbol).unwrap();
        // Native symbols additionally retain their source and concrete adapter.
        // Count these independently of the shared record closure.
        let mut signature = symbol.clone();
        signature.native = None;
        let signature_bytes = serde_json::to_vec(&signature).unwrap().len();
        let native_bytes = serde_json::to_vec(&symbol.native).unwrap().len();
        assert_eq!(
            metadata.len(),
            signature_bytes + native_bytes + r#","native":"#.len()
        );
        assert!(signature_bytes < 2048 * (n + 1));
        eprintln!(
            "fanout_depth={n} helpers={} reads={} writes={} metadata_bytes={} source_bytes={}",
            4 * (n + 1),
            2 * (2 * n + 1),
            2 * n + 1,
            metadata.len(),
            source.len()
        );
    }
}

#[test]
fn widened_bridge_wide_record_and_array_variants() {
    let f = Fixture::new();
    let fields = (0..70)
        .map(|i| format!("pub field_{i}: String,"))
        .collect::<String>();
    let args = (0..70)
        .map(|i| format!("\"value{i}\""))
        .collect::<Vec<_>>()
        .join(",");
    let rust_fields = (0..70)
        .map(|i| format!("field_{i}: v.field_{i}.into(),"))
        .collect::<String>();
    f.sources(
        &format!(
            r#"
        import std::collections::Array;
        import native::Wide; import native::wide; import native::floats; import native::bits;
        fn main() {{
            let v = wide(new Wide({args}));
            println(v.field_0 == "value0" && v.field_63 == "value63" && v.field_69 == "value69");
            println(floats(None).is_none());
            println(floats(Some([-0.0, -2.5])).unwrap()[1] == -2.5);
            println(bits(Ok([false, true])).unwrap()[1]);
            println(bits(Err([2.5])).unwrap_err()[0] == 2.5);
            let empty: Array<bool> = [];
            println(bits(Ok(empty)).unwrap().len() == 0);
        }}
    "#
        ),
        &format!(
            r#"
        pub struct Wide {{ {fields} }} pub fn wide(v: Wide) -> Wide {{ Wide {{ {rust_fields} }} }}
        pub fn floats(v: Option<Vec<f64>>) -> Option<Vec<f64>> {{
            if let Some(v) = &v {{ assert_eq!(v[0].to_bits(), (-0.0f64).to_bits()); }}
            v
        }}
        pub fn bits(v: Result<Vec<bool>, Vec<f64>>) -> Result<Vec<bool>, Vec<f64>> {{v}}
    "#
        ),
    );
    let output = f.command_env(
        &["run", "--offline"],
        &[("WILLOW_GC_STRESS", "alloc,relocate")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n".repeat(6));
}

#[test]
fn widened_bridge_rejects_adapter_field_mismatch() {
    let f = Fixture::new();
    f.sources("import native::Packet; import native::packet; fn main() { packet(new Packet(\"wrong\")); }", "pub struct Packet { pub value:i64 } pub fn packet(v: Packet) -> Packet {v}");
    let output = f.command(&["rust", "check", "--offline"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("error"), "{error}");
}

#[test]
fn widened_bridge_primitive_named_records_roundtrip() {
    let f = Fixture::new();
    f.sources(r#"
        import std::collections::Array;
        import native::TextRecord as str; import native::usize; import native::text; import native::bytes; import native::maybe; import native::checked;
        fn main() {
            println(text(new str("雪🙂")).text == "雪🙂");
            println(text(new str("")).text == "");
            let output = bytes(new usize([0, 128, 255]));
            println(output.data[0] == 0 && output.data[1] == 128 && output.data[2] == 255);
            println(bytes(new usize([])).data.len() == 0);
            println(maybe(Some(new str("nested"))).unwrap().text == "nested");
            println(maybe(None).is_none());
            println(checked(Ok(new usize([255]))).unwrap().data[0] == 255);
            println(checked(Err(new str("error"))).unwrap_err().text == "error");
        }
    "#, r#"
        #[allow(non_camel_case_types)] pub struct TextRecord { pub text: String }
        #[allow(non_camel_case_types)] pub struct usize { pub data: Vec<i64> }
        pub fn text(v: TextRecord) -> TextRecord { v }
        pub fn bytes(v: usize) -> usize { v }
        pub fn maybe(v: Option<TextRecord>) -> Option<TextRecord> { v.map(text) }
        pub fn checked(v: Result<usize, TextRecord>) -> Result<usize, TextRecord> { v.map(bytes).map_err(text) }
    "#);
    for args in [
        &["run", "--offline"][..],
        &["run", "--offline", "--release"][..],
    ] {
        let output = f.command_env(args, &[("WILLOW_GC_STRESS", "alloc,relocate")]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n".repeat(8));
    }
}

#[test]
fn widened_bridge_raw_identifier_diagnostics() {
    for name in ["crate", "super", "Self", "_", "self"] {
        for rust in [
            format!("pub struct r#{name} {{ pub value:i64 }}"),
            format!("pub struct Packet {{ pub r#{name}:i64 }}"),
        ] {
            let f = Fixture::new();
            f.sources("import native; fn main() {}", &rust);
            let output = f.command(&["check", "--offline"]);
            assert!(!output.status.success(), "{rust}");
        }
    }
    // Rust keywords with legal raw spellings must still round-trip.
    let f = Fixture::new();
    f.sources("import native::type; import native::echo; fn main() { println(echo(new type(42)).mod == 42); }",
        "pub struct r#type { pub r#mod:i64 } pub fn echo(v: r#type) -> r#type { v }");
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n");
}

#[test]
fn nonblocking_opaque_close_runs_on_task_cancel() {
    let f = Fixture::new();
    f.reviewed_sources(
        r#"
import native::Resource; import native::resource; import native::drops; import native::created; import native::mark; import native::Resource_close;
fn hold() {
    let resource = resource();
    defer Resource_close(resource);
    // Signal only once the cleanup is registered: a cancel requested
    // between `resource()` and the `defer` would rightly skip it.
    mark();
    let gate = Channel<i64>::new(); gate.recv();
}
fn main() {
    let task = spawn hold();
    while !created() { yield(); }
    task.cancel();
    task.join_result();
    println(task.is_cancelled());
    println(drops());
}
"#,
        r#"
use std::sync::atomic::{AtomicI64, Ordering};
static CREATED: AtomicI64 = AtomicI64::new(0);
static DROPS: AtomicI64 = AtomicI64::new(0);
pub struct Resource;
impl Drop for Resource { fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); } }
pub fn resource() -> Box<Resource> { Box::new(Resource) }
pub fn mark() { CREATED.store(1, Ordering::SeqCst); }
pub fn created() -> bool { CREATED.load(Ordering::SeqCst) != 0 }
pub fn drops() -> i64 { DROPS.load(Ordering::SeqCst) }
"#,
    );
    let output = f.successful(&["run", "--offline"]);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n1\n");
}

#[test]
fn nonblocking_opaque_review_does_not_allow_socket_wait_under_lock() {
    let f = Fixture::new();
    f.reviewed_sources(
        r#"
import std::net;
import native::Resource; import native::resource; import native::Resource_close;
fn main() { let resource = resource(); Resource_close(resource); }
"#,
        "pub struct Resource; pub fn resource() -> Box<Resource> {Box::new(Resource)}",
    );
    let source = fs::read_to_string(f.root.join("src/main.wi")).unwrap();
    let source = source.replace(
        "fn main() { let resource = resource(); Resource_close(resource); }",
        r#"
fn wait(listener: TcpListener) { net::accept_async(listener).join(); }
fn main() {
    let m = Mutex::new(0);
    let listener = net::bind("127.0.0.1:0").unwrap();
    lock m as value { wait(listener); }
}
"#,
    );
    fs::write(f.root.join("src/main.wi"), source).unwrap();
    let output = f.command(&["check", "."]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("E2604"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn nonblocking_opaque_close_review_controls_direct_execution() {
    let f = Fixture::new();
    let rust = "pub struct Resource; pub fn resource() -> Box<Resource> {Box::new(Resource)}";
    let template = r#"import native::Resource; import native::resource; import native::Resource_close;
    fn main() { let r = resource(); defer Resource_close(r); }
    "#;
    f.reviewed_sources(template, rust);
    let reviewed_rust = fs::read_to_string(f.root.join("src/native.rs")).unwrap();
    let function_only =
        reviewed_rust.replace("#[willow::assume(no_block)] pub struct", "pub struct");
    f.sources(template, &function_only);
    let output = f.command(&["check", "."]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rust_nonblocking_review_required"));
    // A renewed function-only review must leave cleanup on the blocking pool.
    f.reviewed_sources(template, &function_only);
    let output = f.successful(&["query", "rust-bridge", "--format", "json"]);
    let query: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let close = query["bridges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| {
            s["symbol"]
                .as_str()
                .is_some_and(|s| s.ends_with("::Resource_close"))
        })
        .unwrap();
    assert_eq!(close["execution"], "blocking_pool_in_task");
    f.successful(&["run", "--offline"]);
    f.sources(
        template,
        &format!("{function_only}\n// changed destructor review input"),
    );
    let output = f.command(&["build", "--offline"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("rust_nonblocking_review_required"));
}

#[test]
fn u8_scalar_native_abi_and_aggregate_payloads() {
    let f = Fixture::new();
    f.sources(
        r#"
import std::collections::Array;
import native::byte; import native::maybe; import native::result; import native::bytes;

fn main() {
 println(byte(255)); let indirect = byte; println(indirect(128));
 println(maybe(Some(255)).unwrap()); println(maybe(None).is_none());
 println(result(Ok(200)).unwrap()); println(result(Err(255)).unwrap_err());
 println(bytes([0, 128, 255]).to_string());
}
"#,
        r#"
pub fn byte(x: u8) -> u8 { x }
pub fn maybe(x: Option<u8>) -> Option<u8> { x }
pub fn result(x: Result<u8, u8>) -> Result<u8, u8> { x }
pub fn bytes(x: &[u8]) -> Vec<u8> { x.to_vec() }
"#,
    );
    for args in [
        vec!["run", "--offline"],
        vec!["run", "--offline", "--release"],
    ] {
        let output = f.successful(&args);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "255\n128\n255\ntrue\n200\n255\n[0, 128, 255]\n"
        );
    }
}

#[test]
fn scalar_widths_native_abi_and_aggregate_payloads() {
    use std::fmt::Write;

    let mut declarations = String::from("import std::collections::Array;\n");
    let mut body = String::from("fn main() {\n");
    let mut rust = String::new();
    let mut expected = String::new();
    for (ty, boundary, other) in [
        ("i64", "-9223372036854775808", "9223372036854775807"),
        ("i8", "-128", "127"),
        ("i16", "-32768", "32767"),
        ("i32", "-2147483648", "2147483647"),
        ("u16", "65535", "32768"),
        ("u32", "4294967295", "2147483648"),
        ("u64", "18446744073709551615", "9223372036854775808"),
    ] {
        writeln!(
            declarations,
            "import native::scalar_{ty};
             import native::mixed_{ty};
             import native::maybe_{ty};
             import native::result_{ty};
             import native::array_{ty};"
        )
        .unwrap();
        writeln!(
            rust,
            "pub fn scalar_{ty}(x: {ty}) -> {ty} {{ assert_eq!(x, {boundary}); x }}
             pub fn mixed_{ty}(x: {ty}, witness: Option<{ty}>) -> {ty} {{
                 assert_eq!(x, {boundary}); assert_eq!(witness, Some({boundary})); x
             }}
             pub fn maybe_{ty}(x: Option<{ty}>) -> Option<{ty}> {{ x }}
             pub fn result_{ty}(x: Result<{ty}, {ty}>) -> Result<{ty}, {ty}> {{ x }}
             pub fn array_{ty}(x: Vec<{ty}>) -> Vec<{ty}> {{
                 assert_eq!(x, vec![{boundary}, 0, {other}]); x
             }}"
        )
        .unwrap();
        writeln!(
            body,
            "println(\"{ty}\");
             let value_{ty}: {ty} = {boundary};
             println(scalar_{ty}(value_{ty}) == value_{ty});
             let indirect_{ty} = scalar_{ty};
             println(indirect_{ty}(value_{ty}) == value_{ty});
             println(mixed_{ty}(value_{ty}, Some(value_{ty})) == value_{ty});
             let indirect_mixed_{ty} = mixed_{ty};
             println(indirect_mixed_{ty}(value_{ty}, Some(value_{ty})) == value_{ty});
             println(maybe_{ty}(Some(value_{ty})).unwrap() == value_{ty});
             println(maybe_{ty}(None).is_none());
             let indirect_maybe_{ty} = maybe_{ty};
             println(indirect_maybe_{ty}(Some(value_{ty})).unwrap() == value_{ty});
             println(result_{ty}(Ok(value_{ty})).unwrap() == value_{ty});
             println(result_{ty}(Err(value_{ty})).unwrap_err() == value_{ty});
             let values_{ty}: Array<{ty}> = array_{ty}([value_{ty}, 0, {other}]);
             println(values_{ty}.len() == 3 && values_{ty}[0] == value_{ty}
                 && values_{ty}[1] == 0 && values_{ty}[2] == {other});
             values_{ty}.push(value_{ty}); gc_collect();
             println(values_{ty}[3] == value_{ty});"
        )
        .unwrap();
        writeln!(expected, "{ty}").unwrap();
        expected.push_str(&"true\n".repeat(11));
    }
    append_char_bridge_cases(&mut declarations, &mut body, &mut rust, &mut expected);
    body.push_str("}\n");
    declarations.push_str(&body);
    let f = Fixture::new();
    f.sources(&declarations, &rust);
    for args in [
        vec!["run", "--offline"],
        vec!["run", "--offline", "--release"],
    ] {
        let output = f.successful(&args);
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }
}

fn append_char_bridge_cases(
    declarations: &mut String,
    body: &mut String,
    rust: &mut String,
    expected: &mut String,
) {
    use std::fmt::Write;

    declarations.push_str(
        "import native::scalar_char;
         import native::mixed_char;
         import native::maybe_char;
         import native::result_char;
         import native::array_char;\n",
    );
    rust.push_str(
        r#"
pub fn scalar_char(x: char) -> char { x }
pub fn mixed_char(x: char, witness: Option<char>) -> char {
    assert!(matches!(x, '\0' | '🌲' | '\u{10ffff}'));
    assert_eq!(witness, Some(x)); x
}
pub fn maybe_char(x: Option<char>) -> Option<char> { x }
pub fn result_char(x: Result<char, char>) -> Result<char, char> { x }
pub fn array_char(x: Vec<char>) -> Vec<char> {
    assert_eq!(x, vec!['\0', '🌲', '\u{10ffff}']); x
}
"#,
    );
    for (name, value) in [
        ("nul", r"'\0'"),
        ("supplementary", "'🌲'"),
        ("max", r"'\u{10ffff}'"),
    ] {
        writeln!(
            body,
            "println(\"char_{name}\");
             let char_{name}: char = {value};
             println(scalar_char(char_{name}) == char_{name});
             let indirect_char_{name} = scalar_char;
             println(indirect_char_{name}(char_{name}) == char_{name});
             println(mixed_char(char_{name}, Some(char_{name})) == char_{name});
             let indirect_mixed_char_{name} = mixed_char;
             println(indirect_mixed_char_{name}(char_{name}, Some(char_{name})) == char_{name});
             println(maybe_char(Some(char_{name})).unwrap() == char_{name});
             println(result_char(Ok(char_{name})).unwrap() == char_{name});
             println(result_char(Err(char_{name})).unwrap_err() == char_{name});"
        )
        .unwrap();
        writeln!(expected, "char_{name}").unwrap();
        expected.push_str(&"true\n".repeat(7));
    }
    body.push_str(
        r"println(maybe_char(None).is_none());
          let chars: Array<char> = array_char(['\0', '🌲', '\u{10ffff}']);
          println(chars.len() == 3 && chars[0] == '\0' && chars[1] == '🌲'
              && chars[2] == '\u{10ffff}');
          chars.push('🌲'); gc_collect(); println(chars[3] == '🌲');",
    );
    expected.push_str(&"true\n".repeat(3));
}

#[path = "rust_scalar_bridge/blocking_pool.rs"]
mod blocking_pool;
