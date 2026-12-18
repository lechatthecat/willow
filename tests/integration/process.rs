//! Deadline and process-tree ownership for integration fixtures.
use command_group::{CommandGroup, GroupChild};
use std::io::{self, Read, Write};
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct ProcessTree {
    child: GroupChild,
    cleaned: bool,
}

impl ProcessTree {
    fn terminate(&mut self) -> io::Result<()> {
        match self.child.kill() {
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(3) => Ok(()), // ESRCH: group gone
            // Darwin reports EPERM for killpg on a group whose remaining
            // members are all zombies; nothing is left to signal.
            #[cfg(target_os = "macos")]
            Err(error) if error.raw_os_error() == Some(1) => Ok(()),
            result => result,
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = self.terminate();
            let _ = self.child.inner().wait();
        }
    }
}

enum Control {
    Deadline(Instant),
    Terminate,
}

struct Outcome {
    status: ExitStatus,
    timed_out: bool,
    diagnostic: String,
}

/// The watchdog owns the process tree from spawn until reaping, including when
/// a fixture is blocked on its own pipe I/O and has not called wait yet.
pub(crate) struct TestChild {
    pub(crate) stdin: Option<ChildStdin>,
    pub(crate) stdout: Option<ChildStdout>,
    pub(crate) stderr: Option<ChildStderr>,
    control: Sender<Control>,
    watchdog: Option<JoinHandle<io::Result<Outcome>>>,
    outcome: Option<Outcome>,
    started: Instant,
}

impl TestChild {
    fn finish(&mut self) -> io::Result<&Outcome> {
        if self.outcome.is_none() {
            self.outcome = Some(
                self.watchdog
                    .take()
                    .expect("watchdog consumed")
                    .join()
                    .expect("process watchdog panicked")?,
            );
        }
        Ok(self.outcome.as_ref().expect("completed outcome"))
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.outcome.is_some() || self.watchdog.as_ref().is_some_and(|w| w.is_finished()) {
            return Ok(Some(self.finish()?.status));
        }
        Ok(None)
    }

    pub(crate) fn kill(&mut self) -> io::Result<()> {
        // A disconnected receiver has already terminated/reaped the tree.
        let _ = self.control.send(Control::Terminate);
        Ok(())
    }

    fn capture(&mut self) -> io::Result<(Output, bool)> {
        fn reader(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<io::Result<Vec<u8>>> {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = pipe {
                    pipe.read_to_end(&mut bytes)?;
                }
                Ok(bytes)
            })
        }
        // Closing piped stdin matches Child::wait_with_output. Custom fixtures
        // can take/write it before collecting output.
        drop(self.stdin.take());
        let stdout = reader(self.stdout.take());
        let stderr = reader(self.stderr.take());
        let outcome = self.finish()?;
        let mut output = Output {
            status: outcome.status,
            stdout: stdout.join().expect("stdout reader panicked")?,
            stderr: stderr.join().expect("stderr reader panicked")?,
        };
        if outcome.timed_out {
            output
                .stderr
                .extend_from_slice(outcome.diagnostic.as_bytes());
        }
        Ok((output, outcome.timed_out))
    }

    pub(crate) fn wait_with_output(mut self) -> io::Result<Output> {
        let (output, timed_out) = self.capture()?;
        // Timeout must never satisfy an assertion expecting compiler rejection
        // or a nonzero exit from the generated program.
        assert!(
            !timed_out,
            "subprocess deadline exceeded\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        if let Some(watchdog) = self.watchdog.take() {
            let _ = self.control.send(Control::Terminate);
            // Also covers unwinding before any output/wait operation.
            let _ = watchdog.join();
        }
    }
}

pub(crate) trait TestCommand {
    /// Preserve explicitly configured stdio, environment and working directory.
    fn test_spawn(&mut self) -> io::Result<TestChild>;
    fn test_spawn_timeout(&mut self, timeout: Duration) -> io::Result<TestChild>;
    fn test_output(&mut self) -> io::Result<Output>;
    fn test_status(&mut self) -> io::Result<ExitStatus>;
    fn test_output_timeout(&mut self, timeout: Duration) -> io::Result<Output>;
    fn test_compile_output(&mut self, timeout: Duration) -> io::Result<Output>;
}

