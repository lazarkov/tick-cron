//! Shared test fixtures (port of fakes_test.go and the engine fixture).
use crate::Clock;
use crate::engine::{Engine, EngineConfig};
use crate::memstore::MemStore;
use crate::notify::{BoxFuture, Notification, Notifier, NotifyError};
use crate::schedule::every_sched;
use crate::store::Store;
use jiff::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tick_api::{Alert, AlertKind, JobSpec, Run, RunStatus};
use tokio_util::sync::CancellationToken;

/// 2026-03-01T03:00:00Z.
pub fn t0() -> Timestamp {
    "2026-03-01T03:00:00Z".parse().unwrap()
}

pub fn mins(n: i64) -> SignedDuration {
    SignedDuration::from_mins(n)
}

pub fn hours(n: i64) -> SignedDuration {
    SignedDuration::from_hours(n)
}

pub fn secs(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

/// A settable clock.
#[derive(Clone)]
pub struct FakeClock(Arc<Mutex<Timestamp>>);

impl FakeClock {
    pub fn new(t: Timestamp) -> Self {
        FakeClock(Arc::new(Mutex::new(t)))
    }
    pub fn set(&self, t: Timestamp) {
        *self.0.lock().unwrap() = t;
    }
    pub fn clock(&self) -> Clock {
        let c = self.0.clone();
        Arc::new(move || *c.lock().unwrap())
    }
}

/// A notifier that remembers what it was asked to send.
#[derive(Default)]
pub struct Recorder {
    got: Mutex<Vec<Notification>>,
    pub err: Mutex<Option<String>>,
}

impl Recorder {
    pub fn all(&self) -> Vec<Notification> {
        self.got.lock().unwrap().clone()
    }
    pub fn reset(&self) {
        self.got.lock().unwrap().clear();
    }
}

impl Notifier for Recorder {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        self.got.lock().unwrap().push(n.clone());
        let err = self.err.lock().unwrap().clone();
        Box::pin(async move { err.map_or(Ok(()), |e| Err(NotifyError(e))) })
    }
}

pub struct EngineFixture {
    pub store: Arc<MemStore>,
    pub rec: Arc<Recorder>,
    pub eng: Arc<Engine>,
    pub clock: FakeClock,
}

impl EngineFixture {
    pub fn new(jobs: &[JobSpec]) -> Self {
        let clock = FakeClock::new(t0());
        let store = Arc::new(MemStore::new(Some(clock.clock())));
        let rec = Arc::new(Recorder::default());
        let mut cfg = EngineConfig::new(store.clone(), Arc::new(every_sched));
        cfg.notifier = Some(rec.clone());
        cfg.clock = Some(clock.clock());
        let eng = Arc::new(Engine::new(cfg));
        if let Some(j) = jobs.first() {
            store.upsert_jobs_diff(&j.host, jobs, t0()).unwrap();
        }
        EngineFixture {
            store,
            rec,
            eng,
            clock,
        }
    }

    pub async fn eval(&self, at: Timestamp) {
        self.eng
            .evaluate(at, &CancellationToken::new())
            .await
            .unwrap_or_else(|e| panic!("evaluate({at}): {e}"));
    }

    pub async fn put(&self, r: &Run) {
        self.store.put_run(r).unwrap();
        self.eng.observe_run(r).await.unwrap();
    }

    pub fn open(&self) -> HashMap<AlertKind, Alert> {
        self.store
            .alerts(true)
            .unwrap()
            .into_iter()
            .map(|a| (a.kind, a))
            .collect()
    }
}

