#![allow(clippy::unwrap_used, reason = "Integration fixtures fail directly")]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture {
    temp: PathBuf,
    root: PathBuf,
    home_secret: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temp = std::env::temp_dir().join(format!(
            "willow-sandbox-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = temp.join("project");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rust_bridge/path");
        for path in [
            "project.toml",
            "src/main.wi",
            "src/native.rs",
            "native/Cargo.toml",
            "native/src/lib.rs",
        ] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::copy(source.join(path), root.join(path)).unwrap();
        }
        let home_secret = PathBuf::from(
            std::env::var_os("HOME").unwrap_or_else(|| std::env::temp_dir().into_os_string()),
        )
        .join(format!(".{}", temp.file_name().unwrap().to_string_lossy()));
        use std::io::Write;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&home_secret)
            .unwrap()
            .write_all(b"test-only home sentinel")
            .unwrap();
        Self {
            temp,
            root,
            home_secret,
        }
    }
    fn command(&self, action: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
        command
            .args(["rust", action])
            .arg(&self.root)
            .args(["--cache-dir"])
            .arg(self.temp.join("cache"))
            .args(["--format", "json"]);
        command
    }
    fn sandbox(&self, action: &str) -> Output {
        self.command(action).arg("--sandbox-rust").output().unwrap()
    }
    #[cfg(target_os = "linux")]
    fn script(&self, source: &str) {
        fs::write(self.root.join("native/build.rs"), source).unwrap();
    }
    fn assert_clean(&self) {
        fn visit(path: &Path) {
            if !path.exists() {
                return;
            }
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                assert!(
                    !entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".willow-sandbox-stage-"),
                    "staging survived: {:?}",
                    entry.path()
                );
                if entry.file_type().unwrap().is_dir() {
                    visit(&entry.path());
                }
            }
        }
        visit(&self.temp);
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp);
        let _ = fs::remove_file(&self.home_secret);
    }
}
fn details(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}
fn available(fixture: &Fixture) -> bool {
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("doctor")
        .arg(&fixture.root)
        .args(["--format", "json"])
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let available = value["rust_build_sandbox"]["available"] == true;
    if !available {
        eprintln!("containment unavailable: {}", value["rust_build_sandbox"]);
    }
    available
}

