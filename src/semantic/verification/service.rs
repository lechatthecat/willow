//! The verifier owns the protocol and logical charges. A client owns every
//! launch, file handle and artifact destination. Only digests cross that boundary.
use super::{Options, VerificationResult, error::FailureKind::Infrastructure};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    io,
    rc::Rc,
    time::{Duration, Instant},
};
mod artifacts;
mod output;
pub(crate) use output::Outputs;
mod process;
const CHUNK: usize = 64 * 1024;
const COMMAND_LIMIT: usize = super::solver::LIMIT + super::solver::FRAME.len();
const OUTPUT_LIMIT: usize = 512 * 1024 * 1024;
const RPC: Duration = Duration::from_secs(60);
use process::Process;
// The invoking client runs its configured solver. The installation and
// search environment must be stable for the duration of this invocation.
// No executable identity or solver result authorizes a later request.
#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(crate) static BEFORE_EXEC: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(crate) type Key = [u8; 32];
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
enum Dependency {
    Unused,
    Invoked,
    Unavailable,
}
#[derive(Default)]
pub(super) struct Origin {
    pub unit: u32,
    pub fragment: bool,
    pub anchor: Option<super::Span>,
}

// The public directory name hashes the concatenated streams. Also bind
// the split, so moving bytes between files cannot preserve a valid pair.
#[derive(Clone, Copy, Debug, Hash, Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct Destination {
    digest: Key,
    smt_len: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct Receipt {
    dependency: Dependency,
    output: Option<Key>,
    destinations: im::OrdMap<u32, Destination>,
}
impl Receipt {
    pub(crate) fn unavailable() -> Self {
        Self {
            dependency: Dependency::Unavailable,
            output: None,
            destinations: Default::default(),
        }
    }
    pub(crate) fn reusable(&self) -> bool {
        self.dependency == Dependency::Unused
    }
    pub(crate) fn usable(&self) -> bool {
        self.dependency != Dependency::Unavailable
    }
    // Plans compare solver demand and output policy. Only the compiled
    // unit can replace its output contribution during a one-record transfer.
    pub(crate) fn contract(&self) -> Self {
        Self {
            dependency: self.dependency,
            output: self.output,
            destinations: Default::default(),
        }
    }
    pub(crate) fn for_unit(&self, unit: u32) -> Self {
        let mut result = self.contract();
        if let Some(files) = self.destinations.get(&unit) {
            result.destinations.insert(unit, *files);
        }
        result
    }
    pub(crate) fn transferred(&self, unit: u32, next: &Self) -> Option<Self> {
        if self.dependency != Dependency::Unused
            || next.contract() != self.contract()
            || next != &next.for_unit(unit)
            || self.destinations.contains_key(&unit) != next.destinations.contains_key(&unit)
        {
            return None;
        }
        let mut result = self.clone();
        if let Some(files) = next.destinations.get(&unit) {
            result.destinations.insert(unit, *files);
        }
        Some(result)
    }
    // Output evidence is independent of the solver. Share filesystem checks
    // across equal digests, but a failed destination belongs to each producer.
    fn invalid_destinations<'a>(
        &'a self,
        inspect: impl Fn(Destination) -> io::Result<Key> + 'a,
        skip: impl Fn(u32) -> bool + 'a,
    ) -> impl Iterator<Item = u32> + 'a {
        let mut seen = std::collections::HashMap::new();
        self.destinations
            .iter()
            .filter_map(move |(&unit, &digest)| {
                if skip(unit) {
                    return None;
                }
                let invalid = seen.entry(digest).or_insert_with(|| {
                    self.output.is_none() || inspect(digest).ok() != self.output
                });
                invalid.then_some(unit)
            })
    }
    fn output_current(&self, inspect: impl Fn(Destination) -> io::Result<Key>) -> bool {
        self.output.is_none() == self.destinations.is_empty()
            && self
                .invalid_destinations(inspect, |_| false)
                .next()
                .is_none()
    }
    pub(crate) fn current(&self) -> bool {
        if self.destinations.is_empty() {
            self.usable() && self.output.is_none()
        } else {
            self.matches(&Options::default())
        }
    }
    pub(crate) fn confirm(&self, peer: &std::net::TcpStream, end: Instant) -> io::Result<bool> {
        let options = Options::default();
        // Confirmation runs in the invoking compiler. All output bytes
        // share the publication exchange's absolute deadline.
        if self.dependency != Dependency::Unused {
            return Ok(false);
        }
        let limit = Confirmation {
            end,
            peer: peer.try_clone()?,
        };
        // No other reader runs during the challenge. A peek can detect EOF
        // without consuming a byte of the final acknowledgement.
        peer.set_nonblocking(true)?;
        let matched = self.output_current(|target| {
            limit.check()?;
            local_policy(&options, Some(target), Some(end))
        }) && limit.check().is_ok();
        peer.set_nonblocking(false)?;
        Ok(matched)
    }
    pub(super) fn matches(&self, options: &Options) -> bool {
        self.usable() && self.output_current(|target| policy(options, Some(target)))
    }
}

