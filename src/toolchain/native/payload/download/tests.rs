use super::*;
use crate::toolchain::native::{digest, payload};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

struct Server {
    address: SocketAddr,
    certificate: Vec<u8>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Vec<String>>>,
}

impl Server {
    fn new(reply: impl Fn(&str) -> Vec<u8> + Send + 'static) -> Self {
        let key = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let certificate = key.cert.der().to_vec();
        let tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![key.cert.der().clone()],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()).into(),
            )
            .unwrap();
        let tls = Arc::new(tls);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut requests = Vec::new();
            loop {
                let (socket, _) = listener.accept().unwrap();
                if stopped.load(Ordering::Acquire) {
                    return requests;
                }
                // Hang guards only; synchronization is socket I/O plus join.
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let connection = rustls::ServerConnection::new(tls.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                let mut header = Vec::new();
                let mut byte = [0];
                while !header.ends_with(b"\r\n\r\n") && header.len() < 16384 {
                    if stream.read_exact(&mut byte).is_err() {
                        break; // Certificate rejection is an expected test case.
                    }
                    header.push(byte[0]);
                }
                if !header.ends_with(b"\r\n\r\n") {
                    continue;
                }
                let header = String::from_utf8(header).unwrap();
                let path = header.split_whitespace().nth(1).unwrap().to_owned();
                let response = reply(&path);
                requests.push(path);
                // Clients can close on an HTTP error or deadline before the
                // server finishes writing. Success tests verify received bytes.
                let _ = stream.write_all(&response);
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        });
        Self {
            address,
            certificate,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("https://localhost:{}/artifact", self.address.port())
    }

    fn agent(&self) -> ureq::Agent {
        self.agent_with_timeout(config().timeouts().global)
    }

    fn agent_with_timeout(&self, timeout: Option<Duration>) -> ureq::Agent {
        test_agent(
            ureq::tls::RootCerts::new_with_certs(&[ureq::tls::Certificate::from_der(
                &self.certificate,
            )
            .to_owned()]),
            timeout,
        )
    }

    fn finish(&mut self) -> Vec<String> {
        self.stop.store(true, Ordering::Release);
        TcpStream::connect(self.address).unwrap();
        self.thread.take().unwrap().join().unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.finish();
        }
    }
}

fn test_agent(roots: ureq::tls::RootCerts, timeout: Option<Duration>) -> ureq::Agent {
    // Copy production policy, replacing trust/proxy settings for loopback.
    let policy = config();
    ureq::Agent::config_builder()
        .https_only(policy.https_only())
        .max_redirects(policy.max_redirects())
        .timeout_global(timeout)
        .proxy(None)
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
        .build()
        .new_agent()
}

struct Cache(std::path::PathBuf);
impl Cache {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "willow-https-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn fetch(&self, agent: &ureq::Agent, url: &str, hash: &str) -> Result<std::path::PathBuf> {
        payload::fetch_with(&self.0, url, hash, false, |output| {
            transfer(agent, url, output)
        })
    }

    fn assert_empty(&self, hash: &str) {
        assert_eq!(
            std::fs::read_dir(self.0.join(".willow/native").join(hash))
                .unwrap()
                .count(),
            0
        );
    }
}
impl Drop for Cache {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn response(body: &[u8]) -> Vec<u8> {
    let mut result = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    result.extend_from_slice(body);
    result
}

#[test]
fn https_download_without_curl() {
    const CHILD: &str = "WILLOW_HTTPS_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "toolchain::native::payload::download::tests::https_download_without_curl",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    assert_eq!(std::env::var_os("PATH").unwrap(), "");
    for size in [0, 1, 65536, 262144] {
        let bytes: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
        let hash = digest(&bytes);
        let reply = response(&bytes);
        let mut server = Server::new(move |_| reply.clone());
        let cache = Cache::new();
        let path = cache.fetch(&server.agent(), &server.url(), &hash).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        // Both warm online and offline reads must succeed after the server exits.
        assert_eq!(server.finish(), ["/artifact"]);
        assert_eq!(
            payload::fetch(&cache.0, &server.url(), &hash, false).unwrap(),
            path
        );
        assert_eq!(
            payload::fetch(&cache.0, &server.url(), &hash, true).unwrap(),
            path
        );
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }
}

#[test]
fn https_redirect_and_chunked_body() {
    let mut server = Server::new(|path| {
        if path == "/artifact" {
            b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        } else {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_vec()
        }
    });
    let cache = Cache::new();
    let path = cache
        .fetch(&server.agent(), &server.url(), &digest(b"abcde"))
        .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"abcde");
    assert_eq!(server.finish(), ["/artifact", "/final"]);
}

