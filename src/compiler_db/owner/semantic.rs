//! Shared, bounded-discovery transport for semantic commands.
use super::*;
use std::sync::OnceLock;

pub type Handler =
    fn(serde_json::Value, &mut crate::SemanticCache, &mut dyn Write, &mut dyn Write) -> Result<i32>;
static HANDLER: OnceLock<Handler> = OnceLock::new();
pub fn register(handler: Handler) {
    let _ = HANDLER.set(handler);
}
const DISCOVERY: Duration = Duration::from_millis(25);
// Linux authenticates the pinned image with inode metadata. Other targets
// compute the same executable digest needed by the local query path. Give
// that mandatory identity work its existing bounded election budget; the
// socket probe still receives only DISCOVERY, including a busy owner's queue.
#[cfg(target_os = "linux")]
const IDENTITY_BUDGET: Duration = DISCOVERY;
#[cfg(not(target_os = "linux"))]
const IDENTITY_BUDGET: Duration = ELECTION_TIMEOUT;
#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    payload: serde_json::Value,
    expires: std::time::SystemTime,
    config: service::Config,
    options: CompilerOptions,
}

pub fn query(
    source: &str,
    project: Option<&Path>,
    payload: serde_json::Value,
) -> Result<Option<i32>> {
    if !willow_abi::settings::compiler_owner() {
        return Ok(None);
    }
    let direct = payload.get("family").and_then(serde_json::Value::as_str) == Some("direct");
    let discovery = (|| -> Result<_> {
        let identity_end = Instant::now() + IDENTITY_BUDGET;
        let _reads = super::super::captured::PublicationReads::enter(identity_end);
        let source = std::fs::canonicalize(source)?;
        let root = project.unwrap_or_else(|| source.parent().expect("canonical source parent"));
        let (_, endpoint) = existing(root)?;
        anyhow::ensure!(
            endpoint.address.ip().is_loopback(),
            "nonlocal semantic owner"
        );
        let identity = compatibility()?;
        let end = identity_end.min(Instant::now() + DISCOVERY);
        let remaining = end
            .checked_duration_since(Instant::now())
            .context("semantic discovery expired")?;
        let stream = TcpStream::connect_timeout(&endpoint.address, remaining)?;
        stream.set_nodelay(true)?;
        let mut peer = publication::Deadline::new(&stream, end)?;
        write_frame(
            &mut peer,
            &Hello {
                token: endpoint.token,
                compatibility: identity,
                publication_end: None,
            },
        )?;
        anyhow::ensure!(
            matches!(
                read_limited(&mut peer, 4096)?,
                Reply::Hello { compatible: true }
            ),
            "incompatible semantic owner"
        );
        let config = service::Config::client();
        let expires = std::time::SystemTime::now() + peer.remaining()?;
        write_frame(
            &mut peer,
            &super::Request::Semantic(Box::new(Request {
                payload,
                expires,
                config,
                options: CompilerOptions::debug().resolve_environment(),
            })),
        )?;
        anyhow::ensure!(
            matches!(read_limited(&mut peer, 4096)?, Reply::SemanticReady),
            "semantic owner busy"
        );
        stream.set_read_timeout(Some(TRANSPORT_TIMEOUT))?;
        stream.set_write_timeout(Some(TRANSPORT_TIMEOUT))?;
        Ok((stream, config))
    })();
    let (mut stream, config) = match discovery {
        Ok(connection) => connection,
        Err(error) => {
            crate::query_stats::query_cache(|| format!("semantic owner unavailable: {error:#}"));
            return Ok(None);
        }
    };
    write_frame(&mut stream, &true)?;
    // Once admitted, errors are command failures: replaying locally after output
    // starts would duplicate bytes or apply a transaction twice.
    let mut service_client = service::Client::new(config);
    loop {
        let (pending, reply) = receive_with_client(&mut stream, None, &mut service_client)?;
        pending.emit(&mut crate::diagnostics::HumanEmitter)?;
        match reply {
            Reply::SemanticOutput { error, bytes } => {
                if error {
                    io::stderr().lock().write_all(&bytes)?;
                } else {
                    if let Err(error) = io::stdout().lock().write_all(&bytes) {
                        if direct {
                            writeln!(io::stderr().lock(), "{error}")?;
                            return Ok(Some(2));
                        }
                        return Err(error.into());
                    }
                }
            }
            Reply::SemanticDone(code) => return Ok(Some(code)),
            Reply::Done(Some(error)) => anyhow::bail!(error),
            _ => anyhow::bail!("invalid semantic response"),
        }
    }
}
// Same enum-variant wire shape as Reply, borrowing the caller's bounded
// chunk rather than allocating and copying an owned Vec for each frame.
#[derive(Serialize)]
enum OutputFrame<'a> {
    SemanticOutput {
        error: bool,
        #[serde(serialize_with = "bytes::serialize")]
        bytes: &'a [u8],
    },
}

