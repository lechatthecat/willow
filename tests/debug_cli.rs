#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Temporary executable ownership through the real CLI, compiler and child.
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{atomic::AtomicU64, atomic::Ordering, mpsc},
    time::Duration,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new(source: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = loop {
            let root = std::env::temp_dir().join(format!(
                "willow-debug-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&root) {
                Ok(()) => break root,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create fixture: {error}"),
            }
        };
        let fixture = Self(fs::canonicalize(root).unwrap());
        fs::create_dir(fixture.0.join("temp")).unwrap();
        fs::write(fixture.0.join("main.wi"), source).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::create_dir(fixture.0.join("tools")).unwrap();
            let adapter = fixture.0.join("tools/gdb");
            // Exercise CLI ownership and debugger status propagation with a
            // deterministic process adapter; real execution control is checked
            // by the native_gdb tests in debug_dwarf.
            fs::write(
                &adapter,
                "#!/bin/sh\nwhile [ \"$1\" != --args ]; do shift; done\nshift\nexec \"$@\"\n",
            )
            .unwrap();
            fs::set_permissions(adapter, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fixture
    }

    fn command(&self, command: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_willow"));
        cmd.arg(command).arg(self.0.join("main.wi"));
        #[cfg(unix)]
        if command == "debug" {
            cmd.args(["--debugger", "gdb"]);
            cmd.env(
                "PATH",
                std::env::join_paths(std::iter::once(self.0.join("tools")).chain(
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
                ))
                .unwrap(),
            );
        }
        // Isolate only the subprocess environment; tests can run concurrently.
        for name in ["TMPDIR", "TMP", "TEMP"] {
            cmd.env(name, self.0.join("temp"));
        }
        cmd.env("WILLOW_WORKERS", "1");
        cmd
    }

    fn assert_clean(&self) {
        let remaining: Vec<_> = fs::read_dir(self.0.join("temp"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(remaining.is_empty(), "leftover artifacts: {remaining:?}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn debug_cli_cleans_success_child_failure_and_compile_failure() {
    for command in ["run"].into_iter().chain(cfg!(unix).then_some("debug")) {
        for (source, code, stdout) in [
            ("fn main() { println(\"ok\"); }", 0, "ok\n"),
            ("fn main() { panic(\"child failure\"); }", 101, ""),
            (
                "fn main() -> Result<void, String> { Err(\"failed\") }",
                1,
                "",
            ),
            ("fn main() { missing_name(); }", 1, ""),
        ] {
            let fixture = Fixture::new(source);
            let output = fixture.command(command).output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(code),
                "{command}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), stdout);
            assert!(!String::from_utf8_lossy(&output.stderr).contains("not yet implemented"));
            fixture.assert_clean();
        }
        // Force failure after code generation, when the object already exists.
        let fixture = Fixture::new("fn main() {}");
        let invalid_runtime = fixture.0.join("invalid-runtime.a");
        fs::write(&invalid_runtime, "not a static library").unwrap();
        let output = fixture
            .command(command)
            .arg("--runtime-lib")
            .arg(&invalid_runtime)
            .output()
            .unwrap();
        assert!(!output.status.success());
        fixture.assert_clean();
    }
}

#[test]
fn debug_cli_concurrent_children_keep_private_executables_until_exit() {
    let fixture = Fixture::new(
        r#"import std::env;
import std::net;
fn main() {
    let stream = net::connect_async(env::var("TEST_ADDRESS").unwrap()).join().unwrap();
    net::write_async(stream, env::program_name() + "\n").join().unwrap();
    let release = net::read_async(stream, 1).join().unwrap();
    if release != "x" { panic("missing release signal"); }
    println("released");
}"#,
    );
    // A planted legacy path must never be overwritten or executed.
    let legacy = fixture.0.join("temp/willow_debug_main");
    fs::write(&legacy, "foreign executable sentinel").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (ready_tx, ready_rx) = mpsc::channel();
    let accepting = std::thread::spawn(move || {
        for _ in 0..2 {
            ready_tx.send(listener.accept().unwrap().0).unwrap();
        }
    });
    let mut children: Vec<_> = (0..2)
        .map(|_| {
            ChildGuard(
                fixture
                    .command(if cfg!(unix) { "debug" } else { "run" })
                    .env("TEST_ADDRESS", address.to_string())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            )
        })
        .collect();
    let mut paths = Vec::new();
    let mut streams = Vec::new();
    for _ in 0..2 {
        // Timeouts are hang guards only. Child readiness and release use TCP.
        let stream = ready_rx.recv_timeout(Duration::from_secs(120)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut path = String::new();
        reader.read_line(&mut path).unwrap();
        paths.push(PathBuf::from(path.trim_end()));
        streams.push(reader.into_inner());
    }
    accepting.join().unwrap();
    assert_ne!(paths[0], paths[1]);
    assert_ne!(paths[0].parent(), paths[1].parent());
    for path in &paths {
        assert!(path.is_file(), "child executable missing: {path:?}");
        let directory = path.parent().unwrap();
        assert_eq!(directory.parent().unwrap(), fixture.0.join("temp"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        #[cfg(windows)]
        assert_eq!(path.extension().unwrap(), "exe");
    }
    // Both children have announced their actual executable and remain blocked
    // on this explicit signal while their distinct directories are inspected.
    for stream in &mut streams {
        stream.write_all(b"x").unwrap();
    }
    for child in &mut children {
        let mut stdout = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut stdout)
            .unwrap();
        assert_eq!(stdout.trim_end(), "released");
        assert!(child.0.wait().unwrap().success());
    }
    for path in paths {
        assert!(!path.parent().unwrap().exists());
    }
    assert_eq!(
        fs::read_to_string(&legacy).unwrap(),
        "foreign executable sentinel"
    );
    fs::remove_file(legacy).unwrap();
    fixture.assert_clean();
}

#[test]
fn debug_cli_help_explains_native_debugging() {
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(["debug", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.contains("interactive native source debugger")
            && help.contains("run --debug executes without a debugger"),
        "{help}"
    );
}