fn phase(command: &Command) -> &'static str {
    let executable = std::path::Path::new(command.get_program())
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if [
        "willow", "rustc", "cargo", "cc", "c++", "gcc", "g++", "clang", "clang++", "cl", "link",
        "ld", "lld",
    ]
    .contains(&executable)
    {
        "compile"
    } else {
        "run"
    }
}

fn default_timeout(command: &Command) -> Duration {
    Duration::from_secs(if phase(command) == "compile" {
        600
    } else {
        120
    })
}

impl TestCommand for Command {
    fn test_spawn(&mut self) -> io::Result<TestChild> {
        self.test_spawn_timeout(default_timeout(self))
    }

    fn test_spawn_timeout(&mut self, timeout: Duration) -> io::Result<TestChild> {
        spawn(self, phase(self), timeout)
    }

    fn test_output(&mut self) -> io::Result<Output> {
        self.test_output_timeout(default_timeout(self))
    }

    fn test_status(&mut self) -> io::Result<ExitStatus> {
        let output = self.test_output()?;
        // Preserve status() callers' inherited diagnostics, after bounded capture.
        io::stdout().write_all(&output.stdout)?;
        io::stderr().write_all(&output.stderr)?;
        Ok(output.status)
    }

    fn test_output_timeout(&mut self, timeout: Duration) -> io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .test_spawn_timeout(timeout)?
            .wait_with_output()
    }
    fn test_compile_output(&mut self, timeout: Duration) -> io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        spawn(self, "compile", timeout)?.wait_with_output()
    }
}

fn spawn(command: &mut Command, phase: &'static str, timeout: Duration) -> io::Result<TestChild> {
    let test = std::env::var("NEXTEST_TEST_NAME")
        .ok()
        .or_else(|| std::thread::current().name().map(str::to_owned))
        .unwrap_or_else(|| "unnamed fixture".into());
    let started = Instant::now();
    let trace = std::env::var_os("WILLOW_TEST_TIMINGS").is_some();
    if trace {
        eprintln!(
            "PHASE_START test={test} phase={phase} command={:?} args={:?}",
            command.get_program(),
            command.get_args().collect::<Vec<_>>()
        );
    }
    // Windows assigns the suspended child to its job before it can execute.
    let mut group = command.group();
    #[cfg(windows)]
    group.kill_on_drop(true);
    let mut tree = ProcessTree {
        child: group.spawn()?,
        cleaned: false,
    };
    let stdin = tree.child.inner().stdin.take();
    let stdout = tree.child.inner().stdout.take();
    let stderr = tree.child.inner().stderr.take();
    let (control, requests) = mpsc::channel();
    // If thread creation fails, the captured ProcessTree is dropped and reaped.
    let watchdog = std::thread::Builder::new()
        .name("fixture-process-watchdog".into())
        .spawn(move || supervise(tree, requests, started, timeout, phase, &test, trace))?;
    Ok(TestChild {
        stdin,
        stdout,
        stderr,
        control,
        watchdog: Some(watchdog),
        outcome: None,
        started,
    })
}

fn supervise(
    mut tree: ProcessTree,
    requests: Receiver<Control>,
    started: Instant,
    timeout: Duration,
    phase: &str,
    test: &str,
    trace: bool,
) -> io::Result<Outcome> {
    let mut deadline = started + timeout;
    let (status, timed_out) = loop {
        // Use only std::Child's status cache; GroupChild's waitpid cache is separate.
        if let Some(status) = tree.child.inner().try_wait()? {
            break (status, false);
        }
        if Instant::now() >= deadline {
            tree.terminate()?;
            break (tree.child.inner().wait()?, true);
        }
        match requests.recv_timeout(
            Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())),
        ) {
            Ok(Control::Deadline(next)) => deadline = next,
            Ok(Control::Terminate) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                tree.terminate()?;
                break (tree.child.inner().wait()?, false);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    };
    // Even successful roots can leave descendants holding the output pipes.
    tree.terminate()?;
    tree.cleaned = true;
    let diagnostic = format!(
        "PHASE_END test={test} phase={phase} elapsed_ms={} status={status} timed_out={timed_out} deadline_ms={}\n",
        started.elapsed().as_millis(),
        deadline.saturating_duration_since(started).as_millis()
    );
    if trace || timed_out {
        eprint!("{diagnostic}");
    }
    Ok(Outcome {
        status,
        timed_out,
        diagnostic,
    })
}

