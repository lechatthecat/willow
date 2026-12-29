//! One OS-held owner of an interactive compiler database per canonical cache
//! domain. The transport carries diagnostics, never executable client code.
use super::CheckingRevision;
use crate::{
    CompilerOptions, CompilerSession,
    diagnostics::{
        Diagnostic, DiagnosticEmitter, FileId, SourceMap, SourceMaps, source_map::SourceLookup,
    },
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

mod lifecycle;
mod publication;
use super::resident::transfer;
pub(crate) use publication::Publication;
mod memory;
pub mod semantic;
pub use lifecycle::stop_daemons;

pub const COMMAND: &str = "--internal-compiler-owner";
use crate::semantic::verification::service;
const PROTOCOL: u32 = 17;
const ELECTION_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSPORT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Serialize, Deserialize)]
struct Endpoint {
    address: SocketAddr,
    token: String,
    #[serde(default)]
    pid: u32,
}
#[derive(Serialize, Deserialize)]
struct Hello {
    token: String,
    compatibility: String,
    #[serde(default)]
    publication_end: Option<std::time::SystemTime>,
}
#[derive(Serialize, Deserialize)]
enum Request {
    Check(Box<Check>),
    Semantic(Box<semantic::Request>),
    Effects(Box<Effects>),
    Shutdown,
    Prepare(String),
    Publish(Box<transfer::Update>),
    Stop { project: Option<PathBuf> },
}
#[derive(Serialize, Deserialize)]
struct Effects {
    access: String,
    config: service::Config,
    request: super::persistent::completed::Request,
    path: String,
    source: String,
    selector: String,
}
#[derive(Serialize, Deserialize)]
struct Check {
    access: String,
    config: service::Config,
    source: String,
    output: String,
    project: Option<PathBuf>,
    options: CompilerOptions,
}
#[derive(Serialize, Deserialize)]
struct EffectsReply {
    revision: String,
    snapshot: crate::ai::Snapshot,
    // The public snapshot format omits presentation metadata. Only the
    // selected methods and ambiguous local names need it for presentation.
    presentation: Vec<(usize, Option<String>, bool)>,
}
impl EffectsReply {
    fn encode((revision, snapshot): (String, crate::ai::Snapshot)) -> Box<Self> {
        let presentation = snapshot
            .semantic
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, symbol)| {
                symbol.kind == crate::ai::SymbolKind::Method || symbol.source_name.is_some()
            })
            .map(|(index, symbol)| (index, symbol.source_name.clone(), symbol.details.is_static))
            .collect();
        Box::new(Self {
            revision,
            snapshot,
            presentation,
        })
    }
    fn decode(mut self) -> Option<(String, crate::ai::Snapshot)> {
        for (index, name, is_static) in self.presentation {
            let symbol = self.snapshot.semantic.symbols.get_mut(index)?;
            if is_static && symbol.kind != crate::ai::SymbolKind::Method {
                return None;
            }
            symbol.source_name = name;
            symbol.details.is_static = is_static;
        }
        Some((self.revision, self.snapshot))
    }
}
#[derive(Serialize, Deserialize)]
enum Reply {
    Hello {
        compatible: bool,
    },
    LocalDriver,
    SemanticReady,
    SemanticOutput {
        error: bool,
        #[serde(with = "semantic::bytes")]
        bytes: Vec<u8>,
    },
    SemanticDone(i32),
    Prepared(Option<Box<transfer::Plan>>),
    Ready(String),
    Published {
        accepted: bool,
        bodies: usize,
        regions: usize,
        records: usize,
    },
    Source {
        id: FileId,
        path: String,
        display: Option<String>,
        text: String,
    },
    Diagnostic(Box<Diagnostic>),
    Log(Vec<u8>),
    Effects(Option<Box<EffectsReply>>),
    Done(Option<String>),
    Service(service::Call),
}

fn write_frame(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    struct Length(u64);
    impl Write for Length {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| io::Error::other("compiler owner frame overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    // Two streaming passes bound transport memory, including a large selected
    // summary closure or diagnostic source. No arbitrary source-size ceiling.
    let mut length = Length(0);
    ciborium::into_writer(value, &mut length).map_err(io::Error::other)?;
    // Keep the header with small frames instead of issuing a separate TCP send
    // for every streamed output chunk. Large frames retain the bounded buffer.
    let capacity = length.0.saturating_add(8).min(64 * 1024) as usize;
    let mut buffered = io::BufWriter::with_capacity(capacity, writer);
    buffered.write_all(&length.0.to_be_bytes())?;
    ciborium::into_writer(value, &mut buffered).map_err(io::Error::other)?;
    buffered.flush()
}
fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    read_limited(reader, u64::MAX)
}
fn read_limited<T: DeserializeOwned>(reader: &mut impl Read, limit: u64) -> io::Result<T> {
    let mut length = [0; 8];
    reader.read_exact(&mut length)?;
    let length = u64::from_be_bytes(length);
    if length > limit {
        return Err(io::Error::other("oversized compiler owner frame"));
    }
    // Bound read-ahead to this frame, including on reusable TCP connections.
    let mut frame =
        io::BufReader::with_capacity(length.min(64 * 1024) as usize, reader.take(length));
    let result = ciborium::from_reader(&mut frame).map_err(io::Error::other)?;
    if frame.get_ref().limit() != 0 || !frame.buffer().is_empty() {
        return Err(io::Error::other("compiler owner frame has trailing bytes"));
    }
    Ok(result)
}
/// A structural check and a selected effects query release potentially large
/// transient graphs. glibc otherwise keeps their pages resident while idle.
/// This is never called on warm checks or incremental edits.
pub(super) fn release_scratch() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: glibc's thread-safe allocator hint takes no pointers and releases
    // only whole unused pages, independently of outstanding Rust allocations.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    crate::regular_file::with_options(
        path,
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true),
    )
    .map(|(file, _)| file)
}