pub fn annotations(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
    kv.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn hourly(ann: &[(&str, &str)]) -> JobSpec {
    JobSpec {
        id: "web1:backup".into(),
        host: "web1".into(),
        name: "backup".into(),
        schedule: "every 1h".into(),
        annotations: annotations(ann),
        ..Default::default()
    }
}

pub fn bare_run(id: &str, job: &str, started: Timestamp, status: RunStatus) -> Run {
    Run {
        id: id.into(),
        job_id: job.into(),
        host: String::new(),
        scheduled: None,
        started,
        finished: None,
        status,
        exit_code: 0,
        attempt: 0,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    }
}

pub fn succeeded(id: &str, start: Timestamp, d: SignedDuration) -> Run {
    Run {
        host: "web1".into(),
        scheduled: Some(start),
        finished: Some(start + d),
        attempt: 1,
        ..bare_run(id, "web1:backup", start, RunStatus::Succeeded)
    }
}

pub fn started(id: &str, start: Timestamp) -> Run {
    Run {
        host: "web1".into(),
        scheduled: Some(start),
        ..bare_run(id, "web1:backup", start, RunStatus::Started)
    }
}

/// An HTTP webhook receiver on 127.0.0.1:0 that fails the first `fail` requests with `code`.
/// It lives as long as the test's tokio runtime.
pub struct Hook {
    pub url: String,
    pub calls: Arc<std::sync::atomic::AtomicUsize>,
    pub bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    pub bad_content_type: Arc<std::sync::atomic::AtomicBool>,
}

impl Hook {
    pub async fn start(fail: usize, code: u16) -> Hook {
        use axum::http::StatusCode;
        use std::sync::atomic::Ordering;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bad_ct = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (c, b, ct) = (calls.clone(), bodies.clone(), bad_ct.clone());
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let (c, b, ct) = (c.clone(), b.clone(), ct.clone());
            async move {
                let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                if req
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    != Some("application/json")
                {
                    ct.store(true, Ordering::SeqCst);
                }
                let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                if n <= fail {
                    return (StatusCode::from_u16(code).unwrap(), "nope").into_response();
                }
                b.lock().unwrap().push(body.to_vec());
                StatusCode::OK.into_response()
            }
        });
        let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", ln.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(ln, app).await.ok() });
        Hook {
            url,
            calls,
            bodies,
            bad_content_type: bad_ct,
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn last<T: serde::de::DeserializeOwned>(&self) -> T {
        let b = self.bodies.lock().unwrap();
        serde_json::from_slice(b.last().expect("no delivery")).unwrap()
    }
}

use axum::response::IntoResponse;

/// A `SleepFn` that records the requested waits and returns at once.
pub fn recording_sleep() -> (crate::notify::SleepFn, Arc<Mutex<Vec<std::time::Duration>>>) {
    let rec = Arc::new(Mutex::new(Vec::new()));
    let r = rec.clone();
    let f: crate::notify::SleepFn = Arc::new(move |d, _cancel| {
        r.lock().unwrap().push(d);
        Box::pin(async { Ok(()) })
    });
    (f, rec)
}

/// One message received by [`FakeSmtp`].
#[derive(Debug, Clone, Default)]
pub struct Mail {
    /// The `AUTH` line, if the client authenticated.
    pub auth: String,
    pub from: String,
    pub rcpts: Vec<String>,
    pub data: String,
    /// Whether the message arrived over TLS ([`TlsSmtp`] only).
    pub tls: bool,
}

/// A minimal SMTP server on 127.0.0.1:0 (no TLS). `MAIL FROM` is answered with the codes in
/// `mail_codes` in turn (then 250), so tests can force 4xx/5xx replies.
pub struct FakeSmtp {
    pub port: u16,
    pub mails: Arc<Mutex<Vec<Mail>>>,
    pub attempts: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeSmtp {
    pub async fn start(mail_codes: &[u16], advertise_auth: bool) -> FakeSmtp {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = ln.local_addr().unwrap().port();
        let mails = Arc::new(Mutex::new(Vec::new()));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let codes = Arc::new(Mutex::new(mail_codes.to_vec()));
        let (m, a) = (mails.clone(), attempts.clone());
        tokio::spawn(async move {
            while let Ok((sock, _)) = ln.accept().await {
                let (m, a, codes) = (m.clone(), a.clone(), codes.clone());
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut r = BufReader::new(r);
                    let mut cur = Mail::default();
                    let _ = w.write_all(b"220 fake ESMTP\r\n").await;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let cmd = line.trim_end().to_string();
                        let up = cmd.to_ascii_uppercase();
                        let reply: String = if up.starts_with("EHLO") || up.starts_with("HELO") {
                            if advertise_auth {
                                "250-fake\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n".into()
                            } else {
                                "250-fake\r\n250 8BITMIME\r\n".into()
                            }
                        } else if up.starts_with("AUTH") {
                            cur.auth = cmd.clone();
                            "235 2.7.0 ok\r\n".into()
                        } else if up.starts_with("MAIL FROM") {
                            a.fetch_add(1, Ordering::SeqCst);
                            let code = {
                                let mut c = codes.lock().unwrap();
                                if c.is_empty() { 250 } else { c.remove(0) }
                            };
                            cur.from = cmd[10..].to_string();
                            format!("{code} mail\r\n")
                        } else if up.starts_with("RCPT TO") {
                            cur.rcpts.push(cmd[8..].to_string());
                            "250 rcpt\r\n".into()
                        } else if up == "DATA" {
                            let _ = w.write_all(b"354 go\r\n").await;
                            let mut data = String::new();
                            loop {
                                line.clear();
                                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                                    return;
                                }
                                if line == ".\r\n" {
                                    break;
                                }
                                data += &line;
                            }
                            cur.data = data;
                            m.lock().unwrap().push(std::mem::take(&mut cur));
                            "250 queued\r\n".into()
                        } else if up == "QUIT" {
                            let _ = w.write_all(b"221 bye\r\n").await;
                            return;
                        } else if up == "RSET" || up == "NOOP" {
                            "250 ok\r\n".into()
                        } else {
                            "502 unknown\r\n".into()
                        };
                        if w.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        FakeSmtp {
            port,
            mails,
            attempts,
        }
    }

    pub fn mails(&self) -> Vec<Mail> {
        self.mails.lock().unwrap().clone()
    }
}

/// A test CA and a server certificate it issued, generated at test time.
pub struct TestPki {
    /// The CA certificate, PEM.
    pub ca_pem: String,
    pub server: Arc<tokio_rustls::rustls::ServerConfig>,
}

/// A fresh CA and a server certificate for `names` (DNS names or IP addresses).
pub fn test_pki(names: &[&str]) -> TestPki {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
    use tokio_rustls::rustls;
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name
        .push(DnType::CommonName, "tick test CA");
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(names)
        .unwrap()
        .signed_by(&leaf_key, &ca)
        .unwrap();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
    // ring, the provider lettre uses in tickd (deprecated in rustls only for lacking PQ kx).
    #[allow(deprecated)]
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf.der().clone()], key)
    .unwrap();
    TestPki {
        ca_pem: ca.pem(),
        server: Arc::new(server),
    }
}

/// An SMTP server on 127.0.0.1:0 speaking implicit TLS, or plain text with a mandatory
/// STARTTLS upgrade, using a [`TestPki`] certificate.
pub struct TlsSmtp {
    pub port: u16,
    pub mails: Arc<Mutex<Vec<Mail>>>,
    /// TLS handshakes that failed (e.g. the client rejected the certificate).
    pub failed_handshakes: Arc<std::sync::atomic::AtomicUsize>,
}

/// One SMTP session. Returns the stream when the client asked for STARTTLS.
async fn tls_smtp_session<S>(
    stream: S,
    banner: bool,
    offer_starttls: bool,
    mails: &Mutex<Vec<Mail>>,
) -> Option<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut s = BufReader::new(stream);
    if banner {
        s.write_all(b"220 fake ESMTP\r\n").await.ok()?;
    }
    let mut cur = Mail {
        tls: !offer_starttls,
        ..Default::default()
    };
    let mut line = String::new();
    loop {
        line.clear();
        if s.read_line(&mut line).await.unwrap_or(0) == 0 {
            return None;
        }
        let cmd = line.trim_end().to_string();
        let up = cmd.to_ascii_uppercase();
        let reply: String = if up.starts_with("EHLO") {
            // AUTH only once encrypted, as real submission servers do.
            let ext = if offer_starttls {
                "250-STARTTLS\r\n"
            } else {
                "250-AUTH PLAIN\r\n"
            };
            format!("250-fake\r\n{ext}250 8BITMIME\r\n")
        } else if up.starts_with("AUTH") && !offer_starttls {
            cur.auth = cmd.clone();
            "235 2.7.0 ok\r\n".into()
        } else if up == "STARTTLS" && offer_starttls {
            s.write_all(b"220 2.0.0 ready\r\n").await.ok()?;
            s.flush().await.ok()?;
            return Some(s.into_inner());
        } else if up.starts_with("MAIL FROM") {
            cur.from = cmd[10..].to_string();
            "250 mail\r\n".into()
        } else if up.starts_with("RCPT TO") {
            cur.rcpts.push(cmd[8..].to_string());
            "250 rcpt\r\n".into()
        } else if up == "DATA" {
            s.write_all(b"354 go\r\n").await.ok()?;
            let mut data = String::new();
            loop {
                line.clear();
                if s.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return None;
                }
                if line == ".\r\n" {
                    break;
                }
                data += &line;
            }
            cur.data = data;
            let tls = cur.tls;
            mails.lock().unwrap().push(std::mem::replace(
                &mut cur,
                Mail {
                    tls,
                    ..Default::default()
                },
            ));
            "250 queued\r\n".into()
        } else if up == "QUIT" {
            let _ = s.write_all(b"221 bye\r\n").await;
            return None;
        } else {
            "250 ok\r\n".into()
        };
        s.write_all(reply.as_bytes()).await.ok()?;
        s.flush().await.ok()?;
    }
}

