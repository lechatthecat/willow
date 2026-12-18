use super::error::{FailureKind::Infrastructure, VerificationResult};
use super::service::{Scope, Transport};
use std::time::{Duration, Instant};
#[cfg(test)]
use std::{process::Command, sync::mpsc::sync_channel};

pub(super) const VERSION_REQUEST: &str = "(get-info :version)\n";
pub(super) fn validate_version(version: &str) -> VerificationResult<()> {
    if version.trim() != format!("(:version \"{VERSION}\")") {
        return Err(Infrastructure.error(format!(
            "requires Z3 {VERSION}; received {}",
            version.trim()
        )));
    }
    Ok(())
}

pub(super) const RESET: &str = "(reset)\n";
pub(super) const FRAME: &str = "(echo \"willow-end\")\n";
pub(super) const LIMIT: usize = 64 * 1024 * 1024;

// Each receipt includes reset + settings. In a complete session the first
// reset is replaced by exactly one version request. Framing is transport only.
pub(super) fn session_bytes(charges: usize) -> usize {
    charges.saturating_add(VERSION_REQUEST.len() - RESET.len())
}

pub(super) fn exceeds_limit(charges: usize) -> bool {
    session_bytes(charges) > LIMIT
}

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
    io: Transport,
    generated: usize,
    frames: usize,
    exchange_time: Duration,
    rejected: usize,
    logical: usize,
    reserved: usize,
    transcript: String,
    exported: usize,
    deadline: Instant,
    timeout: Duration,
    poisoned: bool,
    has_proof: bool,
}
impl Drop for Solver {
    fn drop(&mut self) {
        crate::query_stats::query_cache(|| {
            serde_json::json!({"solver_input":{
                "generated_bytes": self.generated,
                "transmitted_bytes": self.io.sent,
                "framing_bytes": self.frames,
                "exchange_us":self.exchange_time.as_micros(),
                "rejected_bytes": self.rejected,
                "transcript_bytes": self.transcript.len() + self.exported,
                "reserved_bytes": self.reserved,
                "charged_bytes": self.logical,
            }})
            .to_string()
        });
    }
}
impl Solver {
    pub fn start(o: &super::Options) -> VerificationResult<Self> {
        if let Some(scope) = Scope::current() {
            scope.invoked();
        }
        if !super::valid_budget(o) {
            return Err(Infrastructure.error("invalid verification timeout/resource budget"));
        }
        let io = Transport::open(o);
        crate::query_stats::query_cache(|| {
            serde_json::json!({"solver_launch":{"opened":io.is_ok()}}).to_string()
        });
        Self::connect(io?, o.timeout_ms)
    }
    pub fn healthy(&self) -> bool {
        !self.poisoned
    }
    #[cfg(test)]
    pub fn new(path: &std::path::Path, timeout_ms: u64) -> VerificationResult<Self> {
        Self::start(&super::Options {
            solver: path.into(),
            timeout_ms,
            ..Default::default()
        })
    }
    #[cfg(test)]
    fn from_command(command: Command, timeout_ms: u64) -> VerificationResult<Self> {
        Self::connect(Transport::test(command)?, timeout_ms)
    }
    fn connect(io: Transport, timeout_ms: u64) -> VerificationResult<Self> {
        let mut s = Self::session(io, timeout_ms);
        let version = s.exchange(VERSION_REQUEST)?;
        validate_version(&version)?;
        s.exchange(&Self::settings(timeout_ms))?;
        Ok(s)
    }

    fn session(io: Transport, timeout_ms: u64) -> Self {
        Self {
            io,
            generated: 0,
            frames: 0,
            exchange_time: Duration::ZERO,
            rejected: 0,
            logical: 0,
            reserved: 0,
            transcript: String::new(),
            exported: 0,
            deadline: Instant::now() + Duration::from_secs(60),
            timeout: Duration::from_millis(timeout_ms.max(1)),
            poisoned: false,
            has_proof: false,
        }
    }

    fn settings(timeout_ms: u64) -> String {
        format!(
            "(set-option :print-success false)\n(set-option :produce-models true)\n(set-option :memory_max_size 512)\n(set-option :smt.random_seed 0)\n(set-option :sat.random_seed 0)\n(set-option :timeout {timeout_ms})\n"
        )
    }

    pub(super) fn transcript_len(&self) -> usize {
        self.transcript.len()
    }

    pub fn take_transcript(&mut self) -> String {
        self.exported += self.transcript.len();
        std::mem::take(&mut self.transcript)
    }

