//! Shared process, filesystem, and temporary-project fixtures.

pub(super) use std::fs;
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

#[path = "process.rs"]
mod process;
pub(super) use process::TestCommand;
pub(super) use process::{TestChild, wait_with_timeout};

pub(super) static COUNTER: AtomicU32 = AtomicU32::new(0);

pub(super) fn unique_test_id() -> String {
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}_{}", std::process::id(), counter)
}

pub(super) fn temp_path(path: impl AsRef<Path>) -> String {
    std::env::temp_dir()
        .join(path)
        .to_string_lossy()
        .into_owned()
}

/// Mirrors the host toolchain's intermediate-object naming convention.
pub(super) fn object_path(bin_path: &str) -> String {
    if cfg!(all(target_os = "windows", target_env = "msvc")) {
        format!("{bin_path}.obj")
    } else {
        format!("{bin_path}.o")
    }
}

pub(super) fn remove_output_artifacts(bin_path: &str) {
    let _ = fs::remove_file(bin_path);
    let _ = fs::remove_file(format!("{bin_path}.wsmap"));
    let _ = fs::remove_dir_all(format!("{bin_path}.dSYM"));
}

pub(super) fn contains_path_fragment(haystack: &str, slash_fragment: &str) -> bool {
    haystack.contains(slash_fragment) || haystack.contains(&slash_fragment.replace('/', "\\"))
}

pub(super) struct RuntimeStaticlib {
    path: PathBuf,
    root: PathBuf,
}

impl RuntimeStaticlib {
    /// The name a bundle must use: `path` may be a process-private link.
    pub(super) fn archive_name(&self) -> std::ffi::OsString {
        self.path.file_name().unwrap().to_owned()
    }
}

impl std::ops::Deref for RuntimeStaticlib {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<std::ffi::OsStr> for RuntimeStaticlib {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

impl Drop for RuntimeStaticlib {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(super) fn build_runtime_staticlib(release: bool) -> RuntimeStaticlib {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"));
    let root = target.join("runtime-fixtures").join(unique_test_id());
    fs::create_dir_all(&root).unwrap();
    let mut runtime = RuntimeStaticlib {
        path: PathBuf::new(),
        root,
    };
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "support::runtime_staticlib_fixture",
            "--nocapture",
        ])
        .env("WILLOW_RUNTIME_FIXTURE_DIR", &runtime.root)
        .env(
            "WILLOW_RUNTIME_FIXTURE_RELEASE",
            if release { "1" } else { "0" },
        )
        .test_compile_output(Duration::from_secs(600))
        .unwrap();
    assert!(output.status.success(), "runtime build failed: {output:?}");
    runtime.path = runtime
        .root
        .join(fs::read_to_string(runtime.root.join("archive-name")).unwrap());
    runtime
}

/// Cargo's build/lock waits must also belong to a deadline-owned process tree.
#[test]
fn runtime_staticlib_fixture() {
    let Some(root) = std::env::var_os("WILLOW_RUNTIME_FIXTURE_DIR").map(PathBuf::from) else {
        return;
    };
    use willow_compiler::toolchain::Toolchain;
    let mut options = if std::env::var("WILLOW_RUNTIME_FIXTURE_RELEASE").as_deref() == Ok("1") {
        willow_compiler::CompilerOptions::release()
    } else {
        willow_compiler::CompilerOptions::debug()
    };
    options.target.cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
    let toolchain = willow_compiler::toolchain::HostToolchain::new(&options.target);
    let path = toolchain
        .resolve_runtime_library()
        .expect("runtime build failed");
    let origin = toolchain.runtime_library_origin(&path);
    let name = origin.file_name().unwrap();
    let snapshot = root.join(name);
    // Unix builds replace the artifact, so a hard link retains the resolved
    // inode. Windows holds the build lock while we copy the archive privately.
    #[cfg(unix)]
    if fs::hard_link(&path, &snapshot).is_err() {
        fs::copy(&path, &snapshot).unwrap();
    }
    #[cfg(not(unix))]
    fs::copy(&path, &snapshot).unwrap();
    fs::write(root.join("archive-name"), name.to_str().unwrap()).unwrap();
}

pub(super) fn collect_wi_files(root: &str) -> Vec<String> {
    fn visit(dir: &Path, files: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap_or_else(|err| {
            panic!("failed to read directory {}: {err}", dir.display());
        }) {
            let path = entry.expect("failed to read directory entry").path();
            if path.is_dir() {
                visit(&path, files);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("wi") {
                files.push(path.to_string_lossy().replace('\\', "/"));
            }
        }
    }

    let mut files = Vec::new();
    visit(Path::new(root), &mut files);
    files.sort();
    files
}

/// Runnable entry files in both catalogs: user-facing `example/` programs and
/// the compiler/runtime regression programs under `tests/regressions/`.
pub(super) fn collect_runnable_example_entries() -> Vec<String> {
    ["example", "tests/regressions"]
        .into_iter()
        .flat_map(collect_wi_files)
        .filter(|path| !path.contains("/future/"))
        .filter(|path| {
            fs::read_to_string(path)
                .map(|source| source.contains("fn main(") && !source.contains("// test: manual"))
                .unwrap_or(false)
        })
        .collect()
}

pub(super) fn compile_and_run(source: &str) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let output = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .test_output()
        .expect("failed to run compiler");

    if !output.status.success() {
        eprintln!(
            "compiler stdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        eprintln!(
            "compiler stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (String::new(), false);
    }

    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

/// Compile and run a program with `--release`, for perspectives that must hold
/// with optimizations on (debug-only instrumentation absent).
pub(super) fn compile_and_run_release(source: &str) -> (String, bool) {
    compile_and_run_with_build_args(source, &["--release"])
}

/// Release build with overflow checks turned off, the opt-out that wraps.
pub(super) fn compile_and_run_release_unchecked(source: &str) -> (String, bool) {
    compile_and_run_with_build_args(source, &["--release", "--overflow-checks=false"])
}

fn compile_and_run_with_build_args(source: &str, build_args: &[&str]) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let output = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .args(build_args)
        .test_output()
        .expect("failed to run compiler");

    if !output.status.success() {
        eprintln!(
            "compiler stdout:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        eprintln!(
            "compiler stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (String::new(), false);
    }

    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

#[test]
fn timeout_reader_child() {
    let Ok(mode) = std::env::var("WILLOW_TIMEOUT_READER_CHILD") else {
        return;
    };
    use std::io::Write;
    std::io::stdout().write_all(&vec![1; 256 * 1024]).unwrap();
    std::io::stderr().write_all(&vec![2; 256 * 1024]).unwrap();
    if mode == "hang" {
        // Only the parent's timeout/kill may end this fixture. A delayed
        // parent must never mistake a finite sleep's exit for completion.
        loop {
            std::thread::park();
        }
    }
}

fn output_child(mode: &str) -> TestChild {
    Command::new(std::env::current_exe().unwrap())
        .args(["support::timeout_reader_child", "--exact", "--nocapture"])
        .env("WILLOW_TIMEOUT_READER_CHILD", mode)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .test_spawn()
        .unwrap()
}

#[test]
fn timeout_capture_drains_both_large_pipes() {
    let (output, timed_out) = wait_with_timeout(output_child("data"), Duration::from_secs(10));
    assert!(!timed_out);
    assert!(output.status.success());
    assert_eq!(
        output.stdout.iter().filter(|&&b| b == 1).count(),
        256 * 1024
    );
    assert_eq!(
        output.stderr.iter().filter(|&&b| b == 2).count(),
        256 * 1024
    );
}

#[test]
fn runtime_env_failure_preserves_stderr_diagnostics() {
    let (output, ok) = compile_and_run_with_runtime_env(
        "fn main() { panic(\"capture failure diagnostic\"); }",
        &[],
        Duration::from_secs(10),
    );
    assert!(!ok);
    assert!(output.contains("capture failure diagnostic"), "{output}");
}

#[test]
fn timeout_capture_still_terminates_a_stalled_child() {
    let (output, timed_out) = wait_with_timeout(output_child("hang"), Duration::from_secs(2));
    assert!(timed_out);
    assert!(!output.status.success());
}

/// Compile and run a program with a hard runtime deadline.
///
/// Returns `(stdout+stderr, binary_exit_ok, timed_out)`. This is reserved for
/// regressions whose broken behavior can park forever; ordinary tests should
/// continue to use `compile_and_run`.
pub(super) fn compile_and_run_with_env_timeout(
    source: &str,
    env: &[(&str, &str)],
    timeout: Duration,
) -> (String, bool, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_timeout_test_{id}.wi"));
    let bin_path = temp_path(format!("willow_timeout_test_{id}"));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut compiler_cmd = Command::new(compiler);
    compiler_cmd.args(["build", &src_path, "-o", &bin_path]);
    for (key, value) in env {
        compiler_cmd.env(key, value);
    }
    let compiled = compiler_cmd.test_output().expect("failed to run compiler");
    if !compiled.status.success() {
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&compiled.stdout),
            String::from_utf8_lossy(&compiled.stderr)
        );
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (combined, false, false);
    }

    let mut command = Command::new(&bin_path);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let child = command.test_spawn().expect("failed to run binary");
    let (output, timed_out) = wait_with_timeout(child, timeout);

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (combined, output.status.success() && !timed_out, timed_out)
}

/// Like `compile_and_run` but returns `(stdout+stderr, binary_exit_ok)`.
/// Use this when the test needs to observe the binary's exit status (e.g. panic tests).
pub(super) fn compile_and_run_check_exit(source: &str) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_exit_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_exit_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let status = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .stderr(Stdio::null())
        .test_status()
        .expect("failed to run compiler");

    if !status.success() {
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (String::new(), false);
    }

    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (combined, out.status.success())
}

/// Like `compile_and_run` but runs the binary with `WILLOW_GC_STRESS=alloc`, so
/// the garbage collector runs on *every* allocation.  This turns latent
/// GC-rooting bugs in generated code (a live value not rooted across an
/// allocation) into deterministic failures instead of rare, load-dependent
/// crashes.  Returns `(stdout+stderr, binary_exit_ok)`.
pub(super) fn compile_and_run_gc_stress(source: &str) -> (String, bool) {
    compile_and_run_gc_stress_mode(source, "alloc")
}

pub(super) fn compile_and_run_gc_stress_all(source: &str) -> (String, bool) {
    compile_and_run_gc_stress_mode(source, "all")
}

pub(super) fn compile_and_run_gc_stress_mode(source: &str, mode: &str) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_gcstress_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_gcstress_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let compiler_output = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .test_output()
        .expect("failed to run compiler");

