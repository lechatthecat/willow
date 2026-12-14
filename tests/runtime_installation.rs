#![allow(clippy::unwrap_used, reason = "test fixtures fail immediately")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Install(PathBuf);
impl Install {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "willow runtime install {} {}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::copy(
            env!("CARGO_BIN_EXE_willow"),
            root.join("bin").join(binary()),
        )
        .unwrap();
        fs::write(root.join("hello.wi"), "fn main() { println(42); }\n").unwrap();
        fs::write(
            root.join("project.toml"),
            "[project]\nname = \"plain-runtime\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        // Doctor reports plain paths; Windows canonicalization adds a verbatim `\\?\` prefix.
        let root = fs::canonicalize(root).unwrap();
        let plain = root.to_str().and_then(|path| path.strip_prefix(r"\\?\"));
        Self(plain.map_or(root.clone(), PathBuf::from))
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(self.0.join("bin").join(binary()));
        cmd.current_dir(&self.0)
            .env_remove("WILLOW_RUNTIME_LIB")
            .env_remove("WILLOW_REBUILD_RUNTIME")
            .env("CARGO_TARGET_DIR", self.0.join("must not build"));
        cmd
    }
    fn install(&self, bundled: bool) -> PathBuf {
        let directory = self.0.join(if bundled { "lib" } else { "bin" });
        fs::create_dir_all(&directory).unwrap();
        let destination = directory.join(archive());
        fs::copy(built_runtime(), &destination).unwrap();
        destination
    }
    #[cfg(unix)]
    fn forbid_rust(&self, cmd: &mut Command) {
        use std::os::unix::fs::PermissionsExt;
        let directory = self.0.join("forbidden tools");
        fs::create_dir_all(&directory).unwrap();
        for name in ["cargo", "rustc", "rustup"] {
            let tool = directory.join(name);
            fs::write(
                &tool,
                "#!/bin/sh\nprintf invoked >> \"$RUST_INVOCATIONS\"\nexit 99\n",
            )
            .unwrap();
            fs::set_permissions(tool, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut paths = vec![directory];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        cmd.env("PATH", std::env::join_paths(paths).unwrap())
            .env("RUST_INVOCATIONS", self.0.join("invocations"));
    }
    fn no_rust_called(&self) {
        assert!(!self.0.join("invocations").exists());
        assert!(!self.0.join("must not build").exists());
    }
}
impl Drop for Install {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn binary() -> String {
    format!("willow{}", std::env::consts::EXE_SUFFIX)
}
fn archive() -> &'static str {
    if cfg!(target_env = "msvc") {
        "willow_runtime.lib"
    } else {
        "libwillow_runtime.a"
    }
}
fn built_runtime() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_willow"))
        .parent()
        .unwrap()
        .join(archive())
}
fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}
fn error(output: Output, text: &str) {
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(text),
        "{output:?}"
    );
}

#[test]
#[cfg(unix)]
fn installed_runtime_runs_and_builds_both_modes_without_rust_tools() {
    for bundled in [false, true] {
        if cfg!(feature = "packaged") && !bundled {
            continue;
        }
        let install = Install::new();
        install.install(bundled);
        for release in [false, true] {
            for operation in ["run", "build"] {
                let mut cmd = install.command();
                install.forbid_rust(&mut cmd);
                cmd.args([operation, "hello.wi"]);
                if operation == "build" {
                    cmd.args(["-o", "program"]);
                }
                if release {
                    cmd.arg("--release");
                    if cfg!(feature = "packaged") {
                        cmd.env("WILLOW_REBUILD_RUNTIME", "1");
                    }
                }
                let output = success(cmd.output().unwrap());
                let output = if operation == "build" {
                    success(Command::new(install.0.join("program")).output().unwrap())
                } else {
                    output
                };
                assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
                install.no_rust_called();
            }
        }
    }
}

#[test]
#[cfg(unix)]
fn missing_stale_and_explicit_runtime_diagnostics_never_invoke_cargo() {
    let install = Install::new();
    for release in [false, true] {
        let mut cmd = install.command();
        install.forbid_rust(&mut cmd);
        cmd.args(["run", "hello.wi"]);
        if release {
            cmd.arg("--release");
        }
        error(cmd.output().unwrap(), "missing or unreadable");
    }
    let runtime = install.install(cfg!(feature = "packaged"));
    fs::write(&runtime, b"!<arch>\n").unwrap();
    let mut cmd = install.command();
    install.forbid_rust(&mut cmd);
    error(
        cmd.args(["run", "hello.wi"]).output().unwrap(),
        "stale or incompatible",
    );
    for contents in [b"corrupt".as_slice(), b"!<thin>\n".as_slice()] {
        fs::write(&runtime, contents).unwrap();
        let mut cmd = install.command();
        install.forbid_rust(&mut cmd);
        error(
            cmd.args(["run", "hello.wi"]).output().unwrap(),
            "stale or incompatible",
        );
    }
    let mut cmd = install.command();
    install.forbid_rust(&mut cmd);
    error(
        cmd.args(["run", "hello.wi", "--runtime-lib", "absent explicit"])
            .output()
            .unwrap(),
        "absent explicit",
    );
    // Explicit selection wins over both a stale bundled archive and development opt-in.
    let mut cmd = install.command();
    install.forbid_rust(&mut cmd);
    success(
        cmd.env("WILLOW_REBUILD_RUNTIME", "1")
            .env("WILLOW_RUNTIME_LIB", "absent environment")
            .args(["run", "hello.wi", "--runtime-lib"])
            .arg(built_runtime())
            .output()
            .unwrap(),
    );
    let mut cmd = install.command();
    install.forbid_rust(&mut cmd);
    success(
        cmd.env("WILLOW_REBUILD_RUNTIME", "1")
            .env("WILLOW_RUNTIME_LIB", built_runtime())
            .args(["run", "hello.wi"])
            .output()
            .unwrap(),
    );
    install.no_rust_called();
}

