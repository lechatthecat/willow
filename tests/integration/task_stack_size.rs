//! Fixed-depth native recursion uses the same executable for every budget.
//! Plain main is the inferred async root task; spawn exercises other tasks.
use super::support::*;
use std::ffi::OsStr;
use std::time::Duration;

const KEY: &str = "WILLOW_TASK_STACK_BYTES";

struct Fixture {
    source: String,
    binary: String,
}

impl Fixture {
    fn build(source: &str, release: bool) -> Self {
        let id = unique_test_id();
        let fixture = Self {
            source: temp_path(format!("willow_task_stack_size_{id}.wi")),
            binary: temp_path(format!(
                "willow_task_stack_size_{id}{}",
                std::env::consts::EXE_SUFFIX
            )),
        };
        fs::write(&fixture.source, source).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
        command.args(["build", &fixture.source, "-o", &fixture.binary]);
        // Configuration belongs to the executable, not compiler invocation.
        command.env(KEY, "invalid-build-time-value");
        if release {
            command.arg("--release");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        fixture
    }

    fn run(&self, size: Option<&OsStr>, deep: bool, workers: &str) -> std::process::Output {
        let mut command = Command::new(&self.binary);
        command.env_remove(KEY).env("WILLOW_WORKERS", workers);
        if let Some(size) = size {
            command.env(KEY, size);
        }
        if deep {
            command.arg("deep");
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = shared_child::SharedChild::spawn(&mut command).unwrap();
        std::thread::scope(|scope| {
            use std::io::Read;
            let mut stdout = child.take_stdout().unwrap();
            let mut stderr = child.take_stderr().unwrap();
            let out = scope.spawn(move || {
                let mut bytes = Vec::new();
                stdout.read_to_end(&mut bytes).unwrap();
                bytes
            });
            let err = scope.spawn(move || {
                let mut bytes = Vec::new();
                stderr.read_to_end(&mut bytes).unwrap();
                bytes
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let waiting = &child;
            scope.spawn(move || {
                let _ = tx.send(waiting.wait());
            });
            let status = match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(status) => status.unwrap(),
                Err(error) => {
                    let _ = child.kill();
                    panic!("task stack fixture exceeded hang guard: {error}");
                }
            };
            std::process::Output {
                status,
                stdout: out.join().unwrap(),
                stderr: err.join().unwrap(),
            }
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.source);
        let _ = fs::remove_file(object_path(&self.binary));
        remove_output_artifacts(&self.binary);
    }
}

fn assert_success(output: std::process::Output, expected: &str) {
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
}

#[test]
fn task_stack_size_fixed_depth_main_spawn_debug_release() {
    // 600 outgoing arguments force > one page per native frame even after
    // release optimization. Depth 4096 needs > 8 MiB but < 128 MiB on all
    // supported ABIs; neither timing nor a searched failure boundary is used.
    let params = (0..600).map(|i| format!(", a{i}: i64")).collect::<String>();
    let args = (0..600).map(|i| format!(", a{i}")).collect::<String>();
    let initial = ", 0".repeat(600);
    for release in [false, true] {
        for spawned in [false, true] {
            let call = if spawned {
                "(spawn entry(depth)).join()"
            } else {
                "entry(depth)"
            };
            let source = format!(
                "import std::collections::Array;
                fn dive(n: i64{params}) -> i64 {{
                    if n == 0 {{ return 0; }}
                    return dive(n - 1{args}) + 1;
                }}
                fn entry(depth: i64) -> i64 {{ return dive(depth{initial}); }}
                fn main(args: Array<String>) {{
                    let depth = args.len() == 0 ? 8 : 4096;
                    for i in 0..3 {{ println({call}); }}
                }}"
            );
            let fixture = Fixture::build(&source, release);
            for workers in ["1", "2"] {
                assert_success(fixture.run(None, false, workers), "8\n8\n8\n");
                for size in [
                    None,
                    Some(OsStr::new("1048576")),
                    Some(OsStr::new("8388608")),
                ] {
                    let output = fixture.run(size, true, workers);
                    assert_eq!(
                        output.status.code(),
                        Some(101),
                        "release={release} spawned={spawned} size={size:?}: {output:?}"
                    );
                    assert!(
                        String::from_utf8_lossy(&output.stderr).contains(
                            "task stack overflow while executing synchronous helper dive"
                        ),
                        "{output:?}"
                    );
                }
                assert_success(
                    fixture.run(Some(OsStr::new("134217728")), true, workers),
                    "4096\n4096\n4096\n",
                );
                for size in ["1048576", "1048577", "1073741824"] {
                    assert_success(
                        fixture.run(Some(OsStr::new(size)), false, workers),
                        "8\n8\n8\n",
                    );
                }
            }
        }
    }
}

#[test]
fn task_stack_size_rejects_invalid_before_user_code() {
    let fixture = Fixture::build("fn main() { println(123); }", false);
    let mut invalid: Vec<std::ffi::OsString> = [
        "",
        "0",
        "1048575",
        "1073741825",
        "18446744073709551616",
        "abc",
        "-1048576",
        "+1048576",
        "1048576 ",
        " 1048576",
        "8MiB",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        invalid.push(std::ffi::OsString::from_vec(vec![0xff]));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        invalid.push(std::ffi::OsString::from_wide(&[0xd800]));
    }
    for value in invalid {
        let output = fixture.run(Some(&value), false, "1");
        assert_eq!(output.status.code(), Some(1), "{value:?}: {output:?}");
        assert!(output.stdout.is_empty(), "user code ran: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "Willow runtime configuration error: {}\n",
                willow_abi::settings::TASK_STACK_BYTES_ERROR
            )
        );
    }
    assert_success(fixture.run(None, false, "1"), "123\n");
}

#[test]
fn task_stack_size_documented_example_runs() {
    let fixture = Fixture::build(include_str!("../../example/task_stack_size.wi"), false);
    assert_success(
        fixture.run(Some(OsStr::new("67108864")), false, "2"),
        "256\n256\n",
    );
}
