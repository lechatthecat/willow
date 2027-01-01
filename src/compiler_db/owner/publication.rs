//! Optional producer side of the owner protocol. No election, no lock wait,
//! and no semantic response to compilation. Every exchange has an absolute
//! deadline, including a peer that sends an incomplete frame a byte at a time.
use super::*;
use crate::compiler_db::{inputs::CompilerInputs, persistent::completed, resident::transfer};

const EXCHANGE: Duration = Duration::from_millis(150);

pub(super) struct Deadline {
    stream: TcpStream,
    end: Instant,
    bytes: usize,
}
impl Deadline {
    pub(super) fn new(stream: &TcpStream, end: Instant) -> io::Result<Self> {
        Ok(Self {
            stream: stream.try_clone()?,
            end,
            bytes: 0,
        })
    }
    pub(super) fn reads(&self) -> crate::compiler_db::captured::PublicationReads {
        crate::compiler_db::captured::PublicationReads::enter(self.end)
    }
    pub(super) fn remaining(&self) -> io::Result<Duration> {
        self.end
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
    fn open(endpoint: &Endpoint, identity: &str, end: Instant) -> Result<Self> {
        anyhow::ensure!(endpoint.address.ip().is_loopback(), "nonlocal owner");
        let remaining = end
            .checked_duration_since(Instant::now())
            .context("publication expired")?;
        let publication_end = Some(std::time::SystemTime::now() + remaining);
        let stream = TcpStream::connect_timeout(&endpoint.address, remaining)?;
        stream.set_nodelay(true)?;
        let mut peer = Self {
            stream,
            end,
            bytes: 0,
        };
        write_frame(
            &mut peer,
            &Hello {
                token: endpoint.token.clone(),
                compatibility: identity.to_owned(),
                publication_end,
            },
        )?;
        anyhow::ensure!(
            matches!(
                read_limited(&mut peer, transfer::LIMIT as u64)?,
                Reply::Hello { compatible: true }
            ),
            "incompatible owner"
        );
        Ok(peer)
    }
}
impl Read for Deadline {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        let n = self.stream.read(bytes)?;
        self.bytes += n;
        Ok(n)
    }
}
impl Write for Deadline {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        let n = self.stream.write(bytes)?;
        self.bytes += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Producer and receiver share a host clock. Translate the sender's remaining
// budget once and cap it by the monotonic accept time, including queue delay.
pub(super) fn receiver_end(accepted: Instant, end: std::time::SystemTime) -> Instant {
    let now = Instant::now();
    let remaining = end
        .duration_since(std::time::SystemTime::now())
        .unwrap_or_default();
    (accepted + EXCHANGE).min(now + remaining.min(EXCHANGE))
}
pub(super) fn challenge(
    peer: &mut Deadline,
    digest: String,
) -> impl Fn(super::super::resident::check::PublicationPhase) -> Result<()> + '_ {
    let peer = std::cell::RefCell::new(peer);
    move |phase| {
        let mut peer = peer.borrow_mut();
        if matches!(
            phase,
            super::super::resident::check::PublicationPhase::Confirm
        ) {
            write_frame(&mut **peer, &Reply::Ready(digest.clone()))?;
            anyhow::ensure!(
                read_frame::<String>(&mut **peer)? == digest,
                "publication confirmation failed"
            );
        }
        peer.remaining()?;
        Ok(())
    }
}
pub(crate) struct Publication {
    endpoint: Endpoint,
    identity: String,
    plan: Option<transfer::Plan>,
}
impl Publication {
    pub(crate) fn begin(inputs: &CompilerInputs, map: &SourceMap) -> Option<Self> {
        if !willow_abi::settings::compiler_owner() {
            return None;
        }
        let root = inputs
            .query_cache_root
            .as_deref()
            .unwrap_or(&inputs.project_root);
        let end = Instant::now() + EXCHANGE;
        let _reads = crate::compiler_db::captured::PublicationReads::enter(end);
        let discovery = (|| -> Result<_> {
            let (_, endpoint) = existing(root)?;
            Ok((endpoint, compatibility()?))
        })();
        let (endpoint, identity) = match discovery {
            Ok(discovered) => discovered,
            Err(error) => {
                crate::query_stats::query_cache(|| format!("publication skipped: {error:#}"));
                return None;
            }
        };
        // An active cache already has a writer, even on a busy/mismatched
        // connection. Compilation still runs locally without a disk snapshot.
        let start = || -> Result<_> {
            let key = completed::Request::new(inputs, map)
                .context("uncacheable build")?
                .compile_key()?;
            let mut peer = Deadline::open(&endpoint, &identity, end)?;
            write_frame(&mut peer, &Request::Prepare(key))?;
            let Reply::Prepared(plan) = read_limited(&mut peer, transfer::LIMIT as u64)? else {
                anyhow::bail!("owner declined")
            };
            crate::query_stats::query_cache(|| {
                serde_json::json!({"publication_prepare_bytes":peer.bytes}).to_string()
            });
            plan.map(|p| *p)
                .context("owner declined publication preparation")
        };
        // Report a failed prepare like a failed publish, so every attempt
        // against a live owner leaves exactly one outcome in the stats.
        let plan = start().map(Some).unwrap_or_else(|error| {
            crate::query_stats::query_cache(|| format!("publication skipped: {error:#}"));
            None
        });
        Some(Self {
            plan,
            endpoint,
            identity,
        })
    }
    pub(crate) fn requested(&self) -> bool {
        self.plan.is_some()
    }
    fn prepare_record(
        frontend: &crate::Frontend,
        observed: &completed::Observations,
        plan: &transfer::Plan,
        end: Instant,
    ) -> Result<(String, String)> {
        let _reads = crate::compiler_db::captured::PublicationReads::enter(end);
        let record = transfer::encode(frontend, observed, plan, transfer::LIMIT)?;
        let digest = transfer::envelope(plan, &record)?;
        Ok((record, digest))
    }

