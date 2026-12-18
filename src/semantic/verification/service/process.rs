//! Piped process owned by the invoking client. The verifier alone interprets replies.
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

#[cfg(test)]
type Tap = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;
#[cfg(test)]
thread_local! {pub(super) static TAP:RefCell<Option<Tap>>=const{RefCell::new(None)};}
pub(super) struct Process {
    child: Child,
    input: SyncSender<Vec<u8>>,
    written: Receiver<std::io::Result<()>>,
    opening: bool,
    pub sent: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    output: Receiver<VerificationResult<String>>,
    deadline: Instant,
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Process {
    pub(super) fn start(o: &Options) -> VerificationResult<Self> {
        let mut command = Command::new(&o.solver);
        command.args(["-in", "-smt2"]);
        Self::spawn(command)
    }
    pub(super) fn spawn(mut command: Command) -> VerificationResult<Self> {
        let deadline = Instant::now() + Duration::from_secs(60);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(all(test, target_os = "linux"))]
        if let Some(action) = BEFORE_EXEC.take() {
            action();
        }
        let mut child = command.spawn().map_err(|e| {
            Infrastructure.error(format!(
                "cannot start pinned Z3 {}: {e}",
                super::super::solver::VERSION
            ))
        })?;
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| Infrastructure.error("solver stdin unavailable"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| Infrastructure.error("solver stdout unavailable"))?;
        let (commands, requests) = sync_channel::<Vec<u8>>(1);
        let (sent, written) = sync_channel(1);
        let bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = bytes.clone();
        #[cfg(test)]
        let tap = TAP.with_borrow(Clone::clone);
        std::thread::spawn(move || {
            while let Ok(command) = requests.recv() {
                // Include partial writes even when the solver exits early.
                let result = (|| {
                    let mut remaining = command.as_slice();
                    while !remaining.is_empty() {
                        match input.write(remaining) {
                            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                            Ok(n) => {
                                #[cfg(test)]
                                if let Some(log) = &tap {
                                    log.lock().unwrap().extend_from_slice(&remaining[..n]);
                                }
                                counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                                remaining = &remaining[n..];
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                    }
                    input.flush()
                })();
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

        Ok(Self {
            child,
            input: commands,
            written,
            opening: true,
            sent: bytes,
            output: rx,
            deadline,
        })
    }
    fn receive<T>(&self, rx: &Receiver<T>, end: Instant) -> Option<T> {
        rx.recv_timeout(end.checked_duration_since(Instant::now())?)
            .ok()
    }
    pub(super) fn exchange(
        &mut self,
        command: Vec<u8>,
        last: bool,
        deadline: Instant,
    ) -> VerificationResult<String> {
        let deadline = self.deadline.min(deadline);
        if Instant::now() >= deadline {
            return Err(Infrastructure.error("solver input timeout"));
        }
        self.input
            .try_send(command)
            .map_err(|_| Infrastructure.error("solver input unavailable"))?;
        let opening = std::mem::take(&mut self.opening);
        let written = self
            .receive(&self.written, deadline)
            .ok_or_else(|| Infrastructure.error("solver input timeout"))?;
        if !last && written.is_ok() {
            return Ok(String::new());
        }
        // A child can emit its banner and exit before reading the version
        // request. Drain that frame on EPIPE so the diagnostic is independent
        // of pipe scheduling. No failed write may supply a successful reply.
        if let Err(e) = &written {
            if e.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(Infrastructure.error(format!("solver input error: {e}")));
            }
            if !opening {
                return Err(Infrastructure.error("solver timeout or unexpected EOF"));
            }
        }
        let mut text = String::new();
        loop {
            let line = self
                .receive(&self.output, deadline)
                .ok_or_else(|| Infrastructure.error("solver timeout or unexpected EOF"))??;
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
        if written.is_err() {
            super::super::solver::validate_version(&text)?;
            return Err(Infrastructure.error("solver timeout or unexpected EOF"));
        }
        Ok(text)
    }

    #[cfg(test)]
    pub(super) fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

#[cfg(target_os = "linux")]
#[test]
fn solver_service_reaps_child_and_rejects_expired_or_disconnected_publication() {
    use std::net::{TcpListener, TcpStream};
    for disconnect in [false, true] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let owner = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        let mut command = Command::new("python3");
        command.args(["-u", "-c", "import sys; print('ready'); sys.stdin.read()"]);
        let mut process = Process::spawn(command).unwrap();
        let pid = process.child.id() as i32;
        // The signal establishes a live child with its pipes still open.
        assert_eq!(
            process
                .receive(&process.output, end)
                .unwrap()
                .unwrap()
                .trim(),
            "ready"
        );
        let receipt = Scope::begin().scope.receipt();
        assert!(receipt.confirm(&peer, end).unwrap());
        if disconnect {
            owner.shutdown(std::net::Shutdown::Both).unwrap();
            assert!(!receipt.confirm(&peer, end).unwrap());
        } else {
            process.deadline = Instant::now();
            assert!(!receipt.confirm(&peer, process.deadline).unwrap());
            assert!(process.exchange(b"probe\n".to_vec(), true, end).is_err());
        }
        drop(process);
        // SAFETY: check only this test's exact child. No status is requested.
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