impl TlsSmtp {
    /// `implicit`: TLS from the first byte (port 465 style); else STARTTLS on a plain port.
    pub async fn start(pki: &TestPki, implicit: bool) -> TlsSmtp {
        use std::sync::atomic::Ordering;
        let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = ln.local_addr().unwrap().port();
        let mails = Arc::new(Mutex::new(Vec::new()));
        let failed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let acceptor = tokio_rustls::TlsAcceptor::from(pki.server.clone());
        let (m, f) = (mails.clone(), failed.clone());
        tokio::spawn(async move {
            while let Ok((sock, _)) = ln.accept().await {
                let (m, f, acceptor) = (m.clone(), f.clone(), acceptor.clone());
                tokio::spawn(async move {
                    let raw = if implicit {
                        sock
                    } else {
                        match tls_smtp_session(sock, true, true, &m).await {
                            Some(raw) => raw,
                            None => return,
                        }
                    };
                    match acceptor.accept(raw).await {
                        Ok(tls) => {
                            tls_smtp_session(tls, implicit, false, &m).await;
                        }
                        Err(_) => {
                            f.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        TlsSmtp {
            port,
            mails,
            failed_handshakes: failed,
        }
    }

    pub fn mails(&self) -> Vec<Mail> {
        self.mails.lock().unwrap().clone()
    }

    pub fn failed_handshakes(&self) -> usize {
        self.failed_handshakes
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}