#[test]
fn sandbox_backend_is_honest_and_never_falls_back() {
    let fixture = Fixture::new();
    if available(&fixture) {
        return;
    }
    let output = fixture.sandbox("check");
    assert!(!output.status.success());
    assert!(
        details(&output).contains("SandboxUnavailable"),
        "{}",
        details(&output)
    );
    assert!(!fixture.root.join(".willow/rust/Cargo.lock").exists());
    fixture.assert_clean();
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_contains_files_network_environment_and_descendants() {
    use std::net::TcpListener;
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let outside = fixture.temp.join("outside");
    fs::write(&outside, "sentinel").unwrap();
    std::os::unix::fs::symlink(&outside, fixture.root.join("escape")).unwrap();
    let helper = fixture.root.join("unapproved-helper");
    fs::copy("/usr/bin/true", &helper).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let socket_path = fixture.root.join("host.sock");
    let unix = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
    unix.set_nonblocking(true).unwrap();
    fixture.script(&format!(r#"fn main() {{
        assert!(std::fs::write({outside:?}, b"escaped").is_err());
        assert!(std::fs::read({outside:?}).is_err());
        assert!(std::fs::read({home_secret:?}).is_err());
        assert!(std::fs::read({escape:?}).is_err());
        assert!(std::fs::write({source:?}, b"changed").is_err());
        assert!(std::process::Command::new({helper:?}).status().is_err());
        assert!(std::process::Command::new("rustdoc").arg("--version").status().unwrap().success());
        assert!(std::env::var_os("SSH_AUTH_SOCK").is_none());
        assert!(std::env::var_os("AWS_SECRET_ACCESS_KEY").is_none());
        assert!(std::net::TcpStream::connect({address:?}).is_err());
        assert!(std::os::unix::net::UnixStream::connect({socket:?}).is_err());
        assert!(!std::process::Command::new("/bin/sh").args(["-c", {child:?}]).status().unwrap().success());
        assert!(!std::process::Command::new("/usr/bin/unshare").args(["-Ur", "true"]).status().unwrap().success());
    }}"#, outside = outside.to_str().unwrap(), home_secret = fixture.home_secret.to_str().unwrap(), helper = helper.to_str().unwrap(), escape = fixture.root.join("escape").to_str().unwrap(),
        source = fixture.root.join("src/main.wi").to_str().unwrap(), socket = socket_path.to_str().unwrap(), address = address.to_string(), child = format!("printf escaped > '{}'", outside.display())));
    let output = fixture
        .command("check")
        .arg("--sandbox-rust")
        .env("AWS_SECRET_ACCESS_KEY", "not-forwarded")
        .env("SSH_AUTH_SOCK", "/test-agent")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", details(&output));
    assert_eq!(fs::read_to_string(&outside).unwrap(), "sentinel");
    assert_eq!(
        fs::read_to_string(&fixture.home_secret).unwrap(),
        "test-only home sentinel"
    );
    assert!(listener.accept().is_err());
    assert!(unix.accept().is_err());
    assert!(fixture.root.join(".willow/rust/Cargo.lock").is_file());
    fixture.assert_clean();
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_failure_preserves_locks_and_removes_staging() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let first = fixture.sandbox("check");
    assert!(first.status.success(), "{}", details(&first));
    let project_lock = fs::read(fixture.root.join("project.lock")).unwrap();
    let cargo_lock = fs::read(fixture.root.join(".willow/rust/Cargo.lock")).unwrap();
    let dependency_manifest = fixture.root.join("native/Cargo.toml");
    let changed = fs::read_to_string(&dependency_manifest)
        .unwrap()
        .replace("1.2.3", "1.2.4");
    fs::write(dependency_manifest, changed).unwrap();
    for script in [
        "fn main() { panic!(\"intentional build failure\"); }",
        "fn main() { std::process::abort(); }",
    ] {
        fixture.script(script);
        let output = fixture.sandbox("check");
        assert!(!output.status.success());
        assert_eq!(
            fs::read(fixture.root.join("project.lock")).unwrap(),
            project_lock
        );
        assert_eq!(
            fs::read(fixture.root.join(".willow/rust/Cargo.lock")).unwrap(),
            cargo_lock
        );
        fixture.assert_clean();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_offline_frozen_missing_dependencies_and_policy_errors() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let frozen = fixture
        .command("check")
        .args(["--sandbox-rust", "--frozen"])
        .output()
        .unwrap();
    assert!(!frozen.status.success());
    assert!(!fixture.root.join("project.lock").exists());
    let success = fixture
        .command("check")
        .args(["--sandbox-rust", "--offline"])
        .output()
        .unwrap();
    assert!(success.status.success(), "{}", details(&success));
    let success = fixture
        .command("check")
        .args(["--sandbox-rust", "--frozen"])
        .output()
        .unwrap();
    assert!(success.status.success(), "{}", details(&success));
    let manifest = fixture.root.join("project.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\nwillow_missing_sandbox_dependency = \"=9999.0.0\"\n");
    fs::write(&manifest, text).unwrap();
    assert!(!fixture.sandbox("check").status.success());
    let policy = fixture.temp.join("policy.json");
    fs::write(&policy, "{\"version\":999}").unwrap();
    let output = fixture
        .command("check")
        .arg("--sandbox-rust-policy")
        .arg(policy)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(details(&output).contains("SandboxPolicyInvalid"));
    fixture.assert_clean();
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_cache_provenance_and_policy_change_are_distinct() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let trusted = fixture
        .command("metadata")
        .arg("--offline")
        .output()
        .unwrap();
    assert!(trusted.status.success(), "{}", details(&trusted));
    let trusted: serde_json::Value = serde_json::from_slice(&trusted.stdout).unwrap();
    let isolated = fixture.sandbox("metadata");
    assert!(isolated.status.success(), "{}", details(&isolated));
    let isolated: serde_json::Value = serde_json::from_slice(&isolated.stdout).unwrap();
    assert_eq!(trusted["bridge"]["sandboxed"], false);
    assert_eq!(isolated["bridge"]["sandboxed"], true);
    assert_ne!(
        trusted["bridge"]["cache_key"],
        isolated["bridge"]["cache_key"]
    );
    let mut policy = willow_compiler::toolchain::rust_bridge_build::sandbox::Policy::default();
    policy.seconds += 1;
    let path = fixture.temp.join("policy.json");
    fs::write(&path, serde_json::to_vec(&policy).unwrap()).unwrap();
    let changed = fixture
        .command("metadata")
        .arg("--sandbox-rust-policy")
        .arg(&path)
        .output()
        .unwrap();
    assert!(changed.status.success(), "{}", details(&changed));
    let changed: serde_json::Value = serde_json::from_slice(&changed.stdout).unwrap();
    assert_ne!(
        changed["bridge"]["cache_key"],
        isolated["bridge"]["cache_key"]
    );
    assert!(Path::new(trusted["bridge"]["manifest"].as_str().unwrap()).is_file());
    fixture.assert_clean();
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_child_timeout_and_oversized_artifact_publish_nothing() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    // Observe the descendant through the kernel process list; no sleep orders the test.
    fixture.script(
        r#"fn main() {
        std::process::Command::new("/bin/sh")
            .args(["-c", "while :; do :; done", "willow-sandbox-timeout-child"])
            .status().unwrap();
    }"#,
    );
    let mut policy = willow_compiler::toolchain::rust_bridge_build::sandbox::Policy {
        seconds: 20,
        ..Default::default()
    };
    let path = fixture.temp.join("policy.json");
    fs::write(&path, serde_json::to_vec(&policy).unwrap()).unwrap();
    use std::process::Stdio;
    let child = fixture
        .command("check")
        .arg("--sandbox-rust-policy")
        .arg(&path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let unit = format!("willow-rust-sandbox-{}-1.service", child.id());
    let uid = fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| {
            line.strip_prefix("Uid:")
                .and_then(|s| s.split_whitespace().next())
                .map(str::to_owned)
        })
        .unwrap();
    let group = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/{unit}"
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut observed = false;
    while std::time::Instant::now() < deadline {
        if let Ok(processes) = fs::read_to_string(group.join("cgroup.procs")) {
            observed = processes.split_whitespace().any(|pid| {
                fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|bytes| {
                    bytes
                        .windows(b"willow-sandbox-timeout-child".len())
                        .any(|w| w == b"willow-sandbox-timeout-child")
                })
            });
            if observed {
                break;
            }
        }
        std::thread::yield_now();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        observed,
        "descendant never reached its sequence point: {}",
        details(&output)
    );
    assert!(
        !group.exists(),
        "process cgroup survived worker termination"
    );
    assert!(!output.status.success());
    assert!(
        details(&output).contains("SandboxResourceLimit"),
        "{}",
        details(&output)
    );
    assert!(!fixture.root.join("project.lock").exists());
    fixture.assert_clean();
    fs::remove_file(fixture.root.join("native/build.rs")).unwrap();
    policy.seconds = 300;
    policy.output_bytes = 1024;
    fs::write(&path, serde_json::to_vec(&policy).unwrap()).unwrap();
    let executable = fixture.temp.join("program");
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("build")
        .arg(&fixture.root)
        .arg("--runtime-lib")
        .arg(runtime_archive())
        .arg("--sandbox-rust-policy")
        .arg(&path)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{}", details(&output));
    assert!(
        details(&output).contains("SandboxInvalidOutput"),
        "{}",
        details(&output)
    );
    assert!(!executable.exists());
    assert!(!fixture.root.join("project.lock").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_build_links_and_runs_the_example_and_rejects_output_links() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    fs::write(
        fixture.root.join("src/main.wi"),
        "import native; fn main() { println(native::answer()); }",
    )
    .unwrap();
    let output = fixture.temp.join("program");
    let build = || {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .arg("build")
            .arg(&fixture.root)
            .arg("--runtime-lib")
            .arg(runtime_archive())
            .arg("--sandbox-rust")
            .arg("-o")
            .arg(&output)
            .output()
            .unwrap()
    };
    let result = build();
    assert!(result.status.success(), "{}", details(&result));
    let result = Command::new(&output).output().unwrap();
    assert!(result.status.success(), "{}", details(&result));
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "42");
    let lock_before = fs::read(fixture.root.join("project.lock")).unwrap();
    let dependency_manifest = fixture.root.join("native/Cargo.toml");
    let changed = fs::read_to_string(&dependency_manifest)
        .unwrap()
        .replace("1.2.3", "1.2.4");
    fs::write(dependency_manifest, changed).unwrap();
    let sentinel = fixture.temp.join("sentinel");
    fs::write(&sentinel, "preserved").unwrap();
    let source_map = PathBuf::from(format!("{}.wsmap", output.display()));
    fs::remove_file(&source_map).unwrap();
    std::os::unix::fs::symlink(&sentinel, &source_map).unwrap();
    let result = build();
    assert!(!result.status.success());
    assert!(details(&result).contains("SandboxInvalidOutput"));
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "preserved");
    assert_eq!(
        fs::read(fixture.root.join("project.lock")).unwrap(),
        lock_before
    );
    fs::remove_file(source_map).unwrap();
    fs::remove_file(&output).unwrap();
    std::os::unix::fs::symlink(&sentinel, &output).unwrap();
    let result = build();
    assert!(!result.status.success());
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "preserved");
    assert_eq!(
        fs::read(fixture.root.join("project.lock")).unwrap(),
        lock_before
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_proc_macro_runs_inside_the_same_boundary() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let macros = fixture.root.join("native/probe-macro");
    fs::create_dir_all(macros.join("src")).unwrap();
    fs::write(
        macros.join("Cargo.toml"),
        "[package]\nname='probe_macro'\nversion='0.1.0'\nedition='2024'\n[lib]\nproc-macro=true\n",
    )
    .unwrap();
    fs::write(
        macros.join("src/lib.rs"),
        format!(
            r#"
        #[proc_macro]
        pub fn answer(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{
            assert!(std::fs::read({secret:?}).is_err());
            assert!(std::net::TcpStream::connect("127.0.0.1:9").is_err());
            "pub fn answer() -> i32 {{ 42 }}".parse().unwrap()
        }}"#,
            secret = fixture.home_secret.to_str().unwrap()
        ),
    )
    .unwrap();
    let manifest = fixture.root.join("native/Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[dependencies]\nprobe_macro={path='probe-macro'}\n");
    fs::write(manifest, text).unwrap();
    fs::write(
        fixture.root.join("native/src/lib.rs"),
        "probe_macro::answer!();",
    )
    .unwrap();
    let output = fixture.sandbox("check");
    assert!(output.status.success(), "{}", details(&output));
    assert_eq!(
        fs::read_to_string(&fixture.home_secret).unwrap(),
        "test-only home sentinel"
    );
    fixture.assert_clean();
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_missing_user_backend_fails_before_any_cargo_build() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let hostile = hostile_tools(&fixture);
    fixture.script("fn main() { panic!(\"project build must never start\"); }");
    // Hide the service-manager socket in a disposable outer namespace. The
    // production backend must reject this host, without a trusted retry.
    for action in ["check", "doctor"] {
        let output = Command::new("/usr/bin/bwrap")
            .args([
                "--unshare-all",
                "--unshare-user",
                "--ro-bind",
                "/",
                "/",
                "--tmpfs",
                "/run",
                "--tmpfs",
                "/tmp",
            ])
            .arg("--bind")
            .arg(&fixture.temp)
            .arg(&fixture.temp)
            .arg("--")
            .arg(env!("CARGO_BIN_EXE_willow"))
            .args(if action == "doctor" {
                &["doctor"][..]
            } else {
                &["rust", "check"][..]
            })
            .arg(&fixture.root)
            .args(["--sandbox-rust", "--format=json"])
            // The host TMPDIR may be under the read-only root mount. Use the
            // private writable mount so storage does not mask backend rejection.
            .env("TMPDIR", "/tmp")
            .env("PATH", &hostile)
            .env("RUSTC_WRAPPER", hostile.join("wrapper"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            !fixture.temp.join("escaped").exists(),
            "unavailable backend executed a host probe"
        );
        assert!(
            details(&output).contains("SandboxUnavailable"),
            "{}",
            details(&output)
        );
        assert!(!details(&output).contains("project build must never start"));
        assert!(!fixture.root.join(".willow/rust/Cargo.lock").exists());
        assert!(!fixture.root.join("project.lock").exists());
        if action == "doctor" {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["cargo"]["deferred"], "SandboxUnavailable");
            assert_eq!(report["rustc"]["deferred"], "SandboxUnavailable");
        }
    }
    fixture.assert_clean();
}