pub(crate) fn wait_with_timeout(mut child: TestChild, timeout: Duration) -> (Output, bool) {
    let _ = child
        .control
        .send(Control::Deadline(child.started + timeout));
    child.capture().expect("capture bounded process")
}

#[cfg(test)]
mod tests {
    /// Test binaries mount this module at different paths (`support::process`
    /// or `process`), so a self-spawned fixture filter follows the actual one.
    fn fixture_name(test: &str) -> String {
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, rest)| rest);
        format!("{module}::{test}")
    }
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    #[allow(
        clippy::zombie_processes,
        reason = "the parent-exit fixture deliberately leaves a descendant for the supervisor to terminate"
    )]
    fn process_tree_fixture() {
        let Ok(address) = std::env::var("WILLOW_PROCESS_TREE_FIXTURE") else {
            return;
        };
        let mut connection = TcpStream::connect(address).unwrap();
        let leaf = std::env::var_os("WILLOW_PROCESS_TREE_LEAF").is_some();
        connection
            .write_all(if leaf { b"L" } else { b"P" })
            .unwrap();
        if !leaf {
            // Deliberately inherit the parent's group/job and both output pipes.
            let mut descendant = Command::new(std::env::current_exe().unwrap())
                .args([
                    fixture_name("process_tree_fixture").as_str(),
                    "--exact",
                    "--nocapture",
                ])
                .env("WILLOW_PROCESS_TREE_LEAF", "1")
                .spawn()
                .unwrap();
            let mut ack = [0];
            connection.read_exact(&mut ack).unwrap();
            assert_eq!(ack, *b"A");
            if std::env::var_os("WILLOW_PROCESS_TREE_EXIT").is_some() {
                return;
            }
            descendant.wait().unwrap();
        } else {
            println!("descendant stdout diagnostic");
            eprintln!("descendant stderr diagnostic");
            connection.write_all(b"R").unwrap();
            if std::env::var_os("WILLOW_PROCESS_TREE_FULL_PIPE").is_some() {
                std::io::stdout()
                    .write_all(&vec![b'x'; 1024 * 1024])
                    .unwrap();
            }
            loop {
                std::thread::park();
            }
        }
    }

    fn exercise(
        phase: &'static str,
        parent_exits: bool,
        wait_on_pipe: bool,
        drop_owner: bool,
        assert_failure: bool,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                fixture_name("process_tree_fixture").as_str(),
                "--exact",
                "--nocapture",
            ])
            .env("WILLOW_PROCESS_TREE_FIXTURE", address.to_string());
        if parent_exits {
            command.env("WILLOW_PROCESS_TREE_EXIT", "1");
        }
        if wait_on_pipe {
            command.env("WILLOW_PROCESS_TREE_FULL_PIPE", "1");
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn(&mut command, phase, Duration::from_secs(30)).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let accept = std::thread::spawn(move || {
            for _ in 0..2 {
                sender.send(listener.accept().unwrap().0).unwrap();
            }
        });
        let mut sockets = Vec::new();
        let mut parent = None;
        for _ in 0..2 {
            let mut socket = receiver
                .recv_timeout(Duration::from_secs(30))
                .expect("fixture connection");
            socket
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut marker = [0];
            socket.read_exact(&mut marker).unwrap();
            if marker == *b"L" {
                socket.read_exact(&mut marker).unwrap();
                assert_eq!(marker, *b"R");
            } else {
                assert_eq!(marker, *b"P");
                parent = Some(sockets.len());
            }
            sockets.push(socket);
        }
        accept.join().unwrap();
        sockets[parent.unwrap()].write_all(b"A").unwrap();
        // Both processes and output acknowledged; only the deadline itself is
        // timed. Socket EOF witnesses termination, never a sleep-then-assert.
        child.started = Instant::now();
        let started = child.started;
        let _ = child
            .control
            .send(Control::Deadline(started + Duration::from_millis(100)));
        if drop_owner {
            drop(child);
        } else if assert_failure {
            let panic =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| child.wait_with_output()))
                    .unwrap_err();
            let diagnostic = panic.downcast_ref::<String>().unwrap();
            for fragment in [
                "subprocess deadline exceeded",
                "phase=run",
                "timed_out=true",
                "descendant stdout diagnostic",
                "descendant stderr diagnostic",
            ] {
                assert!(diagnostic.contains(fragment), "{diagnostic}");
            }
        } else {
            if wait_on_pipe {
                // No wait/capture call: the watchdog must close a descendant's
                // socket even while its stdout is full and nobody drains it.
                let mut marker = [0];
                let ended = sockets[parent.unwrap()].read(&mut marker);
                assert!(
                    matches!(ended, Ok(0))
                        || ended.is_err_and(|e| e.kind() == io::ErrorKind::ConnectionReset)
                );
            }
            let (output, timeout) = wait_with_timeout(child, Duration::from_millis(100));
            assert_eq!(timeout, !parent_exits);
            if timeout {
                assert!(started.elapsed() >= Duration::from_millis(100));
                assert!(!output.status.success());
                let diagnostic = String::from_utf8_lossy(&output.stderr);
                assert!(
                    diagnostic.contains(&format!("phase={phase}")),
                    "{diagnostic}"
                );
                assert!(diagnostic.contains(&format!("test={}", fixture_name(""))));
                assert!(diagnostic.contains("timed_out=true"));
            } else {
                assert!(output.status.success());
            }
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("descendant stdout diagnostic")
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("descendant stderr diagnostic")
            );
        }
        for mut socket in sockets {
            let mut byte = [0];
            match socket.read(&mut byte) {
                Ok(0) => (),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => (),
                result => panic!("descendant still holds readiness socket: {result:?}"),
            }
        }
    }

    #[test]
    fn compile_deadline_reaps_parent_and_descendant() {
        exercise("compile", false, false, false, false);
    }
    #[test]
    fn run_deadline_reaps_parent_and_descendant() {
        exercise("run", false, false, false, false);
    }
    #[test]
    fn successful_parent_cannot_leak_a_pipe_holding_descendant() {
        exercise("run", true, false, false, false);
    }
    #[test]
    fn deadline_owns_full_pipe_before_wait() {
        exercise("run", false, true, false, false);
    }

    #[test]
    fn dropping_unwaited_child_reaps_tree() {
        exercise("run", false, false, true, false);
    }

    #[test]
    fn stdio_fixture() {
        if std::env::var_os("WILLOW_STDIO_FIXTURE").is_none() {
            return;
        }
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).unwrap();
        println!("input={input}");
        println!("cwd={}", std::env::current_dir().unwrap().display());
        eprintln!("fixture stderr");
    }

    #[test]
    fn custom_stdin_environment_and_working_directory_survive() {
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                fixture_name("stdio_fixture").as_str(),
                "--nocapture",
            ])
            .env("WILLOW_STDIO_FIXTURE", "1")
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .test_spawn_timeout(Duration::from_secs(30))
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"custom stdin")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("input=custom stdin"), "{stdout}");
        // Compare canonical forms: on Windows `canonicalize` yields a `\\?\`
        // verbatim path while the child reports the plain spelling.
        let child_cwd = stdout
            .lines()
            .find_map(|line| line.strip_prefix("cwd="))
            .unwrap_or_else(|| panic!("no cwd line: {stdout}"));
        assert_eq!(
            std::path::Path::new(child_cwd.trim_end())
                .canonicalize()
                .unwrap(),
            cwd,
            "{stdout}"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("fixture stderr"));
    }
    #[test]
    fn deadline_cannot_pass_an_expected_program_failure() {
        exercise("run", false, false, false, true);
    }
}
