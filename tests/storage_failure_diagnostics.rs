#![allow(
    clippy::unwrap_used,
    reason = "Regression fixtures fail loudly on setup or malformed diagnostics"
)]

//! Focused perspectives (all are exercised by this module or the named unit tests):
//! 1. ld EFBIG under setrlimit; 2. undefined GNU symbols; 3. LLVM undefined symbols;
//! 4. Apple undefined symbols; 5. MSVC unresolved externals; 6. EDQUOT;
//! 7. ENOSPC; 8. EROFS; 9. EACCES; 10. I/O takes priority over ABI errors;
//! 11. unknown linker failures get no ABI advice; 12. paths containing spaces;
//! 13. early first-unit EFBIG; 14. late EFBIG after successful units;
//! 15. injected StorageFull writer; 16. injected distinct causes remain distinct;
//! 17. repeated causes scale to 512 units with one report per cause;
//! 18. old records survive a failed append; 19. read-only TMPDIR;
//! 20. check; 21. build; 22. run; 23. single file; 24. project;
//! 25. human; 26. ndjson; 27. earlier entry syntax diagnostics preserved;
//! 28. imported syntax diagnostics/paths preserved; 29. nonzero exit status;
//! 30. no executed child after compile failure; 31. scratch directory cleanup;
//! 32. successful ndjson run keeps stdout a valid event stream;
//! 33. zero-limit project lock failure names its temporary path;
//! 34. copy-source flush failure names the source pack; 35. child failure status;
//! 36. diagnostic source read failure keeps diagnostics and fails the build;
//! 37. linker spawn failure is structured and cleans intermediate files;
//! 38. errno-like output directories are not I/O causes;
//! 39. errno-like paths do not override actual permission errors;
//! 40. errno-like undefined symbols retain ABI help;
//! 41. diagnostic-like filenames do not create ABI advice;
//! 42. classification visits each line once as count and line length grow.
//!
//! Portable unit counterparts: `artifact_failure_*` and `link_failure_*`.