    if !compiler_output.status.success() {
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (
            format!(
                "{}{}",
                String::from_utf8_lossy(&compiler_output.stdout),
                String::from_utf8_lossy(&compiler_output.stderr)
            ),
            false,
        );
    }

    let out = Command::new(&bin_path)
        .env("WILLOW_GC_STRESS", mode)
        .test_output()
        .expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (combined, out.status.success())
}

/// Like `compile_and_run` but runs the binary with extra environment variables.
///
/// Returns `(output, ok)`. `ok` is false when compilation fails OR when the
/// compiled binary exits unsuccessfully; a program that prints the expected
/// stdout and then aborts must not report success. On a
/// successful run `output` is stdout only, so snapshot expectations stay
/// stable; on binary failure it is stdout followed by stderr, so the runtime
/// diagnostic is visible in the test failure.
pub(super) fn compile_and_run_with_env(source: &str, env: &[(&str, &str)]) -> (String, bool) {
    compile_and_run_with_args_env(source, &[], env)
}

/// Release build with `env` set for both the compiler and the program. Debug
/// builds keep source bindings rooted until their scope ends for debuggers, so
/// last-use release is observable only without debug information.
#[allow(dead_code, reason = "Used by the GC-stress lifetime test binary")]
pub(super) fn compile_and_run_release_with_env(
    source: &str,
    env: &[(&str, &str)],
) -> (String, bool) {
    compile_and_run_with_args_env(source, &["--release"], env)
}

fn compile_and_run_with_args_env(
    source: &str,
    build_args: &[&str],
    env: &[(&str, &str)],
) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_env_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_env_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut compiler_cmd = Command::new(compiler);
    compiler_cmd
        .args(["build", &src_path, "-o", &bin_path])
        .args(build_args);
    for (key, value) in env {
        compiler_cmd.env(key, value);
    }
    let compiled = compiler_cmd.test_output().expect("failed to run compiler");

    if !compiled.status.success() {
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        eprintln!(
            "compiler failed: {}{}",
            String::from_utf8_lossy(&compiled.stdout),
            String::from_utf8_lossy(&compiled.stderr)
        );
        return (String::new(), false);
    }

    let mut cmd = Command::new(&bin_path);
    for (key, value) in env {
        cmd.env(key, value);
    }
    let out = cmd.test_output().expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return (stdout, true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    eprintln!(
        "runtime failed: status={}, env={env:?}\n{stderr}",
        out.status
    );
    (format!("{stdout}{stderr}"), false)
}

/// Compiles `source` and returns every symbol name referenced by a relocation
/// in the emitted *object file* — that is, the symbols the generated machine
/// code actually reaches out to.
///
/// This is the only vantage point from which "the backend emitted a call to X"
/// is observable, and relocations specifically are the signal:
///
///   * the linked executable cannot answer the question at all, because the
///     runtime staticlib contributes definitions from any pulled-in archive
///     member, so a binary listing cannot separate "this program calls it"
///     from "it was linked in";
///   * the object's *symbol table* cannot answer it either, because the backend
///     declares the whole runtime ABI as imports up front — every
///     `RUNTIME_SYMBOLS` entry is an undefined symbol in every object we emit,
///     used or not.
///
/// A relocation exists only where an instruction refers to the symbol, so this
/// list is the emitted call graph's external edges. `WILLOW_KEEP_OBJECT=1`
/// keeps the intermediate object alive past linking so it can be parsed here.
///
/// Names are normalised by stripping leading underscores, because Mach-O
/// prefixes every C symbol with `_` while ELF and COFF/x86_64 do not.
pub(super) fn compile_and_collect_relocation_targets(
    source: &str,
    env: &[(&str, &str)],
) -> Vec<String> {
    let mut names = compile_and_collect_relocation_targets_all(source, env);
    names.dedup();
    names
}

/// The non-deduplicated form of [`compile_and_collect_relocation_targets`].
/// Useful when an optimization removes one call site but another intentional
/// call to the same ABI symbol remains in the object.
pub(super) fn compile_and_collect_relocation_targets_all(
    source: &str,
    env: &[(&str, &str)],
) -> Vec<String> {
    compile_and_collect_relocation_targets_mode(source, env, false)
}

pub(super) fn compile_and_collect_relocation_targets_mode(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
) -> Vec<String> {
    let mut names: Vec<String> = compile_and_collect_relocations_by_section(source, env, release)
        .into_iter()
        .map(|(_section, name)| name)
        .collect();
    names.sort();
    names
}

/// Every relocation as `(section role, target symbol)`, where the role is
/// `"text"` for an executable section and `"data"` for everything else.
///
/// An instruction that calls or addresses a symbol lives in a text section; a
/// vtable or class-descriptor slot that holds the same symbol's address is a
/// data relocation. Counting them apart is the difference between "this many
/// call sites were emitted" and "this many tables mention the function".
///
pub(super) fn compile_and_collect_relocations_by_section(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
) -> Vec<(String, String)> {
    collect_codegen_events(source, env, release, false)
}

fn collect_codegen_events(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
    inline_reads: bool,
) -> Vec<(String, String)> {
    collect_codegen_events_with_overflow(source, env, release, inline_reads, None)
}

pub(super) fn collect_codegen_events_with_overflow(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
    inline_reads: bool,
    overflow_checks: Option<bool>,
) -> Vec<(String, String)> {
    collect_codegen_events_detail(
        source,
        env,
        release,
        inline_reads,
        overflow_checks,
        false,
        false,
    )
}

/// Attribute text relocations to their emitting function, while data retains
/// its section role. This separates user-body duplication from ABI adapters.
pub(super) fn compile_and_collect_relocations_by_function(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
) -> Vec<(String, String)> {
    collect_codegen_events_detail(source, env, release, false, None, true, false)
}

/// Count optimized call instructions, retaining data slots and inline operations.
pub(super) fn compile_and_collect_operation_events(
    source: &str,
    release: bool,
) -> Vec<(String, String)> {
    collect_codegen_events_detail(source, &[], release, true, None, true, true)
}