    pub(crate) fn finish(self, frontend: &crate::Frontend, observed: &completed::Observations) {
        let Some(plan) = self.plan else { return };
        let result = (|| -> Result<_> {
            let end = Instant::now() + EXCHANGE;
            let (record, digest) = Self::prepare_record(frontend, observed, &plan, end)?;
            let mut peer = Deadline::open(&self.endpoint, &self.identity, end)?;
            write_frame(
                &mut peer,
                &Request::Publish(Box::new(transfer::Update {
                    plan,
                    config: service::Config::client(),
                    digest: digest.clone(),
                    record,
                })),
            )?;
            let mut response: Reply = read_limited(&mut peer, transfer::LIMIT as u64)?;
            if let Reply::Ready(binding) = response {
                anyhow::ensure!(digest == binding, "publication binding changed");
                anyhow::ensure!(
                    observed.service.confirm(&peer.stream, peer.end)?,
                    "stale publication solver"
                );
                write_frame(&mut peer, &digest)?;
                response = read_limited(&mut peer, transfer::LIMIT as u64)?;
            }
            let Reply::Published {
                accepted,
                bodies,
                regions,
                records,
            } = response
            else {
                anyhow::bail!("publication refused")
            };
            Ok(
                serde_json::json!({"publication":{"accepted":accepted,"bytes":peer.bytes,"records_sent":1,"typed_bodies_evaluated":bodies,"regions_checked":regions,"records_published":records}}),
            )
        })();
        crate::query_stats::query_cache(|| match result {
            Ok(log) => log.to_string(),
            Err(error) => format!("publication skipped: {error:#}"),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn publication_rejects_stale_partial_and_cross_generation_records_atomically() {
        let root = std::env::temp_dir().join(format!("willow-publication-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let directory = root.join("owner");
        let owner = initialize(&directory).unwrap();
        let source = root.join("main.wi");
        let path = source.to_str().unwrap();
        let original = "import provider; fn leaf(x:i64) -> i64 { return provider::value(x); } fn main() { println(leaf(1)); }";
        let changed = original.replace("value(x);", "value(x) + 1;");
        let provider = "pub fn value(x:i64) -> i64 { return x; }";
        fs::write(root.join("provider.wi"), provider).unwrap();
        fs::write(&source, original).unwrap();
        let options = CompilerOptions::debug();
        let session = || CompilerSession::new(path, "", &options, None);
        let mut revision = CheckingRevision::default();
        let mut sink = crate::diagnostics::HumanEmitter;
        revision.check_owner(&owner, session(), &mut sink).unwrap();
        fs::write(&source, &changed).unwrap();
        let (text, base, map, inputs) = session().frontend_inputs(&mut sink, false).unwrap();
        let key = completed::Request::new(&inputs, &map)
            .unwrap()
            .compile_key()
            .unwrap();
        assert!(
            revision
                .prepare("incompatible", 1, owner.generation())
                .unwrap()
                .is_none()
        );
        let plan = revision
            .prepare(&key, 1, owner.generation())
            .unwrap()
            .unwrap();
        let record = {
            let symbols = crate::semantic::ids::SymbolInterner::new();
            let _symbols = symbols.enter();
            let _ids = crate::parser::ast::NodeIdSession::enter();
            let trace = completed::Trace::enter(&map);
            let frontend =
                crate::run_frontend_revision(&text, &base, &map, inputs, &mut sink, None, None)
                    .unwrap();
            let observed = trace.finish();
            // An expired exchange stops before even identity comparison.
            // The successful compiler result remains usable and unchanged.
            let expired = Publication::prepare_record(&frontend, &observed, &plan, Instant::now())
                .unwrap_err();
            assert_eq!(
                expired.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::TimedOut
            );
            assert!(transfer::encode(&frontend, &observed, &plan, 8).is_err());
            transfer::encode(&frontend, &observed, &plan, transfer::LIMIT).unwrap()
        };
        let update = || transfer::Update {
            plan: plan.clone(),
            record: record.clone(),
            config: service::Config::client(),
            digest: transfer::envelope(&plan, &record).unwrap(),
        };
        let mut cut = update();
        cut.record.pop();
        assert!(revision.publish(&owner, cut, 1).unwrap().is_none());
        assert!(revision.publish(&owner, update(), 2).unwrap().is_none());
        fs::write(&source, changed.replace("+ 1", "+ 2")).unwrap();
        assert!(revision.publish(&owner, update(), 1).unwrap().is_none());
        fs::write(&source, &changed).unwrap();
        fs::write(
            root.join("provider.wi"),
            provider.replace("return x;", "return x + 1;"),
        )
        .unwrap();
        assert!(revision.publish(&owner, update(), 1).unwrap().is_none());
        fs::write(root.join("provider.wi"), provider).unwrap();
        let second = initialize(&root.join("other-owner")).unwrap();
        assert!(revision.publish(&second, update(), 1).unwrap().is_none());
        drop(second);
        // Expiry at the final guard, after successful confirmation and
        // local source/discovery validation, may not consume the revision.
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut producer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (receiver, _) = listener.accept().unwrap();
        let digest = update().digest;
        write_frame(&mut producer, &digest).unwrap();
        let exchange = std::cell::RefCell::new(
            Deadline::new(&receiver, Instant::now() + TRANSPORT_TIMEOUT).unwrap(),
        );
        let confirmed = std::cell::Cell::new(false);
        let checked = std::cell::Cell::new(false);
        let expired = revision
            .publish_with(&owner, update(), 1, &|phase| {
                use crate::compiler_db::resident::check::PublicationPhase;
                let mut peer = exchange.borrow_mut();
                if matches!(phase, PublicationPhase::Install) {
                    assert!(confirmed.get());
                    peer.end = Instant::now();
                    checked.set(true);
                }
                challenge(&mut peer, digest.clone())(phase)?;
                confirmed.set(true);
                Ok(())
            })
            .unwrap();
        assert!(confirmed.get() && checked.get() && expired.is_none());
        assert!(matches!(read_frame(&mut producer).unwrap(),Reply::Ready(s) if s==digest));
        // Restoring the observations admits the original complete update.
        // Replaying it against the new workspace revision must fail.
        let (bodies, regions, records) = revision.publish(&owner, update(), 1).unwrap().unwrap();
        assert_eq!(bodies, 0);
        assert!(regions >= 1 && records == regions);
        assert!(revision.publish(&owner, update(), 1).unwrap().is_none());
        drop((owner, revision));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_encoding_declines_streaming_artifacts_without_a_transport_race() {
        // Exercise the real producer encoder with an authentic owner plan,
        // without making admission depend on the optional 150ms handshake.
        // The small positive control must encode; the large one must refuse.
        for locals in [0, 512] {
            let root = std::env::temp_dir().join(format!(
                "willow-publication-artifact-{}-{locals}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let owner = initialize(&root.join("owner")).unwrap();
            let source = root.join("main.wi");
            let declarations: String = (0..locals).map(|i| format!("let local{i}={i};")).collect();
            let text = |value| {
                format!(
                    "fn leaf()->i64{{{declarations}return {value};}}fn main(){{println(leaf());}}"
                )
            };
            let options = CompilerOptions::debug();
            let session = || CompilerSession::new(source.to_str().unwrap(), "", &options, None);
            let mut revision = CheckingRevision::default();
            let mut sink = crate::diagnostics::HumanEmitter;
            fs::write(&source, text(1)).unwrap();
            revision.check_owner(&owner, session(), &mut sink).unwrap();
            fs::write(&source, text(42)).unwrap();
            let (text, base, map, inputs) = session().frontend_inputs(&mut sink, false).unwrap();
            let key = completed::Request::new(&inputs, &map)
                .unwrap()
                .compile_key()
                .unwrap();
            let plan = revision
                .prepare(&key, 1, owner.generation())
                .unwrap()
                .unwrap();
            {
                let symbols = crate::semantic::ids::SymbolInterner::new();
                let _symbols = symbols.enter();
                let _ids = crate::parser::ast::NodeIdSession::enter();
                let trace = completed::Trace::enter(&map);
                let frontend =
                    crate::run_frontend_revision(&text, &base, &map, inputs, &mut sink, None, None)
                        .unwrap();
                let observed = trace.finish();
                let result = transfer::encode(&frontend, &observed, &plan, transfer::LIMIT);
                if locals == 0 {
                    assert!(!result.unwrap().is_empty());
                } else {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "artifact requires streaming decode"
                    );
                }
                // Refusal leaves the completed frontend's artifacts available
                // to the authoritative compilation path, including streaming.
                let function = frontend
                    .program
                    .items
                    .iter()
                    .find_map(|item| match item {
                        crate::parser::ast::Item::Function(function)
                            if function.name == plan.name =>
                        {
                            Some(function)
                        }
                        _ => None,
                    })
                    .expect("planned function missing");
                let typed = frontend.db.typed_bodies.read(function.body.id).unwrap();
                drop(typed);
            }
            revision.check_owner(&owner, session(), &mut sink).unwrap();
            drop((owner, revision));
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn publication_expires_inside_reader_and_discovery_queues() {
        use crate::compiler_db::captured::{DISCOVERY_VISITS, PublicationReads, READER_VISITS};
        use crate::compiler_db::resident::check::PublicationPhase;
        use std::cell::Cell;

        for (layout, size) in [(false, 64), (false, 256), (true, 128), (true, 2048)] {
            let root = std::env::temp_dir()
                .join(format!("willow-work-expiry-{}-{size}", std::process::id()));
            fs::create_dir(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let owner = initialize(&root.join("owner")).unwrap();
            let mut text = String::from(
                "fn h(x:i64)->i64{return x;}fn mid()->i64{return h(1)+1;}fn main(){println(mid());}\n",
            );
            let source = if layout {
                fs::write(root.join("project.toml"),
                    "[project]\nname=\"project\"\nversion=\"0.1.0\"\n[willow]\nmanifest-version=1\n"
                ).unwrap();
                let nested = root.join("src/sub");
                fs::create_dir_all(&nested).unwrap();
                for i in 0..size {
                    fs::write(nested.join(format!("{i}.txt")), "").unwrap();
                }
                root.join("src/main.wi")
            } else {
                for i in 0..size {
                    text.push_str(&format!("@pure fn read_{i}()->i64{{return mid();}}\n"));
                }
                root.join("main.wi")
            };
            let options = CompilerOptions::debug();
            let session = || {
                CompilerSession::new(
                    source.to_str().unwrap(),
                    "",
                    &options,
                    layout.then(|| root.clone()),
                )
            };
            let mut revision = CheckingRevision::default();
            let mut sink = crate::diagnostics::HumanEmitter;
            fs::write(&source, &text).unwrap();
            revision.check_owner(&owner, session(), &mut sink).unwrap();
            fs::write(&source, text.replace("return x;", "return x+1;")).unwrap();
            let (text, base, map, inputs) = session().frontend_inputs(&mut sink, false).unwrap();
            let key = completed::Request::new(&inputs, &map)
                .unwrap()
                .compile_key()
                .unwrap();
            let plan = revision
                .prepare(&key, 1, owner.generation())
                .unwrap()
                .unwrap();
            let record = {
                let symbols = crate::semantic::ids::SymbolInterner::new();
                let _symbols = symbols.enter();
                let _ids = crate::parser::ast::NodeIdSession::enter();
                let trace = completed::Trace::enter(&map);
                let frontend =
                    crate::run_frontend_revision(&text, &base, &map, inputs, &mut sink, None, None)
                        .unwrap();
                transfer::encode(&frontend, &trace.finish(), &plan, transfer::LIMIT).unwrap()
            };
            let update = || transfer::Update {
                plan: plan.clone(),
                record: record.clone(),
                config: service::Config::client(),
                digest: transfer::envelope(&plan, &record).unwrap(),
            };
            let confirmed = Cell::new(false);
            let visits = if layout {
                &DISCOVERY_VISITS
            } else {
                &READER_VISITS
            };
            let result = {
                let _budget = PublicationReads::enter(Instant::now() + TRANSPORT_TIMEOUT);
                visits.set(Some(0));
                revision.publish_with(&owner, update(), 1, &|phase| {
                    assert!(matches!(phase, PublicationPhase::Confirm));
                    assert_eq!(visits.get(), Some(0));
                    confirmed.set(true);
                    Ok(())
                })
            };
            assert_eq!(visits.replace(None), Some(8));
            assert_eq!(confirmed.get(), layout);
            assert!(result.ok().flatten().is_none());
            // The very same generation and revision must still accept the
            // complete record. A consumed epoch or partial install fails here.
            let (typed, checked, published) =
                revision.publish(&owner, update(), 1).unwrap().unwrap();
            assert_eq!(typed, 0);
            assert_eq!(checked, published);
            if !layout {
                assert!(checked >= size);
            }
            assert!(revision.publish(&owner, update(), 1).unwrap().is_none());
            revision.check_owner(&owner, session(), &mut sink).unwrap();
            drop((owner, revision));
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn publication_receipt_preserves_connect_and_queue_deadlines() {
        let now = Instant::now();
        let wall = std::time::SystemTime::now();
        assert!(receiver_end(now, wall) <= Instant::now());
        assert!(receiver_end(now - EXCHANGE, wall + EXCHANGE) <= now);
        assert!(receiver_end(now, wall + TRANSPORT_TIMEOUT) <= now + EXCHANGE);
    }

    #[test]
    fn publication_declines_busy_disconnected_and_incompatible_peers() {
        for state in ["busy", "disconnected", "incompatible"] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let endpoint = Endpoint {
                address: listener.local_addr().unwrap(),
                token: "test".into(),
                pid: 0,
            };
            let (resume, wait) = mpsc::channel();
            let peer = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _: Hello = read_frame(&mut stream).unwrap();
                match state {
                    "busy" => wait.recv_timeout(ELECTION_TIMEOUT).unwrap(),
                    "incompatible" => {
                        write_frame(&mut stream, &Reply::Hello { compatible: false }).unwrap()
                    }
                    _ => {}
                }
            });
            assert!(Deadline::open(&endpoint, "producer", Instant::now() + EXCHANGE).is_err());
            if state == "busy" {
                resume.send(()).unwrap();
            }
            peer.join().unwrap();
        }
    }
}