// A concurrent process launch can briefly share an open file description
// until exec. Closing our descriptor alone would then leave the lock held
// past shutdown or a failed startup. Only wrap successfully acquired locks.
struct HeldLock(File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn compatibility() -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(PROTOCOL.to_be_bytes());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        // Both live peers pin their executable inode. A replacement at
        // the same pathname must not match, even with identical timestamps.
        // This handshake never needs to read the compiler's debug sections.
        let image = std::fs::metadata("/proc/self/exe")?;
        digest.update(env!("WILLOW_COMPILER_SCHEMA_HASH").as_bytes());
        for value in [image.dev(), image.ino(), image.len()] {
            digest.update(value.to_be_bytes());
        }
        digest.update(image.ctime().to_be_bytes());
        digest.update(image.ctime_nsec().to_be_bytes());
    }
    #[cfg(not(target_os = "linux"))]
    digest.update(crate::ai::live_compiler_stamp()?.as_bytes());
    // Operational settings can be sampled by LazyLock. Restart rather than
    // mutate a multithreaded process environment between requests. Only hashes
    // leave the client; secret environment values are never stored or logged.
    let mut environment: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| {
            let key = name.to_string_lossy().to_ascii_uppercase();
            !matches!(
                key.as_str(),
                "WILLOW_Z3"
                    | "WILLOW_VERIFICATION_DIR"
                    | "WILLOW_VERIFICATION_RLIMIT"
                    | "WILLOW_VERIFICATION_TIMEOUT_MS"
            ) && key != willow_abi::environment::Setting::QueryCacheDir.name()
                && (key.starts_with("WILLOW_")
                    || key.starts_with("CARGO")
                    || key.starts_with("RUST")
                    || matches!(
                        key.as_str(),
                        "PATH"
                            | "TMPDIR"
                            | "TEMP"
                            | "TMP"
                            | "HOME"
                            | "USERPROFILE"
                            | "SYSTEMROOT"
                            | "LD_LIBRARY_PATH"
                            | "DYLD_LIBRARY_PATH"
                            | "CC"
                            | "CXX"
                            | "AR"
                            | "CFLAGS"
                            | "CXXFLAGS"
                            | "LIB"
                            | "INCLUDE"
                    ))
        })
        .collect();
    environment.sort();
    for (name, value) in environment {
        for part in [name.as_encoded_bytes(), value.as_encoded_bytes()] {
            digest.update(part.len().to_be_bytes());
            digest.update(part);
        }
    }
    #[cfg(unix)]
    {
        let mut limit = std::mem::MaybeUninit::uninit();
        // SAFETY: getrlimit initializes this rlimit on success.
        if unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, limit.as_mut_ptr()) } == 0 {
            // SAFETY: checked successful initialization above.
            digest.update(unsafe { limit.assume_init() }.rlim_cur.to_be_bytes());
        }
    }
    Ok(format!("{:x}", crate::hex::Hex(&digest.finalize())))
}
fn domain(source: &str, project: Option<&Path>) -> Result<PathBuf> {
    let source = std::fs::canonicalize(source)?;
    let root = project.unwrap_or_else(|| source.parent().expect("source parent"));
    let cache = willow_abi::environment::Setting::QueryCacheDir
        .os()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target/willow-query-cache"));
    std::fs::create_dir_all(&cache)?;
    let directory = std::fs::canonicalize(cache)?.join("owner");
    private_directory(&directory)?;
    Ok(directory)
}
fn private_directory(path: &Path) -> Result<()> {
    check_directory(path, true)
}
fn check_directory(path: &Path, create: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        if create {
            match std::fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        let metadata = std::fs::symlink_metadata(path)?;
        // SAFETY: geteuid has no arguments and cannot fail.
        let user = unsafe { libc::geteuid() };
        anyhow::ensure!(
            metadata.is_dir()
                && metadata.uid() == user
                && metadata.permissions().mode() & 0o077 == 0,
            "compiler owner directory must be private"
        );
    }
    #[cfg(windows)]
    {
        private_windows_directory(path, create)?;
    }
    Ok(())
}

fn connect(endpoint: &Endpoint, identity: &str) -> Result<(TcpStream, bool)> {
    anyhow::ensure!(
        endpoint.address.ip().is_loopback(),
        "compiler owner endpoint is not local"
    );
    let mut stream = TcpStream::connect_timeout(&endpoint.address, ELECTION_TIMEOUT)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(ELECTION_TIMEOUT))?;
    stream.set_write_timeout(Some(ELECTION_TIMEOUT))?;
    write_frame(
        &mut stream,
        &Hello {
            token: endpoint.token.clone(),
            compatibility: identity.to_owned(),
            publication_end: None,
        },
    )?;
    let Reply::Hello { compatible } = read_frame(&mut stream)? else {
        anyhow::bail!("invalid compiler owner handshake");
    };
    stream.set_read_timeout(Some(TRANSPORT_TIMEOUT))?;
    stream.set_write_timeout(Some(TRANSPORT_TIMEOUT))?;
    Ok((stream, compatible))
}

fn lock_until(file: &File, deadline: std::time::Instant) -> io::Result<()> {
    // Portable file locks have no timed blocking operation. Only contenders
    // back off; a failed election never grants permission to write a cache.
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
            Err(std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::park_timeout(remaining.min(Duration::from_millis(10)));
            }
        }
    }
}