struct Output {
    stream: TcpStream,
    error: bool,
}
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(32 * 1024);
        if count != 0 {
            write_frame(
                &mut self.stream,
                &OutputFrame::SemanticOutput {
                    error: self.error,
                    bytes: &bytes[..count],
                },
            )?;
        }
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}
pub(super) fn serve(
    stream: &mut TcpStream,
    cache: &mut crate::SemanticCache,
    request: Request,
) -> Result<()> {
    let Some(handler) = HANDLER.get() else {
        return write_frame(stream, &Reply::LocalDriver).map_err(Into::into);
    };
    if std::time::SystemTime::now() >= request.expires {
        return Ok(());
    }
    write_frame(stream, &Reply::SemanticReady)?;
    stream.set_read_timeout(Some(DISCOVERY))?;
    anyhow::ensure!(read_frame::<bool>(stream)?, "semantic request not started");
    stream.set_read_timeout(Some(TRANSPORT_TIMEOUT))?;
    cache.configure(request.options)?;
    let _route = route(stream, request.config)?;
    let _log = crate::query_stats::Output::enter(Log(stream.try_clone()?));
    let mut output = io::BufWriter::with_capacity(
        32 * 1024,
        Output {
            stream: stream.try_clone()?,
            error: false,
        },
    );
    let mut errors = io::BufWriter::with_capacity(
        32 * 1024,
        Output {
            stream: stream.try_clone()?,
            error: true,
        },
    );
    let result = handler(request.payload, cache, &mut output, &mut errors);
    let code = match result {
        Ok(code) => code,
        Err(error) => {
            writeln!(errors, "Error: {error:#}")?;
            1
        }
    };
    output.flush()?;
    errors.flush()?;
    write_frame(stream, &Reply::SemanticDone(code))?;
    Ok(())
}