#[cfg(target_os = "linux")]
fn runtime_archive() -> PathBuf {
    static RUNTIME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            // Explicit trusted fixture preparation for bridge-only tests. The
            // runtime development regression deliberately never uses this override.
            let root = Path::new(env!("CARGO_MANIFEST_DIR"));
            let target = root.join("target");
            let built = Command::new(env!("CARGO"))
                .args(["build", "--offline", "-p", "willow_runtime", "--target-dir"])
                .arg(&target)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(built.status.success(), "{}", details(&built));
            let path = target.join("debug/libwillow_runtime.a");
            assert!(path.is_file());
            path
        })
        .clone()
}

#[cfg(target_os = "linux")]
fn hostile_tools(fixture: &Fixture) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = fixture.temp.join("hostile-bin");
    fs::create_dir(&bin).unwrap();
    for tool in ["cargo", "rustc", "cc", "wrapper"] {
        let path = bin.join(tool);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf escaped > '{}'\nexit 73\n",
                fixture.temp.join("escaped").display()
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    bin
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_doctor_never_executes_host_path_or_environment_wrappers() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let bin = hostile_tools(&fixture);
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("doctor")
        .arg(&fixture.root)
        .args(["--sandbox-rust", "--format=json"])
        .env("PATH", &bin)
        .env("RUSTC_WRAPPER", bin.join("wrapper"))
        .env("RUSTUP_TOOLCHAIN", "not-a-real-toolchain")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", details(&output));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for tool in ["cargo", "rustc", "native_linker"] {
        assert_eq!(report[tool]["available"], true);
    }
    assert!(!fixture.temp.join("escaped").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_runtime_opt_in_rebuild_ignores_host_wrappers_and_writable_target() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let report = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("doctor")
        .arg(&fixture.root)
        .args(["--sandbox-rust", "--format=json"])
        .env("WILLOW_REBUILD_RUNTIME", "1")
        .env_remove("WILLOW_RUNTIME_LIB")
        .output()
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(value["runtime"]["origin"], "sandbox-development");
    assert!(value["runtime"]["path"].is_null());
    assert_eq!(value["runtime"]["cargo_required"], true);
    let bin = hostile_tools(&fixture);
    fs::write(
        fixture.root.join("project.toml"),
        "[project]\nname='isolated_runtime'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("src/main.wi"),
        "fn main() { println(42); }",
    )
    .unwrap();
    fs::remove_file(fixture.root.join("src/native.rs")).unwrap();
    let executable = fixture.temp.join("program");
    let target = fixture.temp.join("host-target");
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("build")
        .arg(&fixture.root)
        .args(["--sandbox-rust", "-o"])
        .arg(&executable)
        .env("PATH", &bin)
        .env("CARGO_TARGET_DIR", &target)
        .env("RUSTC_WRAPPER", bin.join("wrapper"))
        .env("RUSTUP_TOOLCHAIN", "not-a-real-toolchain")
        .env_remove("WILLOW_RUNTIME_LIB")
        .env("WILLOW_REBUILD_RUNTIME", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", details(&output));
    assert!(!fixture.temp.join("escaped").exists());
    assert!(
        !target.exists(),
        "runtime opt-in rebuild wrote the host target tree"
    );
    let run = Command::new(executable).output().unwrap();
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_publication_handles_long_names_and_preserves_existing_bundle_on_failure() {
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    fs::write(
        fixture.root.join("src/main.wi"),
        "import native; fn main() { println(native::answer()); }",
    )
    .unwrap();
    let build = |path: &Path| {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .arg("build")
            .arg(&fixture.root)
            .arg("--runtime-lib")
            .arg(runtime_archive())
            .args(["--sandbox-rust", "-o"])
            .arg(path)
            .output()
            .unwrap()
    };
    let invalid = fixture.temp.join("x".repeat(252));
    let failed = build(&invalid);
    assert!(!failed.status.success(), "{}", details(&failed));
    assert!(!invalid.exists());
    assert!(!fixture.root.join("project.lock").exists());
    assert!(!fixture.root.join(".willow/rust/Cargo.lock").exists());
    let output = fixture.temp.join("y".repeat(245));
    let distribution = PathBuf::from(format!("{}.native", output.display()));
    std::os::unix::fs::symlink(fixture.temp.join("missing"), &distribution).unwrap();
    let failed = build(&output);
    assert!(!failed.status.success());
    assert!(!output.exists());
    assert!(!fixture.root.join("project.lock").exists());
    fs::remove_file(&distribution).unwrap();
    let success = build(&output);
    assert!(success.status.success(), "{}", details(&success));
    let source_map = PathBuf::from(format!("{}.wsmap", output.display()));
    let executable_before = fs::read(&output).unwrap();
    let map_before = fs::read(&source_map).unwrap();
    let project_lock = fs::read(fixture.root.join("project.lock")).unwrap();
    let cargo_lock = fs::read(fixture.root.join(".willow/rust/Cargo.lock")).unwrap();
    fs::write(&invalid, b"existing executable").unwrap();
    let failed = build(&invalid);
    assert!(!failed.status.success());
    assert_eq!(fs::read(&invalid).unwrap(), b"existing executable");
    assert_eq!(fs::read(&output).unwrap(), executable_before);
    assert_eq!(fs::read(&source_map).unwrap(), map_before);
    assert_eq!(
        fs::read(fixture.root.join("project.lock")).unwrap(),
        project_lock
    );
    assert_eq!(
        fs::read(fixture.root.join(".willow/rust/Cargo.lock")).unwrap(),
        cargo_lock
    );
    fixture.assert_clean();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn sandbox_linker_mounts_declared_native_inputs_without_a_rust_bridge() {
    use std::collections::BTreeMap;
    use willow_compiler::toolchain::native::{
        Artifact, Library, LinkInput, Linkage, NativeManifest, Source, digest_tree,
    };
    let fixture = Fixture::new();
    if !available(&fixture) {
        return;
    }
    let library = fixture.root.join("extra");
    fs::create_dir(&library).unwrap();
    fs::write(library.join("value.c"), "int value(void) { return 42; }").unwrap();
    assert!(
        Command::new("/usr/bin/cc")
            .arg("-c")
            .arg(library.join("value.c"))
            .arg("-o")
            .arg(library.join("value.o"))
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("/usr/bin/ar")
            .arg("cr")
            .arg(library.join("libvalue.a"))
            .arg(library.join("value.o"))
            .status()
            .unwrap()
            .success()
    );
    let mut manifest =
        willow_compiler::project::ProjectManifest::load(&fixture.root.join("project.toml"))
            .unwrap();
    manifest.rust_dependencies.clear();
    manifest.native = Some(NativeManifest {
        roots: vec!["value".into()],
        reproducible: true,
        libraries: BTreeMap::from([(
            "value".into(),
            Library {
                name: "value".into(),
                version: "1".into(),
                license: "MIT".into(),
                provenance: "test fixture".into(),
                dependencies: vec![],
                targets: BTreeMap::from([(
                    "x86_64-unknown-linux-gnu".into(),
                    Artifact {
                        build: None,
                        source: Source::Local {
                            path: "extra".into(),
                        },
                        digest: digest_tree(&library).unwrap(),
                        architecture: "x86_64".into(),
                        abi: "c-sysv".into(),
                        abi_version: "1".into(),
                        linkage: Linkage::Static,
                        loader: None,
                        inputs: vec![
                            LinkInput::Search(".".into()),
                            LinkInput::File("libvalue.a".into()),
                        ],
                        header_roots: vec![],
                        adapter_roots: vec![],
                    },
                )]),
            },
        )]),
    });
    fs::write(
        fixture.root.join("project.toml"),
        format!(
            "[project]\nname='native_link'\nversion='0.1.0'\n{}",
            toml::to_string(&BTreeMap::from([(
                "native",
                manifest.native.as_ref().unwrap()
            )]))
            .unwrap()
        ),
    )
    .unwrap();
    fs::write(
        fixture.root.join("src/main.wi"),
        "fn main() { println(42); }",
    )
    .unwrap();
    fs::remove_file(fixture.root.join("src/native.rs")).unwrap();
    let executable = fixture.temp.join("program");
    let build = Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("build")
        .arg(&fixture.root)
        .args(["--sandbox-rust", "--runtime-lib"])
        .arg(runtime_archive())
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    assert!(build.status.success(), "{}", details(&build));
    let run = Command::new(executable).output().unwrap();
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
}