fn acquire(directory: &Path, identity: &str) -> Result<TcpStream> {
    // Serialize election and readiness. The long-lived owner holds a different
    // lock, so clients do not serialize their checks behind this startup lock.
    let startup = open_lock(&directory.join("startup.lock"))?;
    lock_until(&startup, std::time::Instant::now() + ELECTION_TIMEOUT)?;
    let owner = open_lock(&directory.join("owner.lock"))?;
    match owner.try_lock() {
        Ok(()) => {
            owner.unlock()?;
            start(directory, identity)
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let endpoint = read_endpoint(directory)?;
            let (mut stream, compatible) = connect(&endpoint, identity)?;
            if compatible {
                return Ok(stream);
            }
            stream.set_read_timeout(Some(ELECTION_TIMEOUT))?;
            write_frame(&mut stream, &Request::Shutdown)?;
            let Reply::Done(None) = read_frame(&mut stream)? else {
                anyhow::bail!("compiler owner did not acknowledge retirement");
            };
            drop(stream);
            lock_until(&owner, std::time::Instant::now() + ELECTION_TIMEOUT)?;
            owner.unlock()?;
            start(directory, identity)
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}
#[cfg(not(windows))]
fn spawn_detached(command: &mut Command) -> io::Result<std::process::Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and uses no parent state.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command.spawn()
}

#[cfg(windows)]
fn spawn_detached(command: &mut Command) -> io::Result<std::process::Child> {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    use windows_sys::Win32::{
        Foundation::{
            GetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        },
        System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS},
    };
    // Command supplies a new readiness pipe. Do not also inherit the editor's
    // original pipes, which would keep its EOF pending for the owner's lifetime.
    struct Restore(Vec<std::os::windows::io::RawHandle>);
    impl Drop for Restore {
        fn drop(&mut self) {
            for &handle in &self.0 {
                // SAFETY: borrowed standard handles remain owned by the client.
                unsafe {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
                }
            }
        }
    }
    let mut restore = Restore(Vec::new());
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        let mut flags = 0;
        // SAFETY: query a borrowed process handle and change only inheritance.
        unsafe {
            if GetHandleInformation(handle, &mut flags) != 0 && flags & HANDLE_FLAG_INHERIT != 0 {
                if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0 {
                    return Err(io::Error::last_os_error());
                }
                restore.0.push(handle);
            }
        }
    }
    command
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .spawn()
}

fn start(directory: &Path, identity: &str) -> Result<TcpStream> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .current_dir(std::env::temp_dir())
        .env(
            willow_abi::environment::Setting::QueryCacheDir.name(),
            directory.parent().context("cache domain")?,
        )
        .arg(COMMAND)
        .arg(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = spawn_detached(&mut command)?;
    let mut output = child
        .stdout
        .take()
        .context("compiler owner readiness pipe")?;
    let (send, receive) = mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let result: io::Result<Option<String>> = read_frame(&mut output);
        let _ = send.send(result);
    });
    let ready = receive.recv_timeout(Duration::from_secs(60));
    if !matches!(&ready, Ok(Ok(None))) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = reader.join();
        anyhow::bail!("compiler owner failed to start: {ready:?}");
    }
    reader
        .join()
        .map_err(|_| anyhow::anyhow!("compiler owner readiness reader panicked"))?;
    // Reap on long-lived embedding callers too. The thread does not keep a CLI
    // process alive after its main thread exits.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    let endpoint = read_endpoint(directory)?;
    let (stream, compatible) = connect(&endpoint, identity)?;
    anyhow::ensure!(
        compatible,
        "new compiler owner has incompatible configuration"
    );
    Ok(stream)
}

fn entry_access(source: &str) -> io::Result<String> {
    // Preserve symlink/.. traversal and the invoking directory without
    // asking the neutral-cwd owner to reconstruct either.
    std::env::current_dir()?
        .join(source)
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("non UTF-8 entry binding"))
}

/// CLI-only entry point. Embedders can retain `CheckingRevision` directly.
pub fn check(
    source: &str,
    output: &str,
    options: &CompilerOptions,
    project: Option<PathBuf>,
    emitter: &mut dyn DiagnosticEmitter,
) -> Result<()> {
    if !willow_abi::settings::compiler_owner() {
        return CompilerSession::new(source, output, options, project).check_with_emitter(emitter);
    }
    let request = (|| -> Result<_> {
        let canonical = std::fs::canonicalize(source)?;
        let project = project.as_deref().map(std::fs::canonicalize).transpose()?;
        let directory = domain(source, project.as_deref())?;
        let mut stream = acquire(&directory, &compatibility()?)?;
        let config = service::Config::client();
        write_frame(
            &mut stream,
            &Request::Check(Box::new(Check {
                config,
                access: entry_access(source)?,
                source: canonical.to_str().context("non UTF-8 path")?.to_owned(),
                output: output.to_owned(),
                project,
                options: options.clone(),
            })),
        )?;
        let reply = receive(&mut stream, Some(source), config)?;
        if !super::persistent::completed::entry_current(source, &canonical) {
            return Ok((Pending::default(), Reply::LocalDriver));
        }
        Ok(reply)
    })();
    match request {
        Ok((output, Reply::Done(error))) => {
            output.emit(emitter)?;
            if let Some(error) = error {
                anyhow::bail!(error);
            }
            return Ok(());
        }
        Ok((_, Reply::LocalDriver)) => {}
        Err(error) => crate::query_stats::query_cache(|| {
            format!("compiler owner unavailable; checking locally: {error:#}")
        }),
        Ok(_) => crate::query_stats::query_cache(|| {
            "compiler owner unavailable; checking locally: unexpected terminal response".into()
        }),
    }
    let _bypass = super::persistent::Bypass::enter();
    CompilerSession::new(source, output, options, project).check_with_emitter(emitter)
}