pub(super) mod bytes {
    use serde::{
        Deserializer, Serializer,
        de::{Error, Visitor},
    };
    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        struct Bytes;
        impl Visitor<'_> for Bytes {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bounded output bytes")
            }
            fn visit_bytes<E: Error>(self, value: &[u8]) -> Result<Vec<u8>, E> {
                self.visit_byte_buf(value.to_vec())
            }
            fn visit_byte_buf<E: Error>(self, value: Vec<u8>) -> Result<Vec<u8>, E> {
                if value.len() > 32768 {
                    return Err(E::custom("oversized semantic output"));
                }
                Ok(value)
            }
        }
        deserializer.deserialize_byte_buf(Bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn handler(
        _: serde_json::Value,
        _: &mut crate::SemanticCache,
        _: &mut dyn Write,
        _: &mut dyn Write,
    ) -> Result<i32> {
        CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("hang guard");
        (client, server)
    }
    #[test]
    fn semantic_borrowed_output_frames_match_owned_wire_bytes() {
        for length in [0, 1, 127, 128, 32768] {
            let bytes = (0..length)
                .map(|index| (index % 256) as u8)
                .collect::<Vec<_>>();
            for error in [false, true] {
                let mut owned = Vec::new();
                let mut borrowed = Vec::new();
                write_frame(
                    &mut owned,
                    &Reply::SemanticOutput {
                        error,
                        bytes: bytes.clone(),
                    },
                )
                .unwrap();
                write_frame(
                    &mut borrowed,
                    &OutputFrame::SemanticOutput {
                        error,
                        bytes: &bytes,
                    },
                )
                .unwrap();
                assert_eq!(owned, borrowed);
                let Reply::SemanticOutput {
                    error: decoded_error,
                    bytes: decoded,
                } = read_frame(&mut borrowed.as_slice()).unwrap()
                else {
                    panic!("output variant");
                };
                assert_eq!(decoded_error, error);
                assert_eq!(decoded, bytes);
            }
        }
    }

    #[test]
    fn semantic_service_sequence_survives_interleaved_output_frames() {
        let config = service::Config::client();
        let nonce = serde_json::to_value(config).unwrap()["nonce"].clone();
        let (mut client, mut server) = pair();
        server
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let task = std::thread::spawn(move || {
            for sequence in 1..=3u64 {
                // Policy inspection neither starts a solver nor writes artifacts.
                // Its success/error payload is immaterial to sequence admission.
                let call: service::Call = serde_json::from_value(serde_json::json!({
                    "nonce":nonce,"id":7,"sequence":sequence,"action":{"Policy":null}
                }))
                .unwrap();
                write_frame(&mut server, &Reply::Service(call)).unwrap();
                let reply: service::Return = read_frame(&mut server).unwrap();
                assert_eq!(serde_json::to_value(reply).unwrap()["sequence"], sequence);
                write_frame(
                    &mut server,
                    &OutputFrame::SemanticOutput {
                        error: sequence % 2 == 0,
                        bytes: b"row\n",
                    },
                )
                .unwrap();
            }
            write_frame(&mut server, &Reply::SemanticDone(0)).unwrap();
        });
        let mut service_client = service::Client::new(config);
        for sequence in 1..=3u64 {
            let (_, reply) = receive_with_client(&mut client, None, &mut service_client).unwrap();
            let Reply::SemanticOutput { error, bytes } = reply else {
                panic!("interleaved output");
            };
            assert_eq!(error, sequence % 2 == 0);
            assert_eq!(bytes, b"row\n");
        }
        assert!(matches!(
            receive_with_client(&mut client, None, &mut service_client)
                .unwrap()
                .1,
            Reply::SemanticDone(0)
        ));
        task.join().unwrap();
    }

    #[test]
    fn semantic_transport_streams_bounded_frames_without_output_accumulation() {
        let (mut client, server) = pair();
        let task = std::thread::spawn(move || {
            let mut output = Output {
                stream: server,
                error: false,
            };
            for n in 0..128u8 {
                output.write_all(&vec![n; 65537]).expect("write");
            }
        });
        let mut total = 0;
        for n in 0..128u8 {
            let mut count = 0;
            while count < 65537 {
                let Reply::SemanticOutput { error, bytes } =
                    read_frame(&mut client).expect("frame")
                else {
                    panic!("output frame");
                };
                assert!(!error);
                assert!(bytes.len() <= 32768);
                assert!(bytes.iter().all(|byte| *byte == n));
                count += bytes.len();
            }
            assert_eq!(count, 65537);
            total += count;
        }
        task.join().expect("writer");
        assert_eq!(total, 128 * 65537);
    }
    #[test]
    fn semantic_transport_requires_client_start_before_execution() {
        register(handler);
        let (mut client, mut server) = pair();
        let task = std::thread::spawn(move || {
            serve(
                &mut server,
                &mut crate::SemanticCache::default(),
                Request {
                    payload: serde_json::Value::Null,
                    expires: std::time::SystemTime::now() + Duration::from_secs(10),
                    config: service::Config::client(),
                    options: CompilerOptions::debug(),
                },
            )
        });
        assert!(matches!(
            read_frame(&mut client).expect("ready"),
            Reply::SemanticReady
        ));
        drop(client);
        assert!(task.join().expect("server").is_err());
        assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    }
}