pub(super) struct Confirmation {
    end: Instant,
    peer: std::net::TcpStream,
}
impl Confirmation {
    fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match self.peer.peek(&mut [0]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e),
            Ok(_) => Err(io::Error::other(
                "publication peer closed or out of sequence",
            )),
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Config {
    nonce: u64,
    timeout: u64,
    limit: u64,
    output: bool,
}
impl Config {
    pub(crate) fn client() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let o = Options::default();
        Self {
            nonce: (u64::from(std::process::id()) << 32)
                ^ NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            timeout: o.timeout_ms,
            limit: o.resource_limit,
            output: o.artifacts.is_some(),
        }
    }
}
#[derive(Serialize, Deserialize)]
pub(crate) enum Action {
    Open,
    Part(Part),
    Finish,
    Policy(Option<Destination>),
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
enum Kind {
    Command,
    Smt,
    Json,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Part {
    kind: Kind,
    offset: usize,
    length: usize,
    last: bool,
    micros: u64,
}
struct Transfer {
    id: u64,
    kind: Kind,
    offset: usize,
    deadline: Instant,
}
impl Transfer {
    fn advance(&mut self, id: u64, part: &Part) -> io::Result<bool> {
        let limit = if self.kind == Kind::Command {
            COMMAND_LIMIT
        } else {
            OUTPUT_LIMIT
        };
        if (self.id, self.kind, self.offset) != (id, part.kind, part.offset)
            || part.length > CHUNK
            || (part.length == 0 && !part.last)
            || part.length > limit.saturating_sub(self.offset)
            || self.offset > limit
        {
            return Err(io::Error::other("invalid solver transfer"));
        }
        self.offset += part.length;
        if part.last && self.kind == Kind::Smt {
            self.kind = Kind::Json;
            return Ok(false);
        }
        Ok(part.last)
    }
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Call {
    nonce: u64,
    id: u64,
    sequence: u64,
    action: Action,
}
#[derive(Serialize, Deserialize, Default)]
pub(crate) struct Return {
    nonce: u64,
    id: u64,
    sequence: u64,
    sent: usize,
    key: Option<Key>,
    text: String,
    error: Option<String>,
}
pub(crate) struct Client {
    config: Config,
    sequence: u64,
    options: Options,
    session: Option<(u64, Process)>,
    transfer: Option<Transfer>,
    artifacts: Option<artifacts::Files>,
    chunks: usize,
    payload: usize,
    largest: usize,
}
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn test_client(solver: std::path::PathBuf, reports: std::path::PathBuf) -> Guard {
    let config = Config::client();
    let mut client = Client::new(config);
    client.options.solver = solver;
    client.options.artifacts = Some(reports);
    let receiver = RefCell::new(client);
    Scope::remote(config, move |call, bytes, _| {
        receiver.borrow_mut().serve(call, |buf, _| {
            buf.copy_from_slice(bytes);
            Ok(())
        })
    })
}
impl Drop for Client {
    fn drop(&mut self) {
        if self.chunks > 0 {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"solver_transport":{"chunks":self.chunks,"payload":self.payload,"largest":self.largest}}).to_string()
            });
        }
    }
}
impl Client {
    pub(crate) fn new(config: Config) -> Self {
        Self {
            config,
            sequence: 0,
            options: Options::default(),
            session: None,
            transfer: None,
            artifacts: None,
            chunks: 0,
            payload: 0,
            largest: 0,
        }
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.transfer.as_ref().map(|t| t.deadline)
    }
    pub(crate) fn serve(
        &mut self,
        call: Call,
        read: impl FnOnce(&mut [u8], Instant) -> io::Result<()>,
    ) -> io::Result<Return> {
        self.sequence += 1;
        if call.nonce != self.config.nonce || call.sequence != self.sequence {
            return Err(io::Error::other("invalid solver request"));
        }
        let mut reply = Return {
            nonce: call.nonce,
            id: call.id,
            sequence: self.sequence,
            ..Default::default()
        };
        fn session(client: &mut Client, request: u64) -> io::Result<&mut Process> {
            client
                .session
                .as_mut()
                .filter(|(id, _)| *id == request)
                .map(|(_, p)| p)
                .ok_or_else(|| io::Error::other("missing solver session"))
        }
        if self.transfer.is_some() && !matches!(call.action, Action::Part(_)) {
            return Err(io::Error::other("interrupted solver transfer"));
        }
        match call.action {
            Action::Open if self.session.is_none() => match Process::start(&self.options) {
                Ok(p) => self.session = Some((call.id, p)),
                Err(e) => reply.error = Some(e.message.into_owned()),
            },
            Action::Open => return Err(io::Error::other("overlapping solver launch")),
            Action::Part(part) => {
                let transfer = self.transfer.get_or_insert_with(|| Transfer {
                    id: call.id,
                    kind: if part.kind == Kind::Command {
                        Kind::Command
                    } else {
                        Kind::Smt
                    },
                    offset: 0,
                    deadline: Instant::now() + RPC,
                });
                if part.kind == Kind::Command
                    && self.session.as_ref().is_none_or(|(id, _)| *id != call.id)
                {
                    return Err(io::Error::other("missing solver session"));
                }
                let complete = transfer.advance(call.id, &part)?;
                transfer.deadline = transfer
                    .deadline
                    .min(Instant::now() + Duration::from_micros(part.micros.min(60_000_000)));
                let deadline = transfer.deadline;
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                // The header has no variable payload. Admit the sequence,
                // cumulative size and chunk length before reading raw bytes.
                let mut bytes = vec![0; part.length];
                read(&mut bytes, deadline)?;
                self.chunks += 1;
                self.payload += bytes.len();
                self.largest = self.largest.max(bytes.len());
                if complete {
                    self.transfer = None;
                }
                match part.kind {
                    Kind::Command => {
                        let p = session(self, call.id)?;
                        match p.exchange(bytes, part.last, deadline) {
                            Ok(text) => reply.text = text,
                            Err(e) => reply.error = Some(e.message.into_owned()),
                        }
                        reply.sent = p.sent.load(std::sync::atomic::Ordering::Relaxed);
                    }
                    kind => {
                        let dir =
                            self.options.artifacts.as_ref().ok_or_else(|| {
                                io::Error::other("unexpected verification output")
                            })?;
                        let write = (|| -> io::Result<()> {
                            if self.artifacts.is_none() {
                                self.artifacts = Some(artifacts::Files::new(dir)?);
                            }
                            self.artifacts
                                .as_mut()
                                .expect("started output")
                                .append(kind, &bytes)?;
                            if complete {
                                reply.key = Some(
                                    self.artifacts
                                        .take()
                                        .expect("completed output")
                                        .publish(deadline)?,
                                );
                            }
                            Ok(())
                        })();
                        if let Err(e) = write {
                            reply.error = Some(e.to_string());
                        }
                    }
                }
                if reply.error.is_some() {
                    self.transfer = None;
                    self.artifacts = None;
                }
            }
            Action::Finish => {
                session(self, call.id)?;
                self.session = None;
            }
            Action::Policy(target) => match local_policy(&self.options, target, None) {
                Ok(k) => reply.key = Some(k),
                Err(e) => reply.error = Some(e.to_string()),
            },
        }
        Ok(reply)
    }
}