// Nothing reaches a user emitter until the request has a terminal response.
// This also makes the local read-only fallback safe after a partial reply.
#[derive(Default)]
struct Pending {
    maps: SourceMaps,
    diagnostics: Vec<Diagnostic>,
    log: Vec<u8>,
}
impl Pending {
    fn emit(self, emitter: &mut dyn DiagnosticEmitter) -> io::Result<()> {
        std::io::stderr().lock().write_all(&self.log)?;
        for diagnostic in self.diagnostics {
            emitter.emit(&diagnostic, &self.maps)?;
        }
        Ok(())
    }
}
// Recompute the remaining time on every partial read/write. Restore the
// owner socket policy before a diagnostic, log or terminal response.
fn timed<T>(
    stream: &TcpStream,
    end: Instant,
    op: impl FnOnce(&mut publication::Deadline) -> io::Result<T>,
) -> io::Result<T> {
    let mut channel = publication::Deadline::new(stream, end)?;
    let result = op(&mut channel);
    stream.set_read_timeout(Some(TRANSPORT_TIMEOUT))?;
    stream.set_write_timeout(Some(TRANSPORT_TIMEOUT))?;
    result
}
fn route(stream: &TcpStream, config: service::Config) -> io::Result<service::Guard> {
    let stream = stream.try_clone()?;
    Ok(service::Scope::remote(config, move |call, bytes, end| {
        timed(&stream, end, |channel| {
            write_frame(channel, &Reply::Service(call))?;
            channel.write_all(bytes)?;
            // Solver reply text is independently capped at one MiB.
            read_limited(channel, 2 * 1024 * 1024)
        })
    }))
}
fn receive(
    stream: &mut TcpStream,
    entry: Option<&str>,
    config: service::Config,
) -> io::Result<(Pending, Reply)> {
    receive_with_client(stream, entry, &mut service::Client::new(config))
}

// A streamed semantic response yields many output frames. Its verification
// nonce, sequence and solver session belong to the entire request, not a frame.
fn receive_with_client(
    stream: &mut TcpStream,
    entry: Option<&str>,
    client: &mut service::Client,
) -> io::Result<(Pending, Reply)> {
    let mut pending = Pending::default();
    loop {
        let reply = if let Some(end) = client.deadline() {
            timed(stream, end, |channel| read_limited(channel, 1024))?
        } else {
            read_frame(stream)?
        };
        match reply {
            Reply::Service(call) => {
                let mut until = Instant::now() + TRANSPORT_TIMEOUT;
                let response = client.serve(call, |buf, end| {
                    until = end;
                    timed(stream, end, |peer| peer.read_exact(buf))
                })?;
                timed(stream, until, |peer| write_frame(peer, &response))?;
            }
            Reply::Source {
                id,
                path,
                display,
                text,
            } => {
                let mut map = SourceMap::with_file_id(id, path, text);
                map.display = match entry {
                    Some(name) if id == FileId::ENTRY => {
                        (name != map.path).then(|| name.to_owned())
                    }
                    _ => display,
                };
                pending.maps.insert(map);
            }
            Reply::Diagnostic(diagnostic) => pending.diagnostics.push(*diagnostic),
            Reply::Log(bytes) => pending.log.extend(bytes),
            reply => return Ok((pending, reply)),
        }
    }
}