#[test]
fn doctor_reports_runtime_origin_compatibility_and_cargo_requirement() {
    let install = Install::new();
    let runtime = install.install(cfg!(feature = "packaged"));
    let report = |cmd: &mut Command| -> serde_json::Value {
        let output = cmd.args(["doctor", "--format=json"]).output().unwrap();
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let value = report(&mut install.command());
    assert_eq!(value["runtime"]["available"], true);
    assert_eq!(value["runtime"]["path"], serde_json::json!(runtime));
    assert_eq!(
        value["runtime"]["origin"],
        if cfg!(feature = "packaged") {
            "bundled"
        } else {
            "sibling"
        }
    );
    assert_eq!(value["cargo"]["required"], false);
    assert_eq!(value["runtime"]["cargo_required"], false);
    let value = report(install.command().env("WILLOW_RUNTIME_LIB", built_runtime()));
    assert_eq!(value["runtime"]["origin"], "explicit");
    assert_eq!(value["runtime"]["available"], true);
    let value = report(install.command().env("WILLOW_REBUILD_RUNTIME", "1"));
    assert_eq!(
        value["runtime"]["cargo_required"],
        !cfg!(feature = "packaged")
    );
    assert_eq!(value["cargo"]["required"], !cfg!(feature = "packaged"));
    fs::write(&runtime, b"!<arch>\n").unwrap();
    let value = report(&mut install.command());
    assert_eq!(value["runtime"]["available"], false);
    assert!(
        value["runtime"]["error"]
            .as_str()
            .unwrap()
            .contains("stale")
    );
    let output = install.command().arg("doctor").output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("runtime origin:") && text.contains("Cargo required: false"));
    assert!(text.contains("stale or incompatible"));
    install.no_rust_called();
}

#[test]
#[cfg(all(unix, not(feature = "packaged")))]
fn runtime_development_requires_exact_opt_in_and_propagates_cargo_failure() {
    let install = Install::new();
    install.install(false);
    for value in ["", "0", "true"] {
        let mut cmd = install.command();
        install.forbid_rust(&mut cmd);
        success(
            cmd.env("WILLOW_REBUILD_RUNTIME", value)
                .args(["run", "hello.wi"])
                .output()
                .unwrap(),
        );
    }
    install.no_rust_called();
    let mut cmd = install.command();
    install.forbid_rust(&mut cmd);
    error(
        cmd.env("WILLOW_REBUILD_RUNTIME", "1")
            .args(["run", "hello.wi"])
            .output()
            .unwrap(),
        "cargo failed to build willow_runtime",
    );
    assert!(install.0.join("invocations").exists());
}

#[test]
#[cfg(not(feature = "packaged"))]
fn runtime_development_rebuilds_and_runs_with_cargo() {
    let install = Install::new();
    // Select target-qualified output; do not replace concurrent tests' archive.
    let target = Path::new(env!("CARGO_BIN_EXE_willow"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let output = success(
        install
            .command()
            .env("WILLOW_REBUILD_RUNTIME", "1")
            .env("CARGO_TARGET_DIR", target)
            .args(["run", "hello.wi"])
            .output()
            .unwrap(),
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
}

#[test]
fn interop_uses_cargo_without_inheriting_repository_toolchain_pin() {
    let install = Install::new();
    install.install(cfg!(feature = "packaged"));
    fs::write(
        install.0.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"invalid-willow-test-toolchain\"\n",
    )
    .unwrap();
    fs::write(
        install.0.join("project.toml"),
        "[project]\nname = \"runtime-interop\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(install.0.join("src")).unwrap();
    fs::write(
        install.0.join("src/main.wi"),
        "import native; fn main() { println(native::answer()); }\n",
    )
    .unwrap();
    fs::write(
        install.0.join("src/native.rs"),
        "pub fn answer() -> i64 { 42 }\n",
    )
    .unwrap();
    let output = success(
        install
            .command()
            .env_remove("RUSTUP_TOOLCHAIN")
            .arg("run")
            .output()
            .unwrap(),
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
    error(
        install
            .command()
            .env("RUSTUP_TOOLCHAIN", "invalid-willow-test-toolchain")
            .arg("run")
            .output()
            .unwrap(),
        "invalid-willow-test-toolchain",
    );
}