#[test]
fn https_failures_leave_no_cache_and_report_cause() {
    let hash = digest(b"complete");
    for (reply, diagnostic) in [
        ("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n", "404"),
        (
            "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n",
            "503",
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial",
            "reading/writing payload",
        ),
        (
            "HTTP/1.1 302 Found\r\nLocation: http://localhost/untrusted\r\nContent-Length: 0\r\n\r\n",
            "https only",
        ),
        (
            "HTTP/1.1 302 Found\r\nLocation: file:///untrusted\r\nContent-Length: 0\r\n\r\n",
            "native_fetch_failed",
        ),
        ("invalid HTTP\r\n\r\n", "native_fetch_failed"),
    ] {
        let server = Server::new(move |_| reply.as_bytes().to_vec());
        let cache = Cache::new();
        let url = server.url();
        let error = cache
            .fetch(&server.agent(), &url, &hash)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("native_fetch_failed")
                && error.contains(&url)
                && error.contains(diagnostic),
            "{error}"
        );
        cache.assert_empty(&hash);
    }
}

#[test]
fn https_redirect_loop_is_bounded() {
    let mut server = Server::new(|_| {
        b"HTTP/1.1 302 Found\r\nLocation: /artifact\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
    });
    let cache = Cache::new();
    let hash = digest(b"complete");
    let error = cache
        .fetch(&server.agent(), &server.url(), &hash)
        .unwrap_err()
        .to_string();
    assert!(error.contains("redirect"), "{error}");
    assert_eq!(server.finish().len(), 11);
    cache.assert_empty(&hash);
}

#[test]
fn https_digest_mismatch_discards_payload() {
    let server = Server::new(|_| response(b"tampered"));
    let cache = Cache::new();
    let hash = digest(b"complete");
    let error = cache
        .fetch(&server.agent(), &server.url(), &hash)
        .unwrap_err()
        .to_string();
    assert!(error.contains("native_digest_mismatch"), "{error}");
    cache.assert_empty(&hash);
}

#[test]
fn https_content_encoding_preserves_pinned_bytes() {
    let bytes = b"raw encoded artifact bytes";
    let server = Server::new(move |_| {
        let mut reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        ).into_bytes();
        reply.extend_from_slice(bytes);
        reply
    });
    let cache = Cache::new();
    let path = cache
        .fetch(&server.agent(), &server.url(), &digest(bytes))
        .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[test]
fn https_wrong_certificate_hostname_is_rejected() {
    let server = Server::new(|_| response(b"complete"));
    let cache = Cache::new();
    let hash = digest(b"complete");
    let url = server.url().replace("localhost", "127.0.0.1");
    let error = cache
        .fetch(&server.agent(), &url, &hash)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("native_fetch_failed") && error.contains("certificate"),
        "{error}"
    );
    cache.assert_empty(&hash);
}

#[test]
fn https_untrusted_certificate_is_rejected() {
    let server = Server::new(|_| response(b"complete"));
    let cache = Cache::new();
    let hash = digest(b"complete");
    let error = cache
        .fetch(
            &test_agent(ureq::tls::RootCerts::WebPki, config().timeouts().global),
            &server.url(),
            &hash,
        )
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("native_fetch_failed") && error.contains("certificate"),
        "{error}"
    );
    cache.assert_empty(&hash);
}

#[test]
fn https_connection_failure_and_offline_cache_miss() {
    // A bound but non-listening socket is not needed: a live listener speaking
    // no TLS closes immediately, deterministically producing a transport error.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "https://localhost:{}/artifact",
        listener.local_addr().unwrap().port()
    );
    let thread = std::thread::spawn(move || {
        drop(listener.accept().unwrap());
    });
    let cache = Cache::new();
    let hash = digest(b"complete");
    let error = cache
        .fetch(
            &test_agent(ureq::tls::RootCerts::WebPki, config().timeouts().global),
            &url,
            &hash,
        )
        .unwrap_err()
        .to_string();
    thread.join().unwrap();
    assert!(
        error.contains("native_fetch_failed") && error.contains(&url),
        "{error}"
    );
    cache.assert_empty(&hash);
    let error = payload::fetch(&cache.0, &url, &hash, true)
        .unwrap_err()
        .to_string();
    assert!(error.contains("native_cache_missing_offline"), "{error}");
}

#[test]
fn https_policy_keeps_deadline_and_rejects_plain_http() {
    let config = config();
    assert!(config.https_only());
    assert_eq!(config.timeouts().global, Some(Duration::from_secs(120)));
    let cache = Cache::new();
    let error =
        payload::fetch(&cache.0, "http://localhost/artifact", &digest(b"x"), false).unwrap_err();
    assert!(error.to_string().contains("native_unpinned_source"));
    assert!(!cache.0.join(".willow").exists());
}

#[test]
fn https_deadline_reports_timeout_and_removes_temporary_file() {
    let (release, wait) = std::sync::mpsc::channel();
    let server = Server::new(move |_| {
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        Vec::new()
    });
    let cache = Cache::new();
    let hash = digest(b"complete");
    // The timer is the behavior under test. The server waits for an explicit
    // signal, never a sleep, and is released even if the assertion fails.
    let result = cache.fetch(
        &server.agent_with_timeout(Some(Duration::from_millis(100))),
        &server.url(),
        &hash,
    );
    release.send(()).unwrap();
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("native_fetch_failed") && error.contains("timeout"),
        "{error}"
    );
    cache.assert_empty(&hash);
}