fn read_endpoint(directory: &Path) -> Result<Endpoint> {
    // The address, random token and PID fit in a few hundred bytes. Bound
    // both the initial file and any growth between inspection and EOF.
    const LIMIT: u64 = 4096;
    let bytes = crate::regular_file::read_bounded(&directory.join("endpoint.json"), LIMIT)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn existing(root: &Path) -> Result<(PathBuf, Endpoint)> {
    let cache = willow_abi::environment::Setting::QueryCacheDir
        .os()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target/willow-query-cache"));
    let cache = std::fs::canonicalize(cache)?;

    let directory = cache.join("owner");
    check_directory(&directory, false)?;
    // Discovery must never contend with election, even briefly. The token
    // handshake in each caller proves liveness. Stale endpoints simply miss.
    let endpoint = read_endpoint(&directory)?;
    Ok((cache, endpoint))
}

/// Connect only to an already elected compatible owner. Query commands never
/// create a directory, acquire ownership, retire a server or publish a cache.
pub(crate) fn effects(
    source: &str,
    project: Option<&Path>,
    request: super::persistent::completed::Request,
    map: &SourceMap,
    selector: &str,
    emitter: &mut dyn DiagnosticEmitter,
) -> Result<Option<crate::ai::direct::DirectSession>> {
    if !willow_abi::settings::compiler_owner() {
        return Ok(None);
    }
    let mut request = request;
    let connection = (|| -> Result<Option<TcpStream>> {
        let source = std::fs::canonicalize(source)?;
        let root = project.unwrap_or_else(|| source.parent().expect("source parent"));
        let (cache, endpoint) = existing(root)?;
        request.bind_cache(&cache);
        let (stream, compatible) = connect(&endpoint, &compatibility()?)?;
        Ok(compatible.then_some(stream))
    })();
    let Ok(Some(mut stream)) = connection else {
        return Ok(None);
    };
    let config = service::Config::client();
    let response = write_frame(
        &mut stream,
        &Request::Effects(Box::new(Effects {
            config,
            request,
            access: entry_access(source)?,
            path: map.path.clone(),
            source: map.source.clone(),
            selector: selector.to_owned(),
        })),
    )
    .and_then(|()| receive(&mut stream, Some(&map.path), config));
    if !super::persistent::completed::entry_current(source, Path::new(&map.path)) {
        return Ok(None);
    }
    match response {
        Ok((output, Reply::Effects(None))) => {
            // A completed miss may have evaluated a candidate. Preserve
            // its work counters, leaving diagnostics to the local renderer.
            std::io::stderr().lock().write_all(&output.log)?;
            Ok(None)
        }
        Ok((output, Reply::Effects(Some(reply)))) => {
            let Some((revision, snapshot)) = reply.decode() else {
                return Ok(None);
            };
            let mut session = crate::ai::direct::DirectSession::new(snapshot)?;
            session.session.source_revision = revision;
            output.emit(emitter)?;
            Ok(Some(session))
        }
        Ok((output, Reply::Done(Some(error)))) => {
            output.emit(emitter)?;
            anyhow::bail!(error)
        }
        _ => Ok(None),
    }
}

struct Emitter<'a> {
    stream: &'a mut TcpStream,
    sent: HashSet<FileId>,
}
impl DiagnosticEmitter for Emitter<'_> {
    fn emit(&mut self, diagnostic: &Diagnostic, sources: &dyn SourceLookup) -> io::Result<()> {
        let files = std::iter::once(FileId::ENTRY)
            .chain(diagnostic.labels.iter().map(|label| label.span.file_id))
            .chain(
                diagnostic
                    .fix_suggestions
                    .iter()
                    .map(|fix| fix.span.file_id),
            );
        for id in files {
            if self.sent.insert(id)
                && let Some(map) = sources.get(id)
            {
                write_frame(
                    self.stream,
                    &Reply::Source {
                        id,
                        path: map.path.clone(),
                        display: map.display.clone(),
                        text: map.source.clone(),
                    },
                )?;
            }
        }
        write_frame(
            self.stream,
            &Reply::Diagnostic(Box::new(diagnostic.clone())),
        )
    }
}
struct Log(TcpStream);
impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        write_frame(&mut self.0, &Reply::Log(bytes.to_vec()))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// The owner runs on its main thread because compiler identities and query
/// roots are thread-bound. Accepting connections does not touch compiler state.
pub fn run(directory: &Path) -> Result<()> {
    let result = initialize(directory);
    match result {
        Ok(owner) => {
            write_frame(&mut std::io::stdout().lock(), &None::<String>)?;
            owner.serve()
        }
        Err(error) => {
            let _ = write_frame(&mut std::io::stdout().lock(), &Some(format!("{error:#}")));
            Err(error)
        }
    }
}
pub(crate) struct Owner {
    directory: PathBuf,
    _lock: HeldLock,
    listener: TcpListener,
    endpoint: Endpoint,
    identity: String,
    registration: lifecycle::Registration,
    reservation: Option<([u8; 16], std::time::Instant)>,
    epoch: u64,
}
fn initialize(directory: &Path) -> Result<Owner> {
    private_directory(directory)?;
    let directory = directory.canonicalize()?;
    let lock = open_lock(&directory.join("owner.lock"))?;
    lock.try_lock()
        .context("compiler cache already has an owner")?;
    let lock = HeldLock(lock);
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
    let mut random = [0u8; 32];
    getrandom::getrandom(&mut random)
        .map_err(|error| anyhow::anyhow!("compiler owner entropy: {error}"))?;
    let endpoint = Endpoint {
        address: listener.local_addr()?,
        token: format!("{:x}", crate::hex::Hex(&random)),
        pid: std::process::id(),
    };
    let identity = compatibility()?;
    let path = directory.join("endpoint.json");
    // The OS lock proves that any old endpoint has no live owner. Do not
    // follow a stale symlink or truncate its target when replacing metadata.
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut output = File::create_new(path)?;
    serde_json::to_writer(&mut output, &endpoint)?;
    output.sync_all()?;
    let registration = lifecycle::Registration::join(&endpoint)?;
    Ok(Owner {
        epoch: 0,
        reservation: None,
        registration,
        directory,
        _lock: lock,
        listener,
        endpoint,
        identity,
    })
}

