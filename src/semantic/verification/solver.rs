use super::error::{FailureKind::Infrastructure, VerificationResult};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

pub(super) const VERSION: &str = "4.15.4";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    Sat,
    Unsat,
    Unknown,
}

impl Answer {
    fn parse(response: &str) -> VerificationResult<Self> {
        match response.trim() {
            "sat" => Ok(Self::Sat),
            "unsat" => Ok(Self::Unsat),
            "unknown" => Ok(Self::Unknown),
            other => Err(Infrastructure.error(format!("malformed solver status: {other}"))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sat => "sat",
            Self::Unsat => "unsat",
            Self::Unknown => "unknown",
        }
    }
}

pub(super) struct Solver {
    child: Child,
    input: SyncSender<String>,
    written: Receiver<VerificationResult<()>>,
    output: Receiver<VerificationResult<String>>,
    pub transcript: String,
    deadline: Instant,
    timeout: Duration,
    poisoned: bool,
}
impl Drop for Solver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Solver {
    pub fn new(path: &std::path::Path, timeout_ms: u64) -> VerificationResult<Self> {
        let mut command = Command::new(path);
        command.args(["-in", "-smt2"]);
        Self::from_command(command, timeout_ms)
    }
    fn from_command(mut command: Command, timeout_ms: u64) -> VerificationResult<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Infrastructure.error(format!("cannot start pinned Z3 {VERSION}: {e}")))?;
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| Infrastructure.error("solver stdin unavailable"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| Infrastructure.error("solver stdout unavailable"))?;
        let (commands, requests) = sync_channel::<String>(1);
        let (sent, written) = sync_channel(1);
        std::thread::spawn(move || {
            while let Ok(command) = requests.recv() {
                let result = input
                    .write_all(command.as_bytes())
                    .and_then(|_| input.flush())
                    .map_err(|e| Infrastructure.error(format!("solver input error: {e}")));
                let failed = result.is_err();
                if sent.send(result).is_err() || failed {
                    break;
                }
            }
        });
        let (tx, rx) = sync_channel(64);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                let mut line = String::new();
                // Bound a malformed solver's individual response as well as the
                // aggregate collected by exchange.
                let read = std::io::Read::take(&mut reader, 1_048_576).read_line(&mut line);
                match read {
                    Ok(0) => break,
                    Ok(_) if line.len() < 1_048_576 => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    _ => {
                        let _ = tx.send(Err(
                            Infrastructure.error("invalid or oversized solver output")
                        ));
                        break;
                    }
                }
            }
        });
        let mut s = Self {
            child,
            input: commands,
            written,
            output: rx,
            transcript: String::new(),
            deadline: Instant::now() + Duration::from_secs(60),
            timeout: Duration::from_millis(timeout_ms.max(1)),
            poisoned: false,
        };
        let version = s.exchange("(get-info :version)\n")?;
        if version.trim() != format!("(:version \"{VERSION}\")") {
            return Err(Infrastructure.error(format!(
                "requires Z3 {VERSION}; received {}",
                version.trim()
            )));
        }
        s.exchange(&format!("(set-option :print-success false)\n(set-option :produce-models true)\n(set-option :memory_max_size 512)\n(set-option :smt.random_seed 0)\n(set-option :sat.random_seed 0)\n(set-option :timeout {timeout_ms})\n"))?;
        Ok(s)
    }
    pub fn exchange(&mut self, command: &str) -> VerificationResult<String> {
        if self.poisoned {
            return Err(Infrastructure.error("solver session is invalid after an earlier error"));
        }
        let result = self.exchange_inner(command);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }
    fn exchange_inner(&mut self, command: &str) -> VerificationResult<String> {
        if Instant::now() >= self.deadline {
            return Err(Infrastructure.error("verification budget timeout"));
        }
        if self.transcript.len().saturating_add(command.len()) > 64 * 1024 * 1024 {
            return Err(Infrastructure.error("SMT byte budget exceeded"));
        }
        self.transcript.push_str(command);
        let deadline = self
            .deadline
            .min(Instant::now() + self.timeout + Duration::from_secs(1));
        self.input
            .try_send(format!("{command}(echo \"willow-end\")\n"))
            .map_err(|_| Infrastructure.error("solver input unavailable"))?;
        self.written
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| Infrastructure.error("solver input timeout"))??;
        let mut text = String::new();
        loop {
            let duration = deadline.saturating_duration_since(Instant::now());
            let line = self
                .output
                .recv_timeout(duration)
                .map_err(|_| Infrastructure.error("solver timeout or unexpected EOF"))??;
            if line.trim() == "willow-end" {
                break;
            }
            text.push_str(&line);
            if text.len() > 1_048_576 {
                return Err(Infrastructure.error("oversized solver response"));
            }
        }
        if text.contains("(error") {
            return Err(Infrastructure.error(format!("solver rejected VC: {}", text.trim())));
        }
        Ok(text)
    }
    pub fn query(
        &mut self,
        formula: &str,
        inputs: &[String],
    ) -> VerificationResult<(Answer, Option<String>)> {
        let (answer, model, ()) = self.query_detailed(formula, inputs, |_| Ok(()))?;
        Ok((answer, model))
    }
    pub fn query_detailed<T: Default>(
        &mut self,
        formula: &str,
        inputs: &[String],
        details: impl FnOnce(&mut Self) -> VerificationResult<T>,
    ) -> VerificationResult<(Answer, Option<String>, T)> {
        let answer = self.exchange(&format!("(push 1)\n(assert {formula})\n(check-sat)\n"))?;
        let answer = Answer::parse(&answer).inspect_err(|_| self.poisoned = true)?;
        let model = if answer == Answer::Sat && !inputs.is_empty() {
            Some(
                self.exchange(&format!("(get-value ({}))\n", inputs.join(" ")))?
                    .trim()
                    .into(),
            )
        } else {
            None
        };
        let details = if answer == Answer::Sat {
            details(self)?
        } else {
            T::default()
        };
        self.exchange("(pop 1)\n")?;
        Ok((answer, model, details))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fake(body: &str, timeout: u64) -> VerificationResult<Solver> {
        let mut command = Command::new(if cfg!(windows) { "python" } else { "python3" });
        command.args(["-u", "-c", body]);
        Solver::from_command(command, timeout)
    }
    #[test]
    fn verification_solver_rejects_wrong_version_eof_and_malformed_output() {
        assert!(fake("print('(:version \"0.0\")'); print('willow-end')", 10).is_err());
        assert!(fake("pass", 10).is_err());
        let script = "import sys\nfor line in sys.stdin:\n if 'get-info' in line: print('(:version \"4.15.4\")')\n elif 'check-sat' in line: print('banana')\n elif 'echo' in line: print('willow-end')\n";
        let mut s = fake(script, 100).unwrap();
        let err = s.query("true", &[]).unwrap_err();
        assert_eq!(err.kind.code(), crate::diagnostics::ErrorCode::E2632);
        assert_eq!(err.message, "malformed solver status: banana");
        assert!(s.poisoned);
    }
    #[test]
    fn verification_solver_timeout_is_bounded_and_poisoned() {
        std::thread::scope(|scope| {
            let (completed, completion) = sync_channel(1);
            scope.spawn(move || {
                if matches!(
                    completion.recv_timeout(Duration::from_secs(60)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    eprintln!("solver timeout test hung before query/cleanup completion");
                    std::process::abort();
                }
                // Disconnection means the test is already unwinding on failure.
            });
            // Withhold responses after check-sat, without a delay that can expire.
            // Reading until EOF also lets the fixture exit if the watchdog aborts.
            let script = "import sys\nsilent = False\nfor line in sys.stdin:\n if 'get-info' in line: print('(:version \"4.15.4\")')\n elif 'check-sat' in line: silent = True\n elif 'echo' in line and not silent: print('willow-end')\n";
            let mut s = fake(script, 1).unwrap();
            assert!(
                s.query("true", &[])
                    .unwrap_err()
                    .message
                    .contains("timeout")
            );
            assert!(s.child.try_wait().unwrap().is_none());
            assert!(s.poisoned);
            assert!(
                s.exchange("(check-sat)\n")
                    .unwrap_err()
                    .message
                    .contains("earlier error")
            );
            drop(s);
            completed.send(()).unwrap();
        });
    }
}