type RequestFn = dyn Fn(Call, &[u8], Instant) -> io::Result<Return>;
struct Remote {
    config: Config,
    sequence: Cell<u64>,
    call: Box<RequestFn>,
}
impl Remote {
    fn send(&self, id: u64, action: Action) -> io::Result<Return> {
        self.request(id, action, &[], Instant::now() + RPC)
    }
    fn part(
        &self,
        id: u64,
        kind: Kind,
        offset: usize,
        bytes: &[u8],
        last: bool,
        deadline: Instant,
    ) -> io::Result<Return> {
        let micros = deadline
            .checked_duration_since(Instant::now())
            .ok_or(io::ErrorKind::TimedOut)?
            .as_micros() as u64;
        self.request(
            id,
            Action::Part(Part {
                kind,
                offset,
                length: bytes.len(),
                last,
                micros,
            }),
            bytes,
            deadline,
        )
    }
    fn request(
        &self,
        id: u64,
        action: Action,
        bytes: &[u8],
        deadline: Instant,
    ) -> io::Result<Return> {
        let sequence = self.sequence.get() + 1;
        self.sequence.set(sequence);
        let nonce = self.config.nonce;
        let r = (self.call)(
            Call {
                nonce,
                id,
                sequence,
                action,
            },
            bytes,
            deadline,
        )?;
        if (r.nonce, r.id, r.sequence) != (nonce, id, sequence) {
            return Err(io::Error::other("mismatched solver response"));
        }
        Ok(r)
    }
}
#[derive(Clone)]
pub(crate) struct Scope {
    receipt: Rc<RefCell<Receipt>>,
    outputs: Rc<RefCell<output::Candidate>>,
    pending: Rc<Cell<usize>>,
    invocation: u64,
    remote: Option<Rc<Remote>>,
    publication: Option<Config>,
}
thread_local! {
    static ACTIVE:RefCell<Option<Scope>>=const{RefCell::new(None)};
}
pub(crate) struct Guard {
    previous: Option<Scope>,
    pub(crate) scope: Scope,
}
impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.set(self.previous.take());
    }
}
impl Scope {
    pub(crate) fn current() -> Option<Self> {
        ACTIVE.with_borrow(Clone::clone)
    }
    fn bind(remote: Option<Rc<Remote>>, receipt: Receipt) -> Guard {
        let scope = Self {
            receipt: Rc::new(RefCell::new(receipt)),
            outputs: Rc::default(),
            pending: Rc::default(),
            invocation: {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            },
            remote,
            publication: None,
        };
        Guard {
            previous: ACTIVE.replace(Some(scope.clone())),
            scope,
        }
    }
    pub(crate) fn begin() -> Guard {
        Self::bind(
            Self::current().and_then(|s| s.remote),
            Receipt {
                dependency: Dependency::Unused,
                output: None,
                destinations: Default::default(),
            },
        )
    }
    pub(crate) fn import(base: Receipt, config: Config) -> Guard {
        let mut guard = Self::bind(None, base);
        guard.scope.publication = Some(config);
        ACTIVE.set(Some(guard.scope.clone()));
        guard
    }
    pub(crate) fn remote(
        config: Config,
        call: impl Fn(Call, &[u8], Instant) -> io::Result<Return> + 'static,
    ) -> Guard {
        Self::bind(
            Some(Rc::new(Remote {
                config,
                call: Box::new(call),
                sequence: Cell::new(0),
            })),
            Receipt {
                dependency: Dependency::Unused,
                output: None,
                destinations: Default::default(),
            },
        )
    }
    pub(crate) fn receipt(&self) -> Receipt {
        if self.pending.get() != 0 {
            return Receipt::unavailable();
        }
        self.receipt.borrow().clone()
    }
    pub(super) fn invocation(&self) -> u64 {
        self.invocation
    }
    pub(super) fn invoked(&self) {
        let mut receipt = self.receipt.borrow_mut();
        if receipt.reusable() {
            receipt.dependency = Dependency::Invoked;
        }
    }
    pub(crate) fn activate(&self) -> Guard {
        Guard {
            previous: ACTIVE.replace(Some(self.clone())),
            scope: self.clone(),
        }
    }
    pub(super) fn schedule(&self, slots: usize, expected: &[usize]) -> Schedule {
        self.pending.set(self.pending.get() + 1);
        let mut remaining = vec![false; slots];
        for &id in expected {
            remaining[id] = true;
        }
        Schedule {
            remaining,
            scope: self.clone(),
            open: expected.len(),
        }
    }
    pub(super) fn cancel(&self) {
        // Abandon the proof without erasing independent unit destinations.
        self.receipt.borrow_mut().dependency = Dependency::Unavailable;
    }
    pub(crate) fn inherit(&self, receipt: &Receipt) {
        match receipt.dependency {
            Dependency::Unused => (),
            Dependency::Invoked => self.invoked(),
            Dependency::Unavailable => self.cancel(),
        }
    }
}
/// Only explicit completion of every expected root releases a phase.
/// Dropping a partial schedule leaves the request unsealable.
pub(super) struct Schedule {
    scope: Scope,
    remaining: Vec<bool>,
    open: usize,
}
impl Schedule {
    pub(super) fn discharge(&mut self, id: usize) {
        if std::mem::take(&mut self.remaining[id]) {
            self.open -= 1;
        }
    }
    pub(super) fn finish(self) {
        if self.open == 0 {
            self.scope.pending.set(self.scope.pending.get() - 1);
        }
    }
}
impl std::fmt::Debug for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("verification request")
    }
}
fn remote() -> Option<Rc<Remote>> {
    Scope::current().and_then(|s| s.remote)
}
pub(super) fn options() -> Option<Options> {
    let scope = Scope::current()?;
    let c = scope
        .publication
        .or_else(|| scope.remote.map(|r| r.config))?;
    Some(Options {
        solver: Default::default(),
        timeout_ms: c.timeout,
        resource_limit: c.limit,
        artifacts: c.output.then(Default::default),
    })
}
fn local_policy(
    options: &Options,
    target: Option<Destination>,
    end: Option<Instant>,
) -> io::Result<Key> {
    if end.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(io::ErrorKind::TimedOut.into());
    }
    use sha2::Digest;
    let path = options
        .artifacts
        .as_ref()
        .ok_or_else(|| io::Error::other("no verification directory"))?
        .canonicalize()?;
    writable(&path)?;
    if let Some(target) = target {
        artifacts::validate(&path, target, end)?;
    }
    Ok(sha2::Sha256::digest(path.as_os_str().as_encoded_bytes()).into())
}
fn writable(path: &std::path::Path) -> io::Result<()> {
    if !path.is_dir() || path.metadata()?.permissions().readonly() {
        return Err(io::Error::other("verification directory unavailable"));
    }
    #[cfg(unix)]
    {
        let dir = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
        // SAFETY: the nul-terminated path remains alive for the access check.
        if unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                dir.as_ptr(),
                libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
fn policy(options: &Options, target: Option<Destination>) -> io::Result<Key> {
    match remote() {
        Some(r) => r
            .send(0, Action::Policy(target))?
            .key
            .ok_or_else(|| io::Error::other("missing output policy")),
        None => local_policy(options, target, None),
    }
}
pub(super) fn write(v: &super::Verification, o: &Options, origin: Origin) -> io::Result<()> {
    let Some(dir) = &o.artifacts else {
        return Ok(());
    };
    let scope = Scope::current();
    if let Some(s) = &scope
        && s.observe(v, &origin)?
    {
        return Ok(());
    }
    if origin.fragment {
        return Ok(());
    }
    let digest = artifacts::write(dir, v, remote()).inspect_err(|_| {
        if let Some(scope) = &scope {
            scope.output_failed(origin.unit);
        }
    })?;
    if let Some(s) = scope {
        s.published(o, origin.unit, digest);
    }
    Ok(())
}

pub(super) struct Transport {
    process: Option<Process>,
    remote: Option<Rc<Remote>>,
    id: u64,
    pub sent: usize,
}
impl Transport {
    pub(super) fn open(o: &Options) -> VerificationResult<Self> {
        if Scope::current().is_some_and(|s| s.publication.is_some()) {
            return Err(Infrastructure.error("publication requires verification"));
        }
        let remote = remote();
        if let Some(r) = &remote {
            let id = r.sequence.get() + 1;
            // Finish is valid only after Open acknowledged a live process.
            let mut t = Self {
                process: None,
                remote: None,
                id,
                sent: 0,
            };
            t.response(r.send(id, Action::Open))?;
            t.remote = remote;
            Ok(t)
        } else {
            Ok(Self::local(Process::start(o)?))
        }
    }
    fn local(p: Process) -> Self {
        Self {
            process: Some(p),
            remote: None,
            id: 0,
            sent: 0,
        }
    }
    fn send(&mut self, a: Action) -> VerificationResult<Return> {
        let r = self
            .remote
            .as_ref()
            .expect("remote session")
            .send(self.id, a);
        self.response(r)
    }
    fn response(&mut self, reply: io::Result<Return>) -> VerificationResult<Return> {
        let r = reply.map_err(|e| Infrastructure.error(e.to_string()))?;
        self.sent = self.sent.max(r.sent);
        if let Some(e) = r.error {
            return Err(Infrastructure.error(e));
        }
        Ok(r)
    }
    pub(super) fn exchange(
        &mut self,
        command: &str,
        frame: &str,
        deadline: Instant,
    ) -> VerificationResult<String> {
        let mut remaining = command.as_bytes();
        let mut offset = 0;
        loop {
            let last = remaining.len() + frame.len() <= CHUNK;
            let n = remaining.len().min(CHUNK);
            let (part, tail) = remaining.split_at(n);
            let bytes = if last {
                std::borrow::Cow::Owned([part, frame.as_bytes()].concat())
            } else {
                std::borrow::Cow::Borrowed(part)
            };
            let response = if let Some(p) = &mut self.process {
                let result = p.exchange(bytes.into_owned(), last, deadline);
                self.sent = p.sent.load(std::sync::atomic::Ordering::Relaxed);
                result?
            } else {
                let r = self.remote.as_ref().expect("remote session").part(
                    self.id,
                    Kind::Command,
                    offset,
                    &bytes,
                    last,
                    deadline,
                );
                self.response(r)?.text
            };
            if last {
                return Ok(response);
            }
            offset += n;
            remaining = tail;
        }
    }
    #[cfg(test)]
    pub(super) fn test(cmd: std::process::Command) -> VerificationResult<Self> {
        Ok(Self::local(Process::spawn(cmd)?))
    }
    #[cfg(test)]
    pub(super) fn running(&mut self) -> bool {
        self.process.as_mut().is_some_and(Process::running)
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        if self.remote.is_some() {
            let _ = self.send(Action::Finish);
        }
    }
}

#[test]
fn solver_service_inventory_must_close_before_publication() {
    let g = Scope::begin();
    let mut phase = g.scope.schedule(5, &[0, 2, 4]);
    phase.discharge(0);
    phase.discharge(4);
    phase.discharge(4);
    assert!(!g.scope.receipt().usable());
    phase.finish();
    assert!(!g.scope.receipt().usable());
    let joined = Scope::begin();
    assert!(joined.scope.receipt().reusable());
    joined.scope.invoked();
    assert!(joined.scope.receipt().usable());
    assert!(!joined.scope.receipt().reusable());
    joined.scope.cancel();
    joined.scope.invoked();
    assert!(!joined.scope.receipt().usable());
}

#[test]
fn solver_service_pipe_matches_complete_generated_contexts() {
    use super::tests::{options, parse};
    for (depth, fan) in [(1, 1), (8, 1), (1, 8), (8, 8)] {
        let mut source = String::from("@pure fn helper0(x:i64)->i64{return x;}");
        for i in 1..depth {
            source += &format!(
                "@pure fn helper{i}(x:i64)->i64{{return helper{}(x);}}",
                i - 1
            );
        }
        for i in 0..fan {
            source += &format!(
                "@pure @verified fn proof{i}(x:i64)->i64 ensures result==x{{return helper{}(x);}}",
                depth - 1
            );
        }
        let tap = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        process::TAP.set(Some(tap.clone()));
        let v = super::verify(&parse(&source), &options(), false);
        process::TAP.set(None);
        let wire = String::from_utf8(tap.lock().unwrap().clone()).unwrap();
        assert_eq!(v.reports.len(), fan);
        assert!(v.reports.iter().all(|r| r.status == super::Status::Proven));
        assert_eq!(wire.replace("(echo \"willow-end\")\n", ""), v.smt);
        assert_eq!(
            super::solver::session_bytes(v.reports.iter().map(|r| r.proof_bytes).sum()),
            v.smt.len()
        );
        eprintln!(
            "direct pipe depth={depth} fan={fan} generated={} wire={}",
            v.smt.len(),
            wire.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    fn part(
        config: Config,
        sequence: u64,
        kind: Kind,
        offset: usize,
        length: usize,
        last: bool,
    ) -> Call {
        Call {
            nonce: config.nonce,
            id: 1,
            sequence,
            action: Action::Part(Part {
                kind,
                offset,
                length,
                last,
                micros: 60_000_000,
            }),
        }
    }
    #[test]
    fn solver_service_rejects_invalid_headers_before_payload_and_cleans_partial_output() {
        let config = Config::client();
        let dir = std::env::temp_dir().join(format!("willow-chunk-abort-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let forbidden = |_: &mut [u8], _: Instant| -> io::Result<()> {
            panic!("payload requested before validation")
        };
        for call in [
            part(config, 1, Kind::Smt, 0, CHUNK + 1, false),
            part(config, 2, Kind::Smt, 0, 1, true),
            part(config, 1, Kind::Json, 0, 1, true),
            part(config, 1, Kind::Smt, 1, 1, true),
            part(config, 1, Kind::Command, 0, 1, true),
        ] {
            assert!(Client::new(config).serve(call, forbidden).is_err());
        }
        for (kind, max) in [(Kind::Json, OUTPUT_LIMIT), (Kind::Command, COMMAND_LIMIT)] {
            let mut flow = Transfer {
                id: 1,
                kind,
                offset: max,
                deadline: Instant::now() + RPC,
            };
            assert!(
                flow.advance(
                    1,
                    &Part {
                        kind,
                        offset: max,
                        length: 1,
                        last: true,
                        micros: 1000
                    }
                )
                .is_err()
            );
        }
        for mode in 0..5 {
            let mut client = Client::new(config);
            client.options.artifacts = Some(dir.clone());
            client
                .serve(part(config, 1, Kind::Smt, 0, 3, true), |buf, _| {
                    buf.copy_from_slice(b"smt");
                    Ok(())
                })
                .unwrap();
            let until = client.deadline().unwrap();
            let mut next = part(config, 2, Kind::Json, 3, 5, false);
            match mode {
                0 => next.id += 1,
                1 => next.nonce += 1,
                2 => client.transfer.as_mut().unwrap().deadline = Instant::now(),
                3 => {
                    assert!(
                        client
                            .serve(next, |_, _| Err(io::ErrorKind::UnexpectedEof.into()))
                            .is_err()
                    );
                    continue;
                }
                _ => {
                    client
                        .serve(next, |_, end| {
                            assert!(end <= until);
                            Ok(())
                        })
                        .unwrap();
                    continue;
                }
            }
            assert!(client.serve(next, forbidden).is_err());
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn solver_service_streams_large_command_and_utf8_artifacts_exactly() {
        use sha2::{Digest, Sha256};
        let config = Config::client();
        let dir =
            std::env::temp_dir().join(format!("willow-chunk-complete-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let mut options = super::super::tests::options();
        let mut v = super::super::verify(
            &super::super::tests::parse(
                "@pure @verified fn id(x:i64)->i64 ensures result==x{return x;}",
            ),
            &options,
            false,
        );
        v.reports[0].function = "λ𐐀".repeat(CHUNK);
        v.smt = "; test\n".repeat(CHUNK);
        let mut client = Client::new(config);
        options.artifacts = Some(dir.clone());
        client.options = options.clone();
        let state = Rc::new(RefCell::new(client));
        let receiver = state.clone();
        let _scope = Scope::remote(config, move |call, bytes, _| {
            assert!(bytes.len() <= CHUNK);
            receiver.borrow_mut().serve(call, |buf, _| {
                buf.copy_from_slice(bytes);
                Ok(())
            })
        });
        let mut transport = Transport::open(&options).unwrap();
        let response = transport
            .exchange(&v.smt, super::super::solver::FRAME, Instant::now() + RPC)
            .unwrap();
        assert!(response.is_empty());
        assert_eq!(
            transport.sent,
            v.smt.len() + super::super::solver::FRAME.len()
        );
        drop(transport);
        let json = serde_json::to_vec_pretty(&v.reports).unwrap();
        let digest = Sha256::new()
            .chain_update(&v.smt)
            .chain_update(&json)
            .finalize();
        let path = dir.join(format!("{:x}", crate::hex::Hex(&digest)));
        for _ in 0..2 {
            write(&v, &options, Origin::default()).unwrap();
            assert_eq!(fs::read(path.join("verification.json")).unwrap(), json);
            assert_eq!(
                fs::read_to_string(path.join("verification.smt2")).unwrap(),
                v.smt
            );
        }
        let target = Destination {
            digest: digest.into(),
            smt_len: v.smt.len(),
        };
        artifacts::validate(&dir, target, None).unwrap();
        assert_eq!(
            artifacts::validate(&dir, target, Some(Instant::now()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let client = state.borrow();
        assert!(
            client.transfer.is_none() && client.artifacts.is_none() && client.session.is_none()
        );
        assert_eq!(client.largest, CHUNK);
        assert_eq!(
            client.payload,
            3 * v.smt.len() + 2 * json.len() + super::super::solver::FRAME.len()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