/// Graceful local retirement, also used by process-lifecycle tests. PID values
/// are observational only; ownership is always established by the held lock.
pub fn stop(directory: &Path) -> Result<()> {
    let startup = open_lock(&directory.join("startup.lock"))?;
    lock_until(&startup, std::time::Instant::now() + ELECTION_TIMEOUT)?;
    let owner = open_lock(&directory.join("owner.lock"))?;
    match owner.try_lock() {
        Ok(()) => owner.unlock().map_err(Into::into),
        Err(std::fs::TryLockError::WouldBlock) => {
            let endpoint = read_endpoint(directory)?;
            let (mut stream, _) = connect(&endpoint, "")?;
            stream.set_read_timeout(Some(ELECTION_TIMEOUT))?;
            write_frame(&mut stream, &Request::Shutdown)?;
            let Reply::Done(None) = read_frame(&mut stream)? else {
                anyhow::bail!("compiler owner did not retire");
            };
            drop(stream);
            lock_until(&owner, std::time::Instant::now() + ELECTION_TIMEOUT)?;
            owner.unlock().map_err(Into::into)
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}
impl Owner {
    pub(crate) fn generation(&self) -> String {
        crate::ai::hash(&self.endpoint.token)
    }
    pub(crate) fn cache(&self) -> Result<&Path> {
        let root = self.directory.parent().context("cache root")?;
        anyhow::ensure!(root.canonicalize()? == root, "cache root moved");
        check_directory(&self.directory, false)?;
        let published = read_endpoint(&self.directory)?;
        anyhow::ensure!(
            published.token == self.endpoint.token,
            "cache ownership changed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = self._lock.0.metadata()?;
            let current = self.directory.join("owner.lock").metadata()?;
            anyhow::ensure!(
                (held.dev(), held.ino()) == (current.dev(), current.ino()),
                "owner lock replaced"
            );
        }
        Ok(root)
    }
    fn serve(self) -> Result<()> {
        self.serve_with_idle(lifecycle::configuration().0)
    }
    fn serve_with_idle(mut self, idle: Duration) -> Result<()> {
        let listener = self.listener.try_clone()?;
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_accept = Arc::clone(&stopped);
        let (send, receive) = mpsc::sync_channel(16);
        let token = self.endpoint.token.clone();
        let identity = self.identity.clone();
        let accept = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped_accept.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                // Complete the handshake independently of the single-threaded
                // compiler. A busy check must never stall other elections.
                let accepted = Instant::now();
                let handshake = (|| -> io::Result<_> {
                    stream.set_nodelay(true)?;
                    stream.set_read_timeout(Some(ELECTION_TIMEOUT))?;
                    stream.set_write_timeout(Some(ELECTION_TIMEOUT))?;
                    let hello: Hello = read_frame(&mut stream)?;
                    if hello.token != token {
                        return Err(io::ErrorKind::PermissionDenied.into());
                    }
                    let compatible = hello.compatibility == identity;
                    write_frame(&mut stream, &Reply::Hello { compatible })?;
                    let end = hello
                        .publication_end
                        .map(|end| publication::receiver_end(accepted, end));
                    Ok((compatible, end))
                })();
                let Ok((compatible, end)) = handshake else {
                    continue;
                };
                match send.try_send((stream, compatible, end)) {
                    Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
        });
        let mut revision = CheckingRevision::default();
        let mut semantic_cache = crate::SemanticCache::default();
        let mut since = std::time::Instant::now();
        loop {
            let remaining = idle.saturating_sub(since.elapsed());
            let (mut stream, compatible, end) =
                match receive.recv_timeout(remaining.min(lifecycle::TICK)) {
                    Ok(request) => request,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if since.elapsed() < idle && !self.registration.retire().unwrap_or(true) {
                            continue;
                        }
                        // A request may have arrived while sampling memory.
                        match receive.try_recv() {
                            Ok(request) => request,
                            Err(_) => break,
                        }
                    }
                };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.handle(
                    &mut stream,
                    &mut revision,
                    &mut semantic_cache,
                    compatible,
                    end,
                )
            }));
            let result = match result {
                Ok(result) => result,
                Err(payload) => {
                    let message = payload
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| payload.downcast_ref::<&str>().copied())
                        .unwrap_or("compiler panicked");
                    let _ = write_frame(
                        &mut stream,
                        &Reply::Done(Some(format!("internal compiler error: {message}"))),
                    );
                    // Drop potentially partially mutated state with the owner.
                    break;
                }
            };
            match result {
                Ok(true) => break,
                Ok(false) => {}
                Err(_) => { /* A disconnected client cannot corrupt accepted state. */ }
            }
            if self.registration.finish().unwrap_or(true) {
                break;
            }
            since = std::time::Instant::now();
        }
        semantic_cache.clear();
        revision.clear();
        stopped.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.endpoint.address);
        let _ = accept.join();
        if self.cache().is_ok() {
            std::fs::remove_file(self.directory.join("endpoint.json"))?;
        }
        Ok(())
    }
    fn handle(
        &mut self,
        stream: &mut TcpStream,
        revision: &mut CheckingRevision,
        semantic_cache: &mut crate::SemanticCache,
        compatible: bool,
        end: Option<Instant>,
    ) -> Result<bool> {
        stream.set_write_timeout(Some(TRANSPORT_TIMEOUT))?;
        let mut exchange = end
            .map(|e| publication::Deadline::new(stream, e))
            .transpose()?;
        let request = match &mut exchange {
            Some(peer) => read_limited(peer, transfer::LIMIT as u64 + 64 * 1024)?,
            None => read_frame(stream)?,
        };
        anyhow::ensure!(
            exchange.is_some() == matches!(request, Request::Publish(_) | Request::Prepare(_)),
            "unexpected publication frame"
        );
        // Prepare and publish share the absolute transport budget with all
        // nested source and configuration reads, including the final guard.
        let _reads = exchange.as_ref().map(publication::Deadline::reads);
        if let Some(peer) = &exchange {
            peer.remaining()?;
        }
        match request {
            Request::Semantic(request) => {
                anyhow::ensure!(compatible, "incompatible semantic request");
                self.registration.begin(None)?;
                semantic::serve(stream, semantic_cache, *request)?;
                Ok(false)
            }
            Request::Stop { project } if !self.registration.matches(project.as_deref()) => {
                write_frame(stream, &Reply::LocalDriver)?;
                Ok(false)
            }
            Request::Stop { .. } | Request::Shutdown => {
                write_frame(stream, &Reply::Done(None))?;
                Ok(true)
            }
            Request::Prepare(key) => {
                let peer = exchange.as_mut().context("missing preparation deadline")?;
                anyhow::ensure!(compatible, "incompatible producer");
                self.registration.begin(None)?;
                let _log = crate::query_stats::Output::enter(io::sink());
                let plan = revision
                    .prepare(&key, self.epoch, self.generation())
                    .ok()
                    .flatten();
                self.reservation = plan
                    .as_ref()
                    .map(|p| (p.nonce, std::time::Instant::now() + TRANSPORT_TIMEOUT));
                write_frame(peer, &Reply::Prepared(plan.map(Box::new)))?;
                Ok(false)
            }
            Request::Publish(update) => {
                let peer = exchange.as_mut().context("missing publication deadline")?;
                anyhow::ensure!(compatible, "incompatible producer");
                self.registration.begin(None)?;
                let _log = crate::query_stats::Output::enter(io::sink());
                let result = if self.reservation.take().is_some_and(|(nonce, end)| {
                    nonce == update.plan.nonce && std::time::Instant::now() < end
                }) {
                    let confirm = publication::challenge(peer, update.digest.clone());
                    revision
                        .publish_with(self, *update, self.epoch, &confirm)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                let accepted = result.is_some();
                if accepted {
                    self.epoch += 1;
                }
                let (bodies, regions, records) = result.unwrap_or_default();
                write_frame(
                    peer,
                    &Reply::Published {
                        accepted,
                        bodies,
                        regions,
                        records,
                    },
                )?;
                Ok(false)
            }
            Request::Effects(request) => {
                anyhow::ensure!(compatible, "incompatible compiler request");
                let _route = route(stream, request.config)?;
                let _log = crate::query_stats::Output::enter(Log(stream.try_clone()?));
                self.registration.begin(None)?;
                let mut map = SourceMap::new(&request.path, &request.source);
                map.display = Some(request.access.clone());
                // An effects request may accept an edited source revision.
                self.epoch += 1;
                let result = revision.effects(
                    Some(self),
                    &request.request,
                    &map,
                    &request.selector,
                    &mut Emitter {
                        stream,
                        sent: HashSet::new(),
                    },
                );
                match result {
                    Ok(snapshot) => {
                        write_frame(stream, &Reply::Effects(snapshot.map(EffectsReply::encode)))?
                    }
                    Err(error) => write_frame(stream, &Reply::Done(Some(format!("{error:#}"))))?,
                }
                release_scratch();
                Ok(false)
            }
            Request::Check(request) => {
                anyhow::ensure!(compatible, "incompatible compiler request");
                let _route = route(stream, request.config)?;
                let _log = crate::query_stats::Output::enter(Log(stream.try_clone()?));
                self.registration.begin(Some(&request))?;
                // Even a failed check can have observed an intervening edit.
                self.epoch += 1;
                let session = CompilerSession::new(
                    &request.access,
                    &request.output,
                    &request.options,
                    request.project,
                );
                let result = revision.check_owner(
                    self,
                    session,
                    &mut Emitter {
                        stream,
                        sent: HashSet::new(),
                    },
                );
                if result
                    .as_ref()
                    .is_err_and(|error| error.is::<super::resident::check::LocalDriver>())
                {
                    write_frame(stream, &Reply::LocalDriver)?;
                } else {
                    write_frame(
                        stream,
                        &Reply::Done(result.err().map(|error| format!("{error:#}"))),
                    )?;
                }
                Ok(false)
            }
        }
    }
}

