#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    reason = "Integration fixtures fail on invalid native tool output"
)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use willow_compiler::toolchain::{HostToolchain, Toolchain};
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "willow-c-adapters-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn prepare(&self, language: &str) {
        success(
            Command::new("python3")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("example/native_adapters/prepare.py"),
                )
                .arg(language)
                .arg(&self.0)
                .output()
                .unwrap(),
        );
    }
    fn willow(&self, command: &str, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .arg(command)
            .arg(&self.0)
            .args(extra)
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .replace("\r\n", "\n")
}
#[test]
fn native_adapter_c_scalars_strings_bytes_errors_and_allocator_counts() {
    let f = Fixture::new();
    f.prepare("c");
    let stdout = success(f.willow("run", &["--offline"]));
    assert!(stdout.ends_with("42\nhello 世界\n3\nnative_length_invalid\nnative_utf8_invalid\nnative_ownership_invalid\nnative call failed\nnative_length_invalid\nnative_length_invalid\ntrue\n"), "{stdout}");
    assert_eq!(success(f.willow("run", &["--frozen"])), stdout);
    fs::write(f.0.join("native/adapter.c"), "#error changed\n").unwrap();
    let output = f.willow("build", &["--frozen"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("native_digest_mismatch"));
}
#[test]
fn native_adapter_cancelled_blocking_call_releases_c_allocation() {
    let f = Fixture::new();
    f.prepare("c");
    let path = f.0.join("src/native.rs");
    let mut native = fs::read_to_string(&path).unwrap();
    native.push_str(
        r#"
        use std::sync::{Mutex, Condvar, atomic::{AtomicBool, Ordering}};
        static STARTED: AtomicBool = AtomicBool::new(false);
        static DONE: AtomicBool = AtomicBool::new(false);
        static RELEASE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
        pub fn started() -> bool { STARTED.load(Ordering::SeqCst) }
        pub fn done() -> bool { DONE.load(Ordering::SeqCst) }
        pub fn release() { *RELEASE.0.lock().unwrap() = true; RELEASE.1.notify_one(); }
        pub fn held() -> String {
            let buffer = response(b"owned across cancellation", UTF8, 0).unwrap();
            STARTED.store(true, Ordering::SeqCst);
            let guard = RELEASE.0.lock().unwrap();
            let _guard = RELEASE.1.wait_while(guard, |released| !*released).unwrap();
            let output = buffer.copy_utf8(1024).unwrap();
            DONE.store(true, Ordering::SeqCst);
            output
        }
    "#,
    );
    fs::write(path, native).unwrap();
    fs::write(
        f.0.join("src/main.wi"),
        r#"import native;
        fn work() -> String { return native::held(); }
        fn main() {
            let h = spawn work();
            while !native::started() { yield(); }
            h.cancel(); native::release(); println((h.join_result()).is_err());
            while !native::done() { yield(); }
            println(native::allocations()); println(native::releases());
        }
    "#,
    )
    .unwrap();
    assert!(success(f.willow("run", &["--offline"])).ends_with("true\n1\n1\n"));
}
#[test]
fn native_adapter_cpp_objects_exceptions_and_generation_checked_close() {
    let f = Fixture::new();
    f.prepare("cpp");
    assert!(success(f.willow("run", &["--offline"])).ends_with("42\nC++ exception contained\n0\n"));
    fs::write(f.0.join("src/main.wi"), r#"import native;
        fn main() { match native::Counter::new(7) { Ok(c) => { c.close(); c.close(); } Err(e) => println(e) } }
    "#).unwrap();
    let output = f.willow("run", &["--offline"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("closed") || error.contains("consumed"),
        "{error}"
    );
    fs::write(f.0.join("src/main.wi"), r#"import native;
        fn main() { match native::Counter::new(7) { Ok(c) => { c.close(); match native::Counter::new(9) { Ok(d) => { use owned = d; match c.read() { Ok(n) => println(n), Err(e) => println(e) } } Err(e) => println(e) } } Err(e) => println(e) } }
    "#).unwrap();
    let output = f.willow("run", &["--offline"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("closed") || error.contains("consumed"),
        "{error}"
    );
}
#[test]
fn native_adapter_c_header_packing_and_callback_queue_lifetime() {
    let f = Fixture::new();
    let header = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/willow_abi/include");
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native_adapters/callbacks.c");
    let object = f.0.join("callbacks.o");
    success(
        Command::new("cc")
            .args(["-std=c11", "-c"])
            .arg(&source)
            .arg("-I")
            .arg(&header)
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap(),
    );
    // The object is plain C: no Willow codegen, so no debugger metadata
    // symbol to retain (Apple's `-u` would make it a hard link error).
    let mut target = willow_compiler::CompilerOptions::debug().target;
    target.emit_debug_info = false;
    let toolchain = HostToolchain::new(&target);
    let runtime = toolchain.resolve_runtime_library().unwrap();
    let executable = f.0.join("callbacks");
    assert!(
        toolchain
            .link(&object, &runtime, executable.to_str().unwrap())
            .unwrap()
            .success()
    );
    assert_eq!(
        success(Command::new(executable).output().unwrap()),
        "C callbacks: retained, cancelled, shutdown\n"
    );
    let bad = f.0.join("packed.c");
    fs::write(
        &bad,
        "#pragma pack(push, 1)\n#include \"willow_native.h\"\n",
    )
    .unwrap();
    for compiler in ["cc", "c++"] {
        let output = Command::new(compiler)
            .arg("-c")
            .arg(&bad)
            .arg("-I")
            .arg(&header)
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("native_buffer_packing"));
    }
}

#[test]
fn native_adapter_rejects_cross_library_symbol_conflicts() {
    let f = Fixture::new();
    f.prepare("c");
    let path = f.0.join("project.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    let library = &manifest[manifest.find("[native.libraries.demo]").unwrap()..];
    let manifest = manifest.replace("roots = [\"demo\"]", "roots = [\"demo\", \"duplicate\"]")
        + &library.replace("native.libraries.demo", "native.libraries.duplicate");
    fs::write(path, manifest).unwrap();
    let output = f.willow("build", &["--offline"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("native_symbol_conflict"), "{error}");
}