fn collect_codegen_events_detail(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
    inline_reads: bool,
    overflow_checks: Option<bool>,
    function_roles: bool,
    call_sites: bool,
) -> Vec<(String, String)> {
    use object::read::{Object, ObjectSection, ObjectSymbol, RelocationTarget};

    let id = unique_test_id();
    let src_path = temp_path(format!("willow_obj_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_obj_test_{}", id));
    let obj_path = object_path(&bin_path);

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut command = Command::new(compiler);
    command
        .args(["build", &src_path, "-o", &bin_path])
        .env("WILLOW_KEEP_OBJECT", "1");
    if release {
        command.arg("--release");
    }
    if let Some(checks) = overflow_checks {
        command.arg(format!("--overflow-checks={checks}"));
    }
    for (key, value) in env {
        command.env(key, value);
    }
    if inline_reads || call_sites {
        command.env("WILLOW_PANIC_DEPTH_LOAD_LOG", "1");
    }
    let output = command.test_output().expect("failed to run compiler");
    assert!(
        output.status.success(),
        "compilation failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let bytes = fs::read(&obj_path)
        .unwrap_or_else(|err| panic!("intermediate object {obj_path} unreadable: {err}"));
    let object = object::File::parse(&*bytes)
        .unwrap_or_else(|err| panic!("intermediate object {obj_path} unparseable: {err}"));

    let mut definitions: std::collections::HashMap<_, Vec<_>> = std::collections::HashMap::new();
    if function_roles {
        for symbol in object.symbols() {
            if symbol.kind() == object::SymbolKind::Text
                && let Some(section) = symbol.section_index()
                && let Ok(name) = symbol.name()
            {
                definitions
                    .entry(section)
                    .or_default()
                    .push((symbol.address(), name));
            }
        }
        for symbols in definitions.values_mut() {
            symbols.sort_unstable();
        }
    }
    let mut names: Vec<(String, String)> = Vec::new();
    for section in object.sections() {
        // Debug/unwind metadata also points at function bodies. Those records
        // are neither call instructions nor class/interface table entries.
        let section_name = section.name().unwrap_or("");
        if section.kind() == object::SectionKind::Debug
            || [".debug", ".zdebug", "__debug"]
                .iter()
                .any(|prefix| section_name.starts_with(prefix))
            || matches!(
                section.name().unwrap_or(""),
                ".eh_frame" | "__eh_frame" | "__compact_unwind" | ".pdata" | ".xdata"
            )
        {
            continue;
        }
        let role = if section.kind() == object::SectionKind::Text {
            "text"
        } else {
            "data"
        };
        if call_sites && role == "text" {
            continue;
        }
        for (offset, relocation) in section.relocations() {
            // AArch64 Mach-O PIC address loads have two relocation records.
            if object.architecture() == object::Architecture::Aarch64
                && matches!(
                    relocation.flags(),
                    object::RelocationFlags::MachO { r_type, .. }
                        if r_type == object::macho::ARM64_RELOC_GOT_LOAD_PAGEOFF12
                            || r_type == object::macho::ARM64_RELOC_PAGEOFF12
                )
            {
                continue;
            }
            let RelocationTarget::Symbol(index) = relocation.target() else {
                continue;
            };
            let Ok(symbol) = object.symbol_by_index(index) else {
                continue;
            };
            if let Ok(name) = symbol.name() {
                let owner = if function_roles && role == "text" {
                    let symbols = &definitions[&section.index()];
                    let address = section.address() + offset;
                    let after = symbols.partition_point(|(start, _)| *start <= address);
                    assert!(after > 0, "text relocation has no owning function");
                    symbols[after - 1].1.trim_start_matches('_')
                } else {
                    role
                };
                names.push((owner.to_string(), name.trim_start_matches('_').to_string()));
            }
        }
    }
    if call_sites {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let adapters: std::collections::HashMap<String, String> = stderr
            .lines()
            .filter_map(|line| {
                Some(
                    serde_json::from_str(line.strip_prefix("[runtime-adapter]")?)
                        .expect("adapter record"),
                )
            })
            .collect();
        names.extend(stderr.lines().filter_map(|line| {
            let row = line.strip_prefix("[call-site]")?;
            let (owner, target): (String, String) =
                serde_json::from_str(row).expect("call-site record");
            // Attribute a shared runtime adapter at its callers, not its body.
            if adapters.contains_key(&owner) {
                return None;
            }
            let target = adapters.get(&target).cloned().unwrap_or(target);
            Some((owner, target))
        }));
    }
    if inline_reads {
        names.extend(
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .filter_map(|line| match line {
                    "[panic-depth-load]" => Some("inline_panic_depth"),
                    "[sync-gate-load]" => Some("inline_sync_gate"),
                    "[mark-phase-load]" => Some("inline_mark_phase"),
                    "[indirect-leaf-expand]" => Some("indirect_leaf_expand"),
                    "[array-literal-allocation]" => Some("array_literal_allocation"),
                    _ => None,
                })
                .map(|event| ("inline-read".to_string(), event.to_string())),
        );
        names.extend(
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .filter_map(|line| {
                    let count = line.strip_prefix("[root-reservation:")?.strip_suffix(']')?;
                    Some(("inline-root".to_string(), format!("root_capacity_{count}")))
                }),
        );
        // Root-effect tests count operations regardless of lowering strategy.
        for (_, name) in &mut names {
            let normalized = match name.as_str() {
                "willow_push_root" => Some("root_push"),
                "willow_pop_roots" => Some("root_pop"),
                "willow_root_depth" => Some("root_depth"),
                _ => None,
            };
            if let Some(normalized) = normalized {
                *name = normalized.to_string();
            }
        }
        names.extend(
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .filter_map(|line| {
                    let event = match line {
                        "[inline-root-push]" => "root_push",
                        "[inline-root-pop]" => "root_pop",
                        "[inline-root-depth]" => "root_depth",
                        _ => return None,
                    };
                    Some(("inline-root".to_string(), event.to_string()))
                }),
        );
    }
    names.sort();
    assert!(
        !names.is_empty(),
        "no relocations found in {obj_path}; the inspection itself is broken"
    );

    let _ = fs::remove_file(&src_path);
    let _ = fs::remove_file(&obj_path);
    remove_output_artifacts(&bin_path);

    names
}

/// Total bytes of the executable sections in the object compiled from
/// `source`. Section sizes exist in every object format, unlike per-symbol
/// sizes (Mach-O and COFF record none), so this measures generated-code growth
/// portably.
pub(super) fn compile_and_measure_text_bytes(source: &str, release: bool) -> u64 {
    compile_and_measure_text_bytes_with_overflow(source, release, None)
}

pub(super) fn compile_and_measure_text_bytes_with_overflow(
    source: &str,
    release: bool,
    overflow_checks: Option<bool>,
) -> u64 {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_text_test_{id}.wi"));
    let bin_path = temp_path(format!("willow_text_test_{id}"));
    let obj_path = object_path(&bin_path);
    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut command = Command::new(compiler);
    command
        .args(["build", &src_path, "-o", &bin_path])
        .env("WILLOW_KEEP_OBJECT", "1");
    if release {
        command.arg("--release");
    }
    if let Some(checks) = overflow_checks {
        command.arg(format!("--overflow-checks={checks}"));
    }
    let output = command.test_output().expect("failed to run compiler");
    assert!(
        output.status.success(),
        "compilation failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let total = measure_object_text_bytes(&obj_path);
    let _ = fs::remove_file(&src_path);
    let _ = fs::remove_file(&obj_path);
    remove_output_artifacts(&bin_path);
    total
}

fn measure_object_text_bytes(obj_path: &str) -> u64 {
    use object::read::{Object, ObjectSection};

    let bytes = fs::read(obj_path)
        .unwrap_or_else(|err| panic!("intermediate object {obj_path} unreadable: {err}"));
    let object = object::File::parse(&*bytes)
        .unwrap_or_else(|err| panic!("intermediate object {obj_path} unparseable: {err}"));
    let total = object
        .sections()
        .filter(|section| section.kind() == object::SectionKind::Text)
        .map(|section| section.size())
        .sum();
    assert!(total > 0, "no generated text in {obj_path}");
    total
}

/// Compile `source` while retaining its object and return all symbols that have
/// a definition in that object. Unlike relocation targets, this can prove a
/// private helper was emitted exactly once even when many call sites reach it.
pub(super) fn compile_and_collect_defined_symbols(
    source: &str,
    env: &[(&str, &str)],
) -> Vec<String> {
    use object::read::{Object, ObjectSymbol};

    let id = unique_test_id();
    let src_path = temp_path(format!("willow_symbol_test_{id}.wi"));
    let bin_path = temp_path(format!("willow_symbol_test_{id}"));
    let obj_path = if cfg!(all(target_os = "windows", target_env = "msvc")) {
        format!("{bin_path}.obj")
    } else {
        format!("{bin_path}.o")
    };
    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut command = Command::new(compiler);
    command
        .args(["build", &src_path, "-o", &bin_path])
        .env("WILLOW_KEEP_OBJECT", "1");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.test_output().expect("failed to run compiler");
    assert!(
        output.status.success(),
        "compilation failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let bytes = fs::read(&obj_path)
        .unwrap_or_else(|err| panic!("intermediate object {obj_path} unreadable: {err}"));
    let object = object::File::parse(&*bytes)
        .unwrap_or_else(|err| panic!("intermediate object {obj_path} unparseable: {err}"));
    let mut names: Vec<String> = object
        .symbols()
        .filter(|symbol| symbol.is_definition())
        .filter_map(|symbol| symbol.name().ok())
        .map(|name| name.trim_start_matches('_').to_string())
        .collect();
    names.sort();

    let _ = fs::remove_file(&src_path);
    let _ = fs::remove_file(&obj_path);
    remove_output_artifacts(&bin_path);
    names
}

pub(super) fn compile_and_run_with_program_args(
    source: &str,
    program_args: &[&str],
) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_args_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_args_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let status = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .stderr(Stdio::null())
        .test_status()
        .expect("failed to run compiler");

    if !status.success() {
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (String::new(), false);
    }

    let out = Command::new(&bin_path)
        .args(program_args)
        .test_output()
        .expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

pub(super) fn run_command_with_program_args(source: &str, program_args: &[&str]) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_run_args_test_{}.wi", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut command = Command::new(compiler);
    command.args(["run", &src_path, "--"]);
    command.args(program_args);
    let out = command.test_output().expect("failed to run compiler");

    let _ = fs::remove_file(&src_path);
    let bin_path = temp_path(format!("willow_run_{}", stem_for_test(&src_path)));
    remove_output_artifacts(&bin_path);

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

pub(super) fn stem_for_test(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("a")
        .to_string()
}

pub(super) fn compile_file_and_run(src_path: &str) -> (String, bool) {
    compile_file_and_run_with_args(src_path, &[])
}

pub(super) fn compile_file_error_stderr(src_path: &str) -> String {
    let id = unique_test_id();
    let bin_path = temp_path(format!("willow_example_error_test_{}", id));

    let compiler = env!("CARGO_BIN_EXE_willow");
    let out = Command::new(compiler)
        .args(["build", src_path, "-o", &bin_path])
        .test_output()
        .expect("failed to run compiler");

    remove_output_artifacts(&bin_path);

    assert!(
        !out.status.success(),
        "expected compile error for {src_path}, got success; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub(super) fn compile_file_and_run_with_args(
    src_path: &str,
    extra_args: &[&str],
) -> (String, bool) {
    let id = unique_test_id();
    let bin_path = temp_path(format!("willow_example_test_{}", id));

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut command = Command::new(compiler);
    command.args(["build", src_path, "-o", &bin_path]);
    command.args(extra_args);
    command.stderr(Stdio::null());
    let status = command.test_status().expect("failed to run compiler");

    if !status.success() {
        remove_output_artifacts(&bin_path);
        return (String::new(), false);
    }

    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");

    remove_output_artifacts(&bin_path);

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        return (stdout, true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    (format!("{stdout}{stderr}"), false)
}

/// Isolated multi-file Willow project used by module-resolution tests.
///
/// The fixture owns both its source tree and output binary, so all artifacts
/// are removed on every exit path, including assertion panics.
pub(super) struct TestProject {
    root: PathBuf,
    bin_path: PathBuf,
}

impl TestProject {
    pub(super) fn write_file(&self, path: &str, source: &str) {
        fs::write(self.root.join(path), source).unwrap();
    }

    pub(super) fn defined_object_symbols(&self) -> Vec<String> {
        use object::read::{Object, ObjectSymbol};
        let path = object_path(path_str(&self.bin_path));
        let bytes = fs::read(&path).unwrap();
        let object = object::File::parse(&*bytes).unwrap();
        let mut names: Vec<_> = object
            .symbols()
            .filter(|symbol| symbol.is_definition())
            .filter_map(|symbol| symbol.name().ok())
            .map(|name| name.trim_start_matches('_').to_string())
            .collect();
        names.sort();
        fs::remove_file(path).unwrap();
        names
    }

    pub(super) fn new(prefix: &str, files: &[(&str, &str)]) -> Self {
        let id = unique_test_id();
        let root = std::env::temp_dir().join(format!("willow_{prefix}_{id}"));
        let bin_path = std::env::temp_dir().join(format!("willow_{prefix}_{id}_bin"));

        fs::create_dir_all(&root).expect("failed to create temporary Willow project");
        for (relative_path, source) in files {
            let path = root.join(relative_path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .expect("failed to create temporary Willow project directory");
            }
            fs::write(path, source).expect("failed to write temporary Willow source");
        }

        Self { root, bin_path }
    }

    pub(super) fn package_command(&self, command: &str) -> std::process::Output {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_willow"));
        cli.current_dir(&self.root)
            .arg(command)
            .env("WILLOW_LIR_LOG", "1");
        if command == "build" {
            cli.args(["-o", path_str(&self.bin_path)]);
        }
        cli.test_output().expect("failed to run package compiler")
    }

    pub(super) fn check(&self, entry: &str) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .arg("check")
            .arg(self.root.join(entry))
            .test_output()
            .expect("failed to run compiler check")
    }

    pub(super) fn emit_lir(&self, entry: &str) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["build", path_str(&self.root.join(entry)), "--emit-lir"])
            .test_output()
            .unwrap()
    }

    pub(super) fn emit_hir(&self, entry: &str) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["build", path_str(&self.root.join(entry)), "--emit-hir"])
            .test_output()
            .unwrap()
    }

    pub(super) fn compile(&self, entry: &str) -> std::process::Output {
        let src_path = self.root.join(entry);
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["build", path_str(&src_path), "-o", path_str(&self.bin_path)])
            .test_output()
            .expect("failed to run compiler")
    }

    pub(super) fn compile_with_args(&self, entry: &str, args: &[&str]) -> std::process::Output {
        self.compile_with_args_and_env(entry, args, &[])
    }

    pub(super) fn compile_with_args_and_env(
        &self,
        entry: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .args([
                "build",
                path_str(&self.root.join(entry)),
                "-o",
                path_str(&self.bin_path),
            ])
            .args(args)
            .envs(env.iter().copied())
            .test_output()
            .expect("failed to run compiler")
    }

    pub(super) fn run_with_env_timeout(
        &self,
        env: &[(&str, &str)],
        timeout: Duration,
    ) -> std::process::Output {
        let child = Command::new(&self.bin_path)
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .test_spawn()
            .expect("failed to run binary");
        let (output, timed_out) = wait_with_timeout(child, timeout);
        assert!(
            !timed_out,
            "timed out after {timeout:?} with {env:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// Run the compiled binary `runs` times with `env`, `lanes` processes at a
    /// time, and require every run to exit within `timeout` printing exactly
    /// `expected`.
    ///
    /// The concurrency is part of the perspective rather than a speed-up: a
    /// process-exit stall needs the machine contended before it shows up at
    /// all, which is why it reached CI and not a developer's single run. Reports the failing
    /// run's index and output.
    ///
    /// Windows-only, like its only caller: the stall it guards against is
    /// specific to a platform that terminates threads before running
    /// user-mode process teardown.
    #[cfg(windows)]
    pub(super) fn run_repeatedly_with_env_timeout(
        &self,
        env: &[(&str, &str)],
        expected: &str,
        runs: usize,
        lanes: usize,
        timeout: Duration,
    ) -> Result<(), String> {
        let binary = self.bin_path.clone();
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let lanes: Vec<_> = (0..lanes.max(1))
                .map(|_| {
                    let (binary, env, next) = (&binary, &env, &next);
                    scope.spawn(move || {
                        loop {
                            let run = next.fetch_add(1, Ordering::Relaxed);
                            if run >= runs {
                                return Ok(());
                            }
                            let child = Command::new(binary)
                                .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
                                .stdout(Stdio::piped())
                                .stderr(Stdio::piped())
                                .test_spawn()
                                .expect("failed to run binary");
                            let (output, timed_out) = wait_with_timeout(child, timeout);
                            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                            if timed_out {
                                return Err(format!(
                                    "run {run} of {runs} did not exit within {timeout:?} \
                                     with {env:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
                                ));
                            }
                            if !output.status.success() || stdout != expected {
                                return Err(format!(
                                    "run {run} of {runs} exited {:?} with {env:?}\n\
                                     stdout:\n{stdout}\nstderr:\n{stderr}",
                                    output.status.code()
                                ));
                            }
                        }
                    })
                })
                .collect();
            for lane in lanes {
                lane.join().expect("run lane panicked")?;
            }
            Ok(())
        })
    }

    /// [`Self::compile`] with extra COMPILER environment variables, so a
    /// multi-file project can be built twice under different backend settings.
    pub(super) fn compile_with_env(
        &self,
        entry: &str,
        env: &[(&str, &str)],
    ) -> std::process::Output {
        self.compile_with_build_args_env(entry, &[], env)
    }

    /// [`Self::compile_with_env`] with `--release --overflow-checks=false`,
    /// for a perspective that needs arithmetic which cannot panic.
    pub(super) fn compile_release_unchecked_with_env(
        &self,
        entry: &str,
        env: &[(&str, &str)],
    ) -> std::process::Output {
        self.compile_with_build_args_env(entry, &["--release", "--overflow-checks=false"], env)
    }

    fn compile_with_build_args_env(
        &self,
        entry: &str,
        build_args: &[&str],
        env: &[(&str, &str)],
    ) -> std::process::Output {
        let src_path = self.root.join(entry);
        let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
        command
            .args(["build", path_str(&src_path), "-o", path_str(&self.bin_path)])
            .args(build_args);
        for (key, value) in env {
            command.env(key, value);
        }
        command.test_output().expect("failed to run compiler")
    }

    /// [`Self::compile`] with `--release`, for a perspective that must hold in
    /// the build mode carrying none of the debug instrumentation.
    pub(super) fn compile_release(&self, entry: &str) -> std::process::Output {
        let src_path = self.root.join(entry);
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .args([
                "build",
                path_str(&src_path),
                "-o",
                path_str(&self.bin_path),
                "--release",
            ])
            .test_output()
            .expect("failed to run compiler")
    }

    pub(super) fn run(&self) -> std::process::Output {
        Command::new(&self.bin_path)
            .test_output()
            .expect("failed to run binary")
    }

    /// [`TestProject::run`] with extra environment variables on the child, for
    /// a runtime-only setting such as `WILLOW_GC_STRESS`.
    pub(super) fn run_with_env(&self, env: &[(&str, &str)]) -> std::process::Output {
        let mut command = Command::new(&self.bin_path);
        for (key, value) in env {
            command.env(key, value);
        }
        command.test_output().expect("failed to run binary")
    }

    /// Size of the linked executable, for diagnostics only. Linker segment
    /// padding and signatures do not cancel when comparing code-size growth.
    /// Windows names the output with an `.exe` suffix, so both spellings are
    /// tried before giving up.
    pub(super) fn binary_size(&self) -> u64 {
        let with_exe = self.bin_path.with_extension("exe");
        fs::metadata(&self.bin_path)
            .or_else(|_| fs::metadata(&with_exe))
            .unwrap_or_else(|e| panic!("no compiled binary at {:?}: {e}", self.bin_path))
            .len()
    }

    /// Generated executable-section bytes from the last compile, which must
    /// retain its intermediate object with `WILLOW_KEEP_OBJECT=1`.
    pub(super) fn object_text_bytes(&self) -> u64 {
        measure_object_text_bytes(&object_path(path_str(&self.bin_path)))
    }
}