#[cfg(windows)]
fn private_windows_directory(path: &Path, create: bool) -> Result<()> {
    use std::{
        ffi::c_void,
        os::windows::ffi::OsStrExt,
        ptr::{addr_of_mut, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{Authorization::*, *},
        Storage::FileSystem::CreateDirectoryW,
    };
    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let sddl: Vec<_> = "D:P(A;OICI;FA;;;OW)"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut descriptor = Local(null_mut());
    // SAFETY: NUL-terminated UTF-16 strings and initialized output pointers;
    // every allocated Windows descriptor is released with LocalFree.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor.0,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        if create && CreateDirectoryW(name.as_ptr(), &attributes) == 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        let metadata = std::fs::symlink_metadata(path)?;
        anyhow::ensure!(
            metadata.is_dir() && !metadata.is_symlink(),
            "invalid compiler owner directory"
        );
        let mut existing = Local(null_mut());
        let mut acl = null_mut();
        let status = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut acl,
            null_mut(),
            &mut existing.0,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32).into());
        }
        let mut control = 0;
        let mut revision = 0;
        anyhow::ensure!(
            GetSecurityDescriptorControl(existing.0, &mut control, &mut revision) != 0
                && control & SE_DACL_PROTECTED != 0
                && !acl.is_null()
                && (*acl).AceCount == 1,
            "compiler owner directory must have a private ACL"
        );
        let sid: Vec<_> = "S-1-3-4".encode_utf16().chain(Some(0)).collect();
        let mut owner_rights = Local(null_mut());
        if ConvertStringSidToSidW(sid.as_ptr(), &mut owner_rights.0) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut ace = null_mut();
        anyhow::ensure!(
            GetAce(acl, 0, &mut ace) != 0 && !ace.is_null(),
            "invalid compiler owner directory ACL"
        );
        let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
        anyhow::ensure!(
            (*ace).Header.AceType == 0
                && EqualSid(addr_of_mut!((*ace).SidStart).cast(), owner_rights.0) != 0,
            "compiler owner directory ACL grants non-owner access"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn owner_frames_coalesce_small_headers_and_bound_large_buffers() {
        #[derive(Default)]
        struct Writes {
            bytes: Vec<u8>,
            sizes: Vec<usize>,
        }
        impl Write for Writes {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.sizes.push(bytes.len());
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        for size in [0, 1, 1024, 32768] {
            let reply = Reply::SemanticOutput {
                error: false,
                bytes: vec![42; size],
            };
            let mut body = Vec::new();
            ciborium::into_writer(&reply, &mut body).unwrap();
            let mut output = Writes::default();
            write_frame(&mut output, &reply).unwrap();
            assert_eq!(output.sizes, [body.len() + 8]);
            assert_eq!(&output.bytes[..8], &(body.len() as u64).to_be_bytes());
            assert_eq!(&output.bytes[8..], body);
        }
        let mut output = Writes::default();
        write_frame(&mut output, &Reply::Log(vec![13; 128 * 1024])).unwrap();
        assert!(output.sizes.len() > 1);
        assert!(output.sizes.iter().all(|&size| size <= 64 * 1024));
        let Reply::Log(bytes) = read_frame(&mut output.bytes.as_slice()).unwrap() else {
            panic!("log frame");
        };
        assert_eq!(bytes, vec![13; 128 * 1024]);
    }

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "willow-owner-lifecycle-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            private_directory(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn owner_endpoint_requires_bounded_regular_metadata() {
        let directory = Directory::new();
        let path = directory.0.join("endpoint.json");
        let valid = r#"{"address":"127.0.0.1:42","token":"test"}"#;
        std::fs::write(&path, valid).unwrap();
        assert_eq!(read_endpoint(&directory.0).unwrap().token, "test");
        std::fs::write(&path, format!("{valid}{}", " ".repeat(4096))).unwrap();
        assert!(read_endpoint(&directory.0).is_err());
        std::fs::remove_file(&path).unwrap();
        #[cfg(unix)]
        {
            let target = directory.0.join("other");
            std::fs::write(&target, valid).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(read_endpoint(&directory.0).is_err());
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::create_dir(&path).unwrap();
        assert!(read_endpoint(&directory.0).is_err());
    }

    #[test]
    fn owner_contention_expires_without_taking_over() {
        let directory = Directory::new();
        for name in ["startup.lock", "owner.lock"] {
            let path = directory.0.join(name);
            let holder = open_lock(&path).unwrap();
            holder.try_lock().unwrap();
            let contender = open_lock(&path).unwrap();
            assert_eq!(
                lock_until(&contender, std::time::Instant::now())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            drop(holder);
            lock_until(&contender, std::time::Instant::now() + ELECTION_TIMEOUT).unwrap();
        }
    }

    #[test]
    fn owner_accepts_other_clients_during_an_unfinished_request() {
        let directory = Directory::new();
        let mut owner = initialize(&directory.0).unwrap();
        owner.registration.unbounded();
        let identity = owner.identity.clone();
        let server = std::thread::spawn(move || owner.serve());
        let mut first = acquire(&directory.0, &identity).unwrap();
        // The first authenticated client leaves its request frame open.
        // Further handshakes must finish before the first client releases it.
        first.write_all(&[0]).unwrap();
        let second = acquire(&directory.0, &identity).unwrap();
        let third = acquire(&directory.0, &identity).unwrap();
        drop((first, second, third));
        stop(&directory.0).unwrap();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn owner_idle_timer_releases_endpoint_and_os_ownership() {
        let directory = Directory::new();
        let owner = initialize(&directory.0).unwrap();
        let lock = open_lock(&directory.0.join("owner.lock")).unwrap();
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        // The timer itself is the behavior under test. Join is the completion
        // signal; only its not-before bound is asserted.
        let idle = Duration::from_millis(1);
        let start = std::time::Instant::now();
        std::thread::spawn(move || owner.serve_with_idle(idle))
            .join()
            .unwrap()
            .unwrap();
        assert!(start.elapsed() >= idle);
        lock.try_lock().unwrap();
        assert!(!directory.0.join("endpoint.json").exists());
    }
    #[test]
    fn owner_startup_failure_releases_lock_and_permits_clean_restart() {
        let directory = Directory::new();
        let endpoint = directory.0.join("endpoint.json");
        std::fs::create_dir(&endpoint).unwrap();
        assert!(initialize(&directory.0).is_err());
        let lock = open_lock(&directory.0.join("owner.lock")).unwrap();
        lock.try_lock().unwrap();
        lock.unlock().unwrap();
        std::fs::remove_dir(endpoint).unwrap();
        let owner = initialize(&directory.0).unwrap();
        // Model a child between fork and exec without ordering two processes.
        let duplicate = owner._lock.0.try_clone().unwrap();
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        owner.serve_with_idle(Duration::ZERO).unwrap();
        lock.try_lock().unwrap();
        drop(duplicate);
    }
    #[test]
    fn owner_incompatible_protocol_identity_cannot_run_checks_but_can_retire() {
        let directory = Directory::new();
        let mut owner = initialize(&directory.0).unwrap();
        owner.registration.unbounded();
        let endpoint: Endpoint =
            serde_json::from_reader(File::open(directory.0.join("endpoint.json")).unwrap())
                .unwrap();
        let server = std::thread::spawn(move || owner.serve());
        let (mut stream, compatible) = connect(&endpoint, "incompatible-compiler-version").unwrap();
        assert!(!compatible);
        write_frame(
            &mut stream,
            &Request::Check(Box::new(Check {
                config: service::Config::client(),
                access: "must-not-be-read.wi".into(),
                source: "must-not-be-read.wi".into(),
                output: String::new(),
                project: None,
                options: CompilerOptions::debug(),
            })),
        )
        .unwrap();
        assert!(read_frame::<Reply>(&mut stream).is_err());
        let (mut stream, compatible) = connect(&endpoint, "incompatible-compiler-version").unwrap();
        assert!(!compatible);
        write_frame(&mut stream, &Request::Shutdown).unwrap();
        assert!(matches!(
            read_frame::<Reply>(&mut stream).unwrap(),
            Reply::Done(None)
        ));
        server.join().unwrap().unwrap();
        open_lock(&directory.0.join("owner.lock"))
            .unwrap()
            .try_lock()
            .unwrap();
    }
}