#[cfg(target_os = "linux")]
mod linux {
    use serde_json::Value;
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, process::CommandExt},
        path::{Path, PathBuf},
        process::{Command, Output},
    };

    struct Fixture {
        root: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "willow-storage-diagnostics-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(root.join("scratch")).unwrap();
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(root.join("project.toml"), "[project]\nname = \"storage_diagnostics\"\nversion = \"0.1.0\"\nentry = \"src/main.wi\"\n").unwrap();
            Self { root }
        }
        fn write(&self, name: &str, source: &str) {
            fs::write(self.root.join("src").join(name), source).unwrap();
        }
        fn command(&self, command: &str, project: bool, format: &str) -> Command {
            let mut process = Command::new(env!("CARGO_BIN_EXE_willow"));
            process
                .current_dir(&self.root)
                .args([
                    command,
                    if project { "." } else { "src/main.wi" },
                    "--format",
                    format,
                ])
                .env("TMPDIR", self.root.join("scratch"))
                .env_remove("WILLOW_QUERY_CACHE");
            if command == "build" {
                process.args(["-o", "output with spaces"]);
            }
            process
        }
        fn clean(&self) {
            assert_eq!(
                fs::read_dir(self.root.join("scratch")).unwrap().count(),
                0,
                "scratch must be removed after failure"
            );
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ =
                fs::set_permissions(self.root.join("scratch"), fs::Permissions::from_mode(0o700));
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn limit_file_size(command: &mut Command, bytes: u64) {
        // Only the child inherits this limit. No process-global test races or
        // sleep-based ordering: pre_exec establishes the limit before exec.
        unsafe {
            command.pre_exec(move || {
                if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                let limit = libc::rlimit {
                    rlim_cur: bytes,
                    rlim_max: bytes,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    fn diagnostics(output: &Output, format: &str) -> String {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        if format == "human" {
            return String::from_utf8(output.stderr.clone()).unwrap();
        }
        let stdout = String::from_utf8(output.stdout.clone()).unwrap();
        let values: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let last = values.last().unwrap();
        assert_eq!(last["event"], "request.finished", "{stdout}");
        assert_eq!(last["data"]["exit_code"], 1, "{stdout}");
        values
            .iter()
            .filter(|v| v["event"] == "diagnostic")
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assert_storage(output: &Output, format: &str, root: &Path) -> String {
        let text = diagnostics(output, format);
        assert_eq!(text.matches("E0700").count(), 1, "{text}");
        assert!(text.contains("TMPDIR"), "{text}");
        assert!(
            text.contains(&root.join("scratch").display().to_string()),
            "{text}"
        );
        assert!(!text.contains("runtime ABI"), "{text}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("panicked"),
            "{output:?}"
        );
        text
    }

    #[test]
    fn storage_failure_efbig_early_late_cli_matrix() {
        for late in [false, true] {
            let f = Fixture::new();
            let padding = format!("// {}\n", "x".repeat(2 * 1024 * 1024));
            if late {
                f.write("main.wi", "import good; import broken; import huge; fn main() { println(\"CHILD RAN\"); }");
                f.write("good.wi", "pub fn good() -> i64 { return 1; }");
                f.write("broken.wi", "pub fn broken() { let = ; }");
                f.write("huge.wi", &(padding + "pub fn huge() {}"));
            } else {
                f.write("main.wi", &(padding + "fn main() { let = ; }"));
            }
            for command in ["check", "build", "run"] {
                for project in [false, true] {
                    for format in ["human", "ndjson"] {
                        let mut process = f.command(command, project, format);
                        limit_file_size(&mut process, if late { 512 * 1024 } else { 64 * 1024 });
                        let output = process.output().unwrap();
                        let text = assert_storage(&output, format, &f.root);
                        assert!(
                            text.contains("File too large"),
                            "{command} {project} {late}: {text}"
                        );
                        assert!(text.contains("E010"), "source diagnostics lost: {text}");
                        assert!(
                            text.contains(if late { "broken.wi" } else { "main.wi" }),
                            "{text}"
                        );
                        assert!(
                            !String::from_utf8_lossy(&output.stdout)
                                .lines()
                                .any(|line| line == "CHILD RAN")
                        );
                        f.clean();
                    }
                }
            }
        }
    }

    #[test]
    fn storage_failure_zero_limit_reports_project_lock_path() {
        for command in ["check", "build", "run"] {
            for format in ["human", "ndjson"] {
                let f = Fixture::new();
                f.write("main.wi", "fn main() {}");
                let mut process = f.command(command, true, format);
                limit_file_size(&mut process, 0);
                let output = process.output().unwrap();
                assert_eq!(output.status.code(), Some(1));
                let text = String::from_utf8(if format == "human" {
                    output.stderr
                } else {
                    output.stdout
                })
                .unwrap();
                assert!(
                    text.contains("File too large") && text.contains(".project.lock."),
                    "{text}"
                );
                assert!(!text.contains("runtime ABI"), "{text}");
                assert!(!f.root.join("project.lock").exists());
                assert!(!fs::read_dir(&f.root).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .ends_with(".tmp")
                }));
            }
        }
    }

    #[test]
    fn storage_failure_readonly_tmpdir_cli_matrix() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() {}");
        fs::set_permissions(f.root.join("scratch"), fs::Permissions::from_mode(0o555)).unwrap();
        for command in ["check", "build", "run"] {
            for project in [false, true] {
                for format in ["human", "ndjson"] {
                    let mut process = f.command(command, project, format);
                    // If tests are run by root, remove the DAC override in the
                    // child. Fixture parents/binary must be world-readable.
                    if unsafe { libc::geteuid() } == 0 {
                        process.uid(65534).gid(65534);
                    }
                    let output = process.output().unwrap();
                    let text = assert_storage(&output, format, &f.root);
                    assert!(text.contains("Permission denied"), "{text}");
                    f.clean();
                }
            }
        }
    }

    fn linker_limit(f: &Fixture) -> PathBuf {
        let bin = f.root.join("bin");
        fs::create_dir(&bin).unwrap();
        let source = bin.join("limit.c");
        // Limit only ld/cc, so frontend store writes succeed before the real
        // linker fails while writing its executable. No mocked ld message.
        fs::write(
            &source,
            r#"
#include <sys/resource.h>
#include <signal.h>
#include <unistd.h>
int main(int argc, char **argv) {
    (void)argc;
    struct rlimit limit = {65536, 65536};
    if (signal(SIGXFSZ, SIG_IGN) == SIG_ERR || setrlimit(RLIMIT_FSIZE, &limit)) return 90;
    argv[0] = "/usr/bin/cc";
    execv(argv[0], argv);
    return 91;
}
"#,
        )
        .unwrap();
        let result = Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(bin.join("cc"))
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        bin
    }

    fn runtime(fixture: &Fixture) -> PathBuf {
        use willow_compiler::toolchain::{HostToolchain, Toolchain};
        let archive = fixture.root.join("runtime.a");
        if !archive.exists() {
            // Use the matching archive built alongside the compiler and retain
            // its immutable snapshot. This never opts into a runtime rebuild.
            let mut options = willow_compiler::CompilerOptions::debug();
            options.target.cargo_target_dir =
                std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
            let toolchain = HostToolchain::new(&options.target);
            let path = toolchain.resolve_runtime_library().unwrap();
            if fs::hard_link(&path, &archive).is_err() {
                fs::copy(&path, &archive).unwrap();
            }
        }
        archive
    }

    // Match the build identity while deliberately omitting the runtime ABI.
    // An unmarked empty archive fails validation before reaching the linker.
    fn incomplete_runtime(fixture: &Fixture) -> PathBuf {
        let source = fixture.root.join("runtime_stamp.c");
        let object = fixture.root.join("runtime_stamp.o");
        let archive = fixture.root.join("incomplete.a");
        fs::write(
            &source,
            format!(
                "const unsigned char willow_runtime_build_{} = 0;\n",
                env!("WILLOW_RUNTIME_STAMP")
            ),
        )
        .unwrap();
        let output = Command::new("cc")
            .arg("-c")
            .arg(&source)
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let output = Command::new("ar")
            .arg("crs")
            .arg(&archive)
            .arg(&object)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        archive
    }

    #[test]
    fn storage_failure_real_linker_efbig_and_undefined_symbols() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() { println(42); }");
        let limited_bin = linker_limit(&f);
        let runtime = runtime(&f);
        let empty = incomplete_runtime(&f);
        for undefined in [false, true] {
            for command in ["build", "run"] {
                for project in [false, true] {
                    for format in ["human", "ndjson"] {
                        let mut process = f.command(command, project, format);
                        process
                            .arg("--runtime-lib")
                            .arg(if undefined { &empty } else { &runtime });
                        if !undefined {
                            let old_path = std::env::var_os("PATH").unwrap();
                            let paths = std::iter::once(limited_bin.clone())
                                .chain(std::env::split_paths(&old_path));
                            process.env("PATH", std::env::join_paths(paths).unwrap());
                        }
                        let output = process.output().unwrap();
                        let text = diagnostics(&output, format);
                        assert_eq!(text.matches("E0700").count(), 1, "{text}");
                        assert_eq!(text.contains("runtime ABI symbols"), undefined, "{text}");
                        if !undefined {
                            assert!(text.contains("EFBIG"), "{text}");
                            assert!(
                                text.contains(if command == "build" {
                                    "output with spaces"
                                } else {
                                    "program"
                                }),
                                "{text}"
                            );
                        }
                        f.clean();
                    }
                }
            }
        }
    }

    #[test]
    fn storage_failure_ndjson_run_success_stream_and_exit() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() { println(42); }");
        for project in [false, true] {
            let output = f
                .command("run", project, "ndjson")
                .arg("--runtime-lib")
                .arg(runtime(&f))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let events: Vec<Value> = stdout
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(events.last().unwrap()["data"]["exit_code"], 0);
            assert!(
                String::from_utf8(output.stderr)
                    .unwrap()
                    .lines()
                    .any(|line| line == "42")
            );
            f.clean();
        }
    }
    #[test]
    fn storage_failure_ndjson_run_child_failure_status() {
        let f = Fixture::new();
        f.write(
            "main.wi",
            "fn main() { panic(\"expected child failure\"); }",
        );
        let output = f
            .command("run", false, "ndjson")
            .arg("--runtime-lib")
            .arg(runtime(&f))
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let events: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            events.last().unwrap()["data"]["exit_code"],
            output.status.code().unwrap()
        );
        assert_eq!(events.last().unwrap()["code"], "WT2002");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("expected child failure")
        );
        f.clean();
    }
    #[test]
    fn storage_failure_linker_spawn_error_is_structured() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() {}");
        let archive = runtime(&f);
        for command in ["build", "run"] {
            for format in ["human", "ndjson"] {
                let output = f
                    .command(command, false, format)
                    .arg("--runtime-lib")
                    .arg(&archive)
                    .env("PATH", f.root.join("no-linker"))
                    .output()
                    .unwrap();
                let text = diagnostics(&output, format);
                assert_eq!(text.matches("E0700").count(), 1, "{text}");
                assert!(text.contains("failed to run linker"), "{text}");
                assert!(!text.contains("runtime ABI"), "{text}");
                assert!(!f.root.join("output with spaces.o").exists());
                f.clean();
            }
        }
    }
    #[test]
    fn storage_failure_errno_named_output_directories_do_not_claim_io_causes() {
        let f = Fixture::new();
        f.write("main.wi", "fn main() {}");
        let archive = runtime(&f);
        for name in ["enospc-app", "EFBIG", "Permission denied"] {
            fs::create_dir(f.root.join(name)).unwrap();
            for project in [false, true] {
                for format in ["human", "ndjson"] {
                    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                        .current_dir(&f.root)
                        .args([
                            "build",
                            if project { "." } else { "src/main.wi" },
                            "-o",
                            name,
                            "--format",
                            format,
                            "--runtime-lib",
                        ])
                        .arg(&archive)
                        .env("TMPDIR", f.root.join("scratch"))
                        .output()
                        .unwrap();
                    let text = diagnostics(&output, format);
                    assert_eq!(text.matches("E0700").count(), 1, "{text}");
                    assert!(
                        !text.contains("while producing") && !text.contains("runtime ABI"),
                        "{text}"
                    );
                    assert!(
                        String::from_utf8_lossy(&output.stderr).contains("Is a directory"),
                        "{output:?}"
                    );
                    assert!(f.root.join(name).is_dir());
                    assert!(!f.root.join(format!("{name}.o")).exists());
                    f.clean();
                }
            }
        }
    }
}