impl Drop for TestProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
        let _ = fs::remove_file(object_path(path_str(&self.bin_path)));
        remove_output_artifacts(path_str(&self.bin_path));
    }
}

fn path_str(path: &Path) -> &str {
    path.to_str()
        .expect("temporary test path must contain valid UTF-8")
}

pub(super) fn compile_temp_project_and_run(files: &[(&str, &str)], entry: &str) -> (String, bool) {
    let project = TestProject::new("project_test", files);
    let output = project.compile(entry);

    if !output.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&output.stderr));
        return (String::new(), false);
    }

    let out = project.run();

    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        text.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    (text, out.status.success())
}

/// [`compile_temp_project_and_run`] with compiler environment variables. On a
/// failed build the compiler's stderr comes back as the output string, so an
/// assertion can report why.
pub(super) fn compile_temp_project_with_env_and_run(
    files: &[(&str, &str)],
    entry: &str,
    env: &[(&str, &str)],
) -> (String, bool) {
    let project = TestProject::new("project_env_test", files);
    let output = project.compile_with_env(entry, env);

    if !output.status.success() {
        return (String::from_utf8_lossy(&output.stderr).into_owned(), false);
    }

    let out = project.run();

    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        text.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    (text, out.status.success())
}

/// [`compile_temp_project_with_env_and_run`] that also passes environment
/// variables to the RUN. A project's binary inherits the test process's
/// environment, so a runtime-only variable (`WILLOW_GC_STRESS`) has to be set
/// on the child itself; passing it to the compiler alone stresses nothing.
pub(super) fn compile_temp_project_with_env_and_run_under(
    files: &[(&str, &str)],
    entry: &str,
    compile_env: &[(&str, &str)],
    run_env: &[(&str, &str)],
) -> (String, bool) {
    let project = TestProject::new("project_under_test", files);
    let output = project.compile_with_env(entry, compile_env);

    if !output.status.success() {
        return (String::from_utf8_lossy(&output.stderr).into_owned(), false);
    }

    let out = project.run_with_env(run_env);

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

/// [`compile_temp_project_with_env_and_run`] for tests that read the COMPILER's
/// stderr on a SUCCESSFUL build — a `WILLOW_LIR_LOG=1` coverage assertion, where
/// the interesting output is the backend's selection log rather than the
/// program's. Returns `(compiled_ok, stderr)`.
pub(super) fn compile_temp_project_with_env_stderr(
    files: &[(&str, &str)],
    entry: &str,
    env: &[(&str, &str)],
) -> (bool, String) {
    let project = TestProject::new("project_log_test", files);
    let output = project.compile_with_env(entry, env);

    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Build a project and run it, returning `(ran_ok, the program's STDERR)`.
/// A panic report is written to stderr, so this is what a test asserting on a
/// program's diagnostics reads.
pub(super) fn compile_temp_project_with_env_run_stderr(
    files: &[(&str, &str)],
    entry: &str,
    env: &[(&str, &str)],
) -> (bool, String) {
    let project = TestProject::new("project_run_err_test", files);
    let output = project.compile_with_env(entry, env);
    if !output.status.success() {
        return (false, String::from_utf8_lossy(&output.stderr).into_owned());
    }

    let out = project.run();

    (true, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// [`compile_temp_project_with_env_run_stderr`] for a `--release` build.
/// Returns `(ran_ok, the program's STDERR)`, which is where a panic report is
/// written — with none of the instrumentation a debug build adds to it.
pub(super) fn compile_temp_project_release_run_stderr(
    files: &[(&str, &str)],
    entry: &str,
) -> (bool, String) {
    let project = TestProject::new("project_release_err_test", files);
    let output = project.compile_release(entry);
    if !output.status.success() {
        return (false, String::from_utf8_lossy(&output.stderr).into_owned());
    }

    let out = project.run();

    (true, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Build a project (debug or `--release`) and run it with `run_env` on the
/// child, returning `(ran_ok, the program's STDERR)`. For diagnostics whose
/// content depends on scheduling, such as an async chain that pins
/// `WILLOW_WORKERS=1` so the awaiter registers before the awaitee resumes.
pub(super) fn compile_temp_project_run_stderr_under(
    files: &[(&str, &str)],
    entry: &str,
    release: bool,
    run_env: &[(&str, &str)],
) -> (bool, String) {
    let project = TestProject::new("project_run_err_env_test", files);
    let output = if release {
        project.compile_release(entry)
    } else {
        project.compile(entry)
    };
    if !output.status.success() {
        return (false, String::from_utf8_lossy(&output.stderr).into_owned());
    }

    let out = project.run_with_env(run_env);

    (true, String::from_utf8_lossy(&out.stderr).into_owned())
}

pub(super) fn compile_temp_project_error_stderr(files: &[(&str, &str)], entry: &str) -> String {
    let project = TestProject::new("project_error_test", files);
    let output = project.compile(entry);

    assert!(
        !output.status.success(),
        "expected compile error, got success; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Compile source that is expected to fail; returns true if compiler rejected it.
pub(super) fn expect_compile_error(source: &str) -> bool {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_err_{}.wi", id));
    let bin_path = temp_path(format!("willow_err_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let status = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .stderr(Stdio::null())
        .test_status()
        .expect("failed to run compiler");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    !status.success()
}

pub(super) fn compile_error_stderr(source: &str) -> String {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_diag_{}.wi", id));
    let bin_path = temp_path(format!("willow_diag_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let out = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .test_output()
        .expect("failed to run compiler");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    assert!(
        !out.status.success(),
        "expected compile error, got success; stdout: {}; stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub(super) fn assert_compile_error_contains(source: &str, expected_parts: &[&str]) {
    let stderr = compile_error_stderr(source);
    for part in expected_parts {
        assert!(
            stderr.contains(part),
            "stderr did not contain `{part}`:\n{stderr}"
        );
    }
}

/// A compile helper taking compiler environment: `(succeeded, stderr)`.
pub(super) type CompileWithEnv = fn(&str, &[(&str, &str)]) -> (bool, String);

pub(super) fn compile_with_compiler_env(source: &str, env: &[(&str, &str)]) -> (bool, String) {
    compile_with_compiler_env_mode(source, env, &[])
}

/// [`compile_with_compiler_env`] for a `--release` build. Overflow checks stay
/// on, as in every build mode by default.
pub(super) fn compile_release_with_compiler_env(
    source: &str,
    env: &[(&str, &str)],
) -> (bool, String) {
    compile_with_compiler_env_mode(source, env, &["--release"])
}

/// [`compile_release_with_compiler_env`] with `--overflow-checks=false`, where
/// `i64` arithmetic cannot panic.
pub(super) fn compile_release_unchecked_with_compiler_env(
    source: &str,
    env: &[(&str, &str)],
) -> (bool, String) {
    compile_with_compiler_env_mode(source, env, &["--release", "--overflow-checks=false"])
}

fn compile_with_compiler_env_mode(
    source: &str,
    env: &[(&str, &str)],
    build_args: &[&str],
) -> (bool, String) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_drc_{}.wi", id));
    let bin_path = temp_path(format!("willow_drc_{}", id));
    fs::write(&src_path, source).unwrap();
    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut cmd = Command::new(compiler);
    cmd.args(["build", &src_path, "-o", &bin_path])
        .args(build_args);
    cmd.env_remove("WILLOW_WORKERS");
    // The only backend switch left is the log (the lowered-IR cutover retired the
    // kill-switch and the require mode along with the AST fallback), and a test
    // that asserts on its absence must not inherit it from the environment.
    cmd.env_remove("WILLOW_LIR_LOG");
    // CI sets `RUST_BACKTRACE=1`; the anyhow report would then append frame
    // names (`{{closure}}`, ...) to stderr, which is not diagnostic text.
    cmd.env("RUST_LIB_BACKTRACE", "0");
    for (key, value) in env {
        cmd.env(key, value);
    }
    let out = cmd.test_output().expect("failed to run compiler");
    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Check the mandatory Send/Sync rules without generating or linking a binary.
/// Callers of this helper assert semantic acceptance/diagnostics; their runtime
/// controls use the compile-and-run helpers separately.
pub(super) fn compile_with_data_race_check(source: &str) -> (bool, String) {
    let project = TestProject::new("concurrency_check", &[("main.wi", source)]);
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("check")
        .arg(project.root.join("main.wi"))
        .env_remove("WILLOW_WORKERS")
        .env_remove("WILLOW_LIR_LOG")
        .env("RUST_LIB_BACKTRACE", "0")
        .test_output()
        .expect("failed to run compiler check");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

// ── Basic output ─────────────────────────────────────────────────────────────

/// Compile normally, then run the binary with extra RUNTIME environment
/// variables and a hard timeout: a preemption/scheduler regression must fail
/// the test, not hang CI.
pub(super) fn compile_and_run_with_runtime_env(
    source: &str,
    env: &[(&str, &str)],
    timeout: std::time::Duration,
) -> (String, bool) {
    let run = compile_and_run_with_runtime_env_split(source, env, timeout);
    if run.ok {
        (run.stdout, true)
    } else if run.timed_out {
        (
            format!(
                "TIMEOUT after {timeout:?}; stdout so far: {}; stderr: {}",
                run.stdout, run.stderr
            ),
            false,
        )
    } else {
        (format!("{}{}", run.stdout, run.stderr), false)
    }
}

/// Output of [`compile_and_run_with_runtime_env_split`].
pub(super) struct RuntimeEnvRun {
    pub(super) stdout: String,
    pub(super) stderr: String,
    /// Compiled, finished in time and exited successfully.
    pub(super) ok: bool,
    pub(super) timed_out: bool,
}

/// Like [`compile_and_run_with_runtime_env`], but returns stdout and stderr
/// separately, so a test can read runtime diagnostics of a passing run. A
/// compile failure returns empty output.
pub(super) fn compile_and_run_with_runtime_env_split(
    source: &str,
    env: &[(&str, &str)],
    timeout: std::time::Duration,
) -> RuntimeEnvRun {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_rtenv_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_rtenv_test_{}", id));

    fs::write(&src_path, source).unwrap();
    let compiler = env!("CARGO_BIN_EXE_willow");
    let output = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .test_output()
        .expect("failed to run compiler");
    if !output.status.success() {
        eprintln!(
            "compiler stderr:
{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return RuntimeEnvRun {
            stdout: String::new(),
            stderr: String::new(),
            ok: false,
            timed_out: false,
        };
    }

    let mut cmd = Command::new(&bin_path);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let child = cmd.test_spawn().expect("failed to run binary");
    let (output, timed_out) = wait_with_timeout(child, timeout);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
    RuntimeEnvRun {
        stdout,
        stderr,
        ok: !timed_out && output.status.success(),
        timed_out,
    }
}

/// Like [`compile_with_env_and_run`], but returns the binary's stdout AND
/// stderr, so a test can assert on a runtime panic message.
pub(super) fn compile_with_env_and_run_combined(
    source: &str,
    compile_env: &[(&str, &str)],
) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_lircomb_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_lircomb_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut cmd = Command::new(compiler);
    cmd.args(["build", &src_path, "-o", &bin_path]);
    for (k, v) in compile_env {
        cmd.env(k, v);
    }
    let output = cmd.test_output().expect("failed to run compiler");
    if !output.status.success() {
        eprintln!(
            "compiler stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (String::new(), false);
    }

    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    (
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        out.status.success(),
    )
}

/// Compile with extra COMPILER environment variables, then run the binary with
/// extra RUNTIME ones, reporting the binary's real exit status. Used by the
/// GC-stress tests, which need `WILLOW_GC_STRESS` set for the RUN and not for
/// the compile.
pub(super) fn compile_with_env_and_run_under(
    source: &str,
    compile_env: &[(&str, &str)],
    run_env: &[(&str, &str)],
) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_lirgc_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_lirgc_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut cmd = Command::new(compiler);
    cmd.args(["build", &src_path, "-o", &bin_path]);
    for (k, v) in compile_env {
        cmd.env(k, v);
    }
    let output = cmd.test_output().expect("failed to run compiler");
    if !output.status.success() {
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
            false,
        );
    }

    let mut run = Command::new(&bin_path);
    for (k, v) in run_env {
        run.env(k, v);
    }
    let out = run.test_output().expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

/// Compile with extra COMPILER environment variables, then run the binary.
/// Used by tests that vary compiler settings.
pub(super) fn compile_with_env_and_run(source: &str, env: &[(&str, &str)]) -> (String, bool) {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_lirdiff_test_{}.wi", id));
    let bin_path = temp_path(format!("willow_lirdiff_test_{}", id));

    fs::write(&src_path, source).unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let mut cmd = Command::new(compiler);
    cmd.args(["build", &src_path, "-o", &bin_path]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let output = cmd.test_output().expect("failed to run compiler");

    if !output.status.success() {
        eprintln!(
            "compiler stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_file(&src_path);
        remove_output_artifacts(&bin_path);
        return (String::new(), false);
    }

    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);

    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.success(),
    )
}

/// Contract tests for the environment-based runner itself.
///
/// `compile_and_run_with_env` used to return `true` unconditionally once
/// compilation succeeded, so a program that printed the expected stdout and
/// then aborted was reported as a passing test. These tests pin the runner's
/// own behavior rather than a language feature; each one compiles a real
/// binary, so related perspectives are grouped instead of split one per test.
///
/// Perspectives covered here:
///   1. a normally exiting binary reports ok
///   2. a successful run returns stdout only
///   3. runtime environment variables really reach the compiled binary
///   4. runtime stderr chatter from a successful run is not mixed into stdout
///   5. multi-line stdout keeps its order and trailing newline
///   6. an aborting binary reports NOT ok
///   7. an aborting binary still returns the stdout printed before the abort
///   8. an aborting binary appends the runtime stderr diagnostic
///   9. the panic message text itself survives into the returned output
///  10. an abort inside an async task is reported the same way
///  11. a failing compile reports NOT ok
///  12. a failing compile returns empty output (unchanged legacy contract)
///  13. compile failure and binary failure stay distinguishable to callers
///  14. the empty environment slice is accepted
///  15. repeated invocations are independent (no leaked state between runs)
mod env_runner_contract {
    use super::*;

    /// Perspectives 1, 2, 3, 4, 5.
    #[test]
    fn env_runner_reports_binary_success_with_stdout_only() {
        let source = r#"
fn main() {
    println("first");
    println("second");
}
"#;
        // WILLOW_GC_LOG makes the runtime write `[gc]` lines to stderr, so a
        // successful run proves both that the environment reached the binary
        // and that stderr is kept out of the returned stdout.
        let (out, ok) = compile_and_run_with_env(
            source,
            &[("WILLOW_GC_LOG", "1"), ("WILLOW_GC_STRESS", "alloc")],
        );
        assert!(ok, "a normally exiting binary must report success: {out}");
        assert_eq!(out, "first\nsecond\n", "successful runs stay stdout-only");
    }

    /// Perspectives 6, 7, 8, 9.
    #[test]
    fn env_runner_reports_binary_failure() {
        let source = r#"
fn main() {
    println("before");
    panic("boom");
}
"#;
        let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_WORKERS", "2")]);
        assert!(
            !ok,
            "a binary that aborts must not be reported as success: {out}"
        );
        assert!(
            out.starts_with("before\n"),
            "stdout printed before the abort must survive: {out:?}"
        );
        assert!(
            out.contains("boom"),
            "the runtime diagnostic must reach the caller: {out:?}"
        );
    }

    /// Perspective 10.
    #[test]
    fn env_runner_reports_async_binary_failure() {
        let source = r#"
fn work(ready: Channel<i64>) -> i64 {
    ready.recv();
    panic("async boom");
    return 1;
}

fn main() {
    println("started");
    let ready = Channel<i64>::new();
    let value = spawn work(ready);
    ready.send(1);
    println(value.join());
}
"#;
        let (out, ok) = compile_and_run_with_env(source, &[("WILLOW_WORKERS", "2")]);
        assert!(!ok, "an abort inside a task must fail the run too: {out}");
        assert!(
            out.contains("async boom"),
            "the task panic message must reach the caller: {out:?}"
        );
    }

    /// Perspectives 11, 12, 13, 14, 15.
    #[test]
    fn env_runner_reports_compile_failure_distinctly() {
        let source = r#"
fn main() {
    let x: i64 = true;
}
"#;
        let (out, ok) = compile_and_run_with_env(source, &[]);
        assert!(!ok, "a program that does not compile must report failure");
        assert_eq!(
            out, "",
            "compile failure keeps its empty-output contract, so a caller can \
             tell it apart from a binary that failed after printing"
        );

        let (second_out, second_ok) = compile_and_run_with_env(
            r#"
fn main() {
    println("ok");
}
"#,
            &[],
        );
        assert!(
            second_ok,
            "a later run must not inherit the earlier failure"
        );
        assert_eq!(second_out, "ok\n");
    }
}

/// Codegen events, including inline panic-state reads (not runtime calls).
/// Used by effect-analysis tests that formerly counted depth relocations.
pub(super) fn compile_and_collect_panic_events_mode(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
) -> Vec<String> {
    compile_and_collect_panic_events_with_overflow(source, env, release, None)
}

pub(super) fn compile_and_collect_panic_events_with_overflow(
    source: &str,
    env: &[(&str, &str)],
    release: bool,
    overflow_checks: Option<bool>,
) -> Vec<String> {
    let mut events: Vec<_> =
        collect_codegen_events_with_overflow(source, env, release, true, overflow_checks)
            .into_iter()
            .map(|(_, event)| event)
            .collect();
    events.sort();
    events
}
pub(super) fn compile_and_collect_panic_events_all(
    source: &str,
    env: &[(&str, &str)],
) -> Vec<String> {
    compile_and_collect_panic_events_mode(source, env, false)
}
pub(super) fn compile_and_collect_panic_events(source: &str, env: &[(&str, &str)]) -> Vec<String> {
    let mut events = compile_and_collect_panic_events_all(source, env);
    events.dedup();
    events
}

/// Runtime protocol fixtures use existing ABI state through a test-only bridge.
/// No scheduling delay is used to infer that another task has parked.
pub(super) fn compile_and_run_with_test_sync(
    source: &str,
    environment: &[(&str, &str)],
) -> (String, bool) {
    protocol_output(compile_and_run_protocol_fixture(
        source,
        environment,
        false,
        false,
    ))
}

/// [`compile_and_run_with_test_sync`] with extra `src/` modules the main
/// file imports. The test hooks are imported into `main.wi` only.
pub(super) fn compile_and_run_with_test_sync_modules(
    source: &str,
    modules: &[(&str, &str)],
) -> (String, bool) {
    protocol_output(compile_and_run_protocol_fixture_with_modules(
        source,
        modules,
        &[],
        false,
        false,
    ))
}

pub(super) fn compile_and_run_with_virtual_time(
    source: &str,
    environment: &[(&str, &str)],
) -> (String, bool) {
    protocol_output(compile_and_run_protocol_fixture(
        source,
        environment,
        true,
        false,
    ))
}

pub(super) fn compile_and_run_with_virtual_time_output(
    source: &str,
    environment: &[(&str, &str)],
) -> (String, String, bool) {
    compile_and_run_protocol_fixture(source, environment, true, false)
}

pub(super) fn compile_and_run_with_test_sync_release(
    source: &str,
    environment: &[(&str, &str)],
) -> (String, bool) {
    protocol_output(compile_and_run_protocol_fixture(
        source,
        environment,
        false,
        true,
    ))
}

pub(super) fn compile_and_run_with_test_sync_output(
    source: &str,
    environment: &[(&str, &str)],
) -> (String, String, bool) {
    compile_and_run_protocol_fixture(source, environment, false, false)
}

fn protocol_output((stdout, stderr, ok): (String, String, bool)) -> (String, bool) {
    (
        if ok {
            stdout
        } else {
            format!("{stdout}{stderr}")
        },
        ok,
    )
}

const RUNTIME_PROTOCOL_BRIDGE: &str = r#"
unsafe extern "C" {
    fn willow_sched_current_task() -> u64;
    fn willow_sched_task_state(id: u64) -> i32;
    fn willow_sched_wake(id: u64);
    fn willow_runtime_set_event_hook_v1(hook: Option<unsafe extern "C" fn(*const Event, *mut std::ffi::c_void)>, context: *mut std::ffi::c_void);
}
#[repr(C)]
struct Event {
    version: u32, struct_size: u32, kind: u32, worker: u32,
    task_id: u64, value: i64, timestamp_ns: u64,
}
static PARKS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<u64, i64>>> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static CHANNEL_WAITS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
pub fn test_task_parks(id: i64) -> i64 { PARKS.lock().unwrap().get(&(id as u64)).copied().unwrap_or(0) }
pub fn test_channel_waits() -> i64 { CHANNEL_WAITS.load(std::sync::atomic::Ordering::SeqCst) }
pub fn test_wake_task(id: i64) {
    // SAFETY: wake accepts any numeric task identifier.
    unsafe { willow_sched_wake(id as u64) };
}
static OBSERVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
unsafe extern "C" fn spawned(event: *const Event, _: *mut std::ffi::c_void) {
    // SAFETY: the runtime supplies its live versioned record for this call.
    let event = unsafe { &*event };
    if event.version == 1 && event.kind == 4 {
        *PARKS.lock().unwrap().entry(event.task_id).or_default() += 1;
    }
    if event.version == 1 && event.kind == 14 {
        CHANNEL_WAITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    if event.version == 1 && event.kind == 1 {
        let _ = OBSERVED.compare_exchange(0, event.task_id, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst);
    }
}
pub fn test_observe_next_task() {
    OBSERVED.store(0, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: callback/context have static lifetime. The callback updates
    // atomic observations and the briefly locked per-task park counter map.
    unsafe { willow_runtime_set_event_hook_v1(Some(spawned), std::ptr::null_mut()) };
}
pub fn test_observed_task() -> i64 { OBSERVED.load(std::sync::atomic::Ordering::SeqCst) as i64 }
pub fn test_task_finished(id: i64) -> bool {
    // SAFETY: task-state lookup accepts any numeric task identifier.
    unsafe { willow_sched_task_state(id as u64) == -1 }
}
pub fn test_current_task() -> i64 {
    // SAFETY: querying the current task requires no borrowed storage.
    unsafe { willow_sched_current_task() as i64 }
}
pub fn test_task_parked(id: i64) -> bool {
    // SAFETY: task-state lookup accepts any numeric task identifier.
    unsafe { willow_sched_task_state(id as u64) == 2 }
}
pub fn test_task_blocked_syscall(id: i64) -> bool {
    // SAFETY: task-state lookup accepts any numeric task identifier; the ABI
    // maps the scheduler's BlockedSyscall lifecycle to 7.
    unsafe { willow_sched_task_state(id as u64) == 7 }
}
"#;

fn compile_and_run_protocol_fixture(
    source: &str,
    environment: &[(&str, &str)],
    virtual_time: bool,
    release: bool,
) -> (String, String, bool) {
    compile_and_run_protocol_fixture_with_modules(source, &[], environment, virtual_time, release)
}

/// [`compile_and_run_protocol_fixture`] with extra `src/` module files.
fn compile_and_run_protocol_fixture_with_modules(
    source: &str,
    modules: &[(&str, &str)],
    environment: &[(&str, &str)],
    virtual_time: bool,
    release: bool,
) -> (String, String, bool) {
    let root = std::path::PathBuf::from(temp_path(format!(
        "willow_protocol_test_{}",
        unique_test_id()
    )));
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("project.toml"),
        r#"
[project]
name = "runtime_protocol_fixture"
version = "0.1.0"
[rust-dependencies]
willow_bridge_native = { path = "native", default-features = false, features = ["answer"] }
"#,
    )
    .unwrap();
    let bridge_fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_bridge/path");
    for file in ["native/Cargo.toml", "native/src/lib.rs"] {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::copy(bridge_fixture.join(file), root.join(file)).unwrap();
    }
    fs::write(root.join("src/native.rs"), RUNTIME_PROTOCOL_BRIDGE).unwrap();
    if virtual_time {
        use std::io::Write;
        let mut bridge = fs::OpenOptions::new()
            .append(true)
            .open(root.join("src/native.rs"))
            .unwrap();
        bridge
            .write_all(
                br#"
unsafe extern "C" {
    fn willow_test_clock_set_millis(millis: i64);
    fn willow_test_sync_send_waits() -> i64;
    fn willow_test_sync_recv_waits() -> i64;
    fn willow_test_frames_reclaimed() -> i64;
    fn willow_test_frames_created() -> i64;
}
pub fn test_frames_reclaimed() -> i64 { unsafe { willow_test_frames_reclaimed() } }
pub fn test_frames_created() -> i64 { unsafe { willow_test_frames_created() } }
pub fn test_sync_send_waits() -> i64 { unsafe { willow_test_sync_send_waits() } }
pub fn test_sync_recv_waits() -> i64 { unsafe { willow_test_sync_recv_waits() } }
pub fn test_set_time(millis: i64) {
    // SAFETY: fixture advances monotonically after observing protocol states.
    unsafe { willow_test_clock_set_millis(millis) };
}
"#,
            )
            .unwrap();
    }
    let mut names = vec![
        "test_current_task",
        "test_task_parked",
        "test_task_blocked_syscall",
        "test_task_finished",
        "test_observe_next_task",
        "test_observed_task",
        "test_task_parks",
        "test_channel_waits",
        "test_wake_task",
    ];
    if virtual_time {
        names.extend([
            "test_set_time",
            "test_sync_send_waits",
            "test_sync_recv_waits",
            "test_frames_reclaimed",
            "test_frames_created",
        ]);
    }
    let imports = names
        .iter()
        .map(|name| format!("import native::{name};\n"))
        .collect::<String>();
    let native = fs::read_to_string(root.join("src/native.rs")).unwrap();
    fs::write(
        root.join("src/native.rs"),
        native.replace("pub fn ", "#[willow::assume(no_block)]\npub fn "),
    )
    .unwrap();
    fs::write(root.join("src/main.wi"), format!("{imports}{source}")).unwrap();
    for (name, module) in modules {
        fs::write(root.join("src").join(name), module).unwrap();
    }
    // This fixture links an explicit runtime built in the compiler workspace.
    // Keep its Rust bridge on that exact toolchain even when the user's rustup
    // default differs from the workspace override.
    let toolchain = Command::new("rustc")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["--print", "sysroot"])
        .test_output()
        .unwrap();
    assert!(
        toolchain.status.success(),
        "{}",
        String::from_utf8_lossy(&toolchain.stderr)
    );
    let toolchain = String::from_utf8(toolchain.stdout).unwrap();
    let toolchain = toolchain.trim();
    let review = Command::new(env!("CARGO_BIN_EXE_willow"))
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .current_dir(&root)
        .args(["query", "rust-bridge", "--offline", "--format", "json"])
        .test_output()
        .unwrap();
    assert!(
        review.status.success(),
        "rust-bridge review failed ({}):\nstdout: {}\nstderr: {}",
        review.status,
        String::from_utf8_lossy(&review.stdout),
        String::from_utf8_lossy(&review.stderr)
    );
    let review: serde_json::Value = serde_json::from_slice(&review.stdout).unwrap();
    fs::write(
        root.join("rust-review.toml"),
        format!(
            "fingerprint = \"{}\"\n",
            review["review_fingerprint"].as_str().unwrap()
        ),
    )
    .unwrap();
    let binary = root.join(if cfg!(windows) {
        "program.exe"
    } else {
        "program"
    });
    let mut compiler = Command::new(env!("CARGO_BIN_EXE_willow"));
    compiler
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .arg("build")
        .arg(&root)
        .arg("-o")
        .arg(&binary);
    if release {
        compiler.arg("--release");
    }
    if virtual_time {
        static RUNTIME: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let library = RUNTIME.get_or_init(|| {
            let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target/deterministic-test-clock");
            let output = Command::new("cargo")
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args([
                    "build",
                    "-p",
                    "willow_runtime",
                    "--features",
                    "deterministic-test-clock",
                    "--target-dir",
                ])
                .arg(&target)
                .test_output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            target.join("debug").join(if cfg!(windows) {
                "willow_runtime.lib"
            } else {
                "libwillow_runtime.a"
            })
        });
        compiler.arg("--runtime-lib").arg(library);
    }
    let compiled = compiler
        .envs(environment.iter().copied())
        .test_output()
        .unwrap();
    if !compiled.status.success() {
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&compiled.stdout),
            String::from_utf8_lossy(&compiled.stderr)
        );
        let _ = fs::remove_dir_all(&root);
        return (String::new(), diagnostic, false);
    }
    let child = Command::new(binary)
        .envs(environment.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .test_spawn()
        .unwrap();
    let (output, timed_out) = wait_with_timeout(child, Duration::from_secs(60));
    let _ = fs::remove_dir_all(&root);
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success() && !timed_out,
    )
}

#[test]
fn project_execution_helpers_preserve_runtime_failure() {
    let files = [("main.wi", "fn main() { panic(\"project exit\"); }")];
    for (out, ok) in [
        compile_temp_project_and_run(&files, "main.wi"),
        compile_temp_project_with_env_and_run(&files, "main.wi", &[]),
    ] {
        assert!(
            !ok,
            "a successful build must not hide the program's failure"
        );
        assert!(out.contains("project exit"), "{out}");
    }
}