    pub fn reserve(&mut self, bytes: usize) {
        debug_assert!(!self.has_proof);
        self.reserved = bytes;
        self.poisoned |= exceeds_limit(bytes);
        self.logical = self.logical.saturating_add(bytes);
    }

    pub fn position(&self) -> usize {
        if self.has_proof {
            self.logical
        } else {
            self.reserved + VERSION_REQUEST.len() - RESET.len()
        }
    }

    pub(super) fn charge(&mut self, bytes: usize) -> VerificationResult<()> {
        self.logical = self.logical.saturating_add(bytes);
        if self.logical > LIMIT {
            self.rejected = self.rejected.saturating_add(bytes);
            self.poisoned = true;
            return Err(Infrastructure.error("SMT byte budget exceeded"));
        }
        Ok(())
    }

    pub fn cached_obligations(&mut self, start: usize, cost: usize) -> VerificationResult<()> {
        // An invocation-local hit still consumes the original proof budget.
        self.charge(cost.saturating_sub(self.logical - start))
    }

    pub fn available(&self) -> VerificationResult<()> {
        if self.poisoned {
            return Err(Infrastructure.error("solver session is invalid after an earlier error"));
        }
        Ok(())
    }

    /// Keep the checked process, transcript limit and deadline. Z3's learned
    /// state and declaration order can change which satisfying model is shown.
    /// Each fresh proof starts with just its own inputs.
    pub fn begin_proof(
        &mut self,
        options: &super::Options,
        context: &str,
    ) -> VerificationResult<()> {
        let mut commands = String::new();
        if self.has_proof {
            commands.push_str(RESET);
            commands.push_str(&Self::settings(options.timeout_ms));
        }
        self.has_proof = true;
        commands += &format!(
            "(set-option :rlimit {})\n{}",
            options.resource_limit,
            super::PRELUDE
        );
        commands += context;
        self.exchange(&commands)?;
        Ok(())
    }
    pub fn exchange(&mut self, command: &str) -> VerificationResult<String> {
        self.generated += command.len();
        self.available()?;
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
        self.charge(command.len())?;
        self.transcript.push_str(command);
        let deadline = self
            .deadline
            .min(Instant::now() + self.timeout + Duration::from_secs(1));
        let io = &mut self.io;
        self.frames += FRAME.len();
        let start = (*crate::diagnostic_settings::QUERY_CACHE_STATS).then(Instant::now);
        let result = io.exchange(command, FRAME, deadline);
        if let Some(start) = start {
            self.exchange_time += start.elapsed();
        }
        result
    }
    fn assertion(formula: &str) -> String {
        format!("(push 1)\n(assert {formula})\n(check-sat)\n")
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
        let answer = self.exchange(&Self::assertion(formula))?;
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
        let wrong = fake("print('(:version \"0.0\")'); print('willow-end')", 10)
            .err()
            .expect("wrong version");
        assert_eq!(
            wrong.message,
            format!("requires Z3 {VERSION}; received (:version \"0.0\")")
        );
        let eof = fake("pass", 10).err().expect("closed stream");
        assert_eq!(eof.message, "solver timeout or unexpected EOF");
        let script = "import sys\nfor line in sys.stdin:\n if 'get-info' in line: print('(:version \"4.15.4\")')\n elif 'check-sat' in line: print('banana')\n elif 'echo' in line: print('willow-end')\n";
        let mut s = fake(script, 100).unwrap();
        let err = s.query("true", &[]).unwrap_err();
        assert_eq!(err.kind.code(), crate::diagnostics::ErrorCode::E2632);
        assert_eq!(err.message, "malformed solver status: banana");
        assert!(s.poisoned);
    }
    #[test]
    fn verification_solver_byte_limit_includes_failed_attempts() {
        let mut solver = Solver::new(&super::super::tests::options().solver, 5000).unwrap();
        let first = solver.transcript.len();
        let command = "(check-sat)\n";
        solver.reserve(LIMIT - first - command.len());
        solver.exchange(command).unwrap();
        assert_eq!(solver.logical, LIMIT);
        assert_eq!(solver.transcript.len(), first + command.len());
        let before = solver.io.sent;
        assert_eq!(before, solver.generated + solver.frames);
        assert_eq!(
            solver.exchange("\n").unwrap_err().message,
            "SMT byte budget exceeded"
        );
        assert_eq!(solver.generated, solver.transcript.len() + 1);
        assert_eq!(solver.io.sent, before);
        assert!(solver.poisoned);
        assert!(!exceeds_limit(LIMIT - VERSION_REQUEST.len() + RESET.len()));
        assert!(exceeds_limit(
            LIMIT - VERSION_REQUEST.len() + RESET.len() + 1
        ));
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
            assert!(s.io.running());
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
