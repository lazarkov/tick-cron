//! Port of internal/uplink/{uplink,coverage,e2e}_test.go. Every server is an axum app on
//! 127.0.0.1:0 that lives as long as the test's runtime.
use super::*;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use std::sync::atomic::{AtomicI32, AtomicU16, AtomicU64, Ordering};
use tempfile::TempDir;
use tick_api::{Run, RunStatus};

mod coverage;
mod e2e;
mod uplink;

#[derive(Default)]
struct FakeState {
    runs: Vec<String>, // run IDs in delivery order
    reqs: Vec<String>, // "METHOD escaped-path"
    invs: Vec<Vec<JobSpec>>,
    auth: Vec<String>,
}

/// A fake tickd recording requests; `code` decides the response status (0 = 200).
#[derive(Clone)]
struct Fake {
    url: String,
    st: Arc<Mutex<FakeState>>,
    code: Arc<AtomicU16>,
    /// When > 0: succeed this many /v1/runs requests, then switch `code` to 503.
    fail_after: Arc<AtomicI32>,
    /// When > 0: answer this many requests with 503 first.
    fail_first: Arc<AtomicI32>,
}

impl Fake {
    async fn start() -> Fake {
        let f = Fake {
            url: String::new(),
            st: Arc::default(),
            code: Arc::default(),
            fail_after: Arc::default(),
            fail_first: Arc::default(),
        };
        let h = f.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let f = h.clone();
            async move { f.handle(req).await }
        });
        let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", ln.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(ln, app).await.ok() });
        Fake { url, ..f }
    }

    async fn handle(&self, req: axum::extract::Request) -> axum::response::Response {
        let (parts, body) = req.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX)
            .await
            .unwrap_or_default();
        let path = parts.uri.path().to_string();
        let mut st = self.st.lock().unwrap();
        st.reqs.push(format!("{} {path}", parts.method));
        st.auth.push(
            parts
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .into(),
        );
        if self.fail_first.load(Ordering::SeqCst) > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
        }
        let fa = self.fail_after.load(Ordering::SeqCst);
        if fa > 0 && path == "/v1/runs" {
            if self.fail_after.fetch_sub(1, Ordering::SeqCst) == 1 {
                self.code.store(503, Ordering::SeqCst);
            }
        } else if let c @ 1.. = self.code.load(Ordering::SeqCst) {
            return (StatusCode::from_u16(c).unwrap(), r#"{"error":"down"}"#).into_response();
        }
        if path == "/v1/runs" {
            let evs: Vec<RunEvent> = serde_json::from_slice(&body).expect("bad runs body");
            st.runs.extend(evs.into_iter().map(|e| e.run.id));
        } else if path.ends_with("/jobs") {
            st.invs
                .push(serde_json::from_slice(&body).expect("bad jobs body"));
        }
        ([("content-type", "application/json")], "{}").into_response()
    }

    fn set_code(&self, c: u16) {
        self.code.store(c, Ordering::SeqCst);
    }

    fn delivered(&self) -> Vec<String> {
        self.st.lock().unwrap().runs.clone()
    }

    fn requests(&self) -> Vec<String> {
        self.st.lock().unwrap().reqs.clone()
    }
}

/// A URL nothing listens on (connection refused).
async fn dead_url() -> String {
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", ln.local_addr().unwrap());
    drop(ln);
    url
}

type Sleeps = Arc<Mutex<Vec<Duration>>>;

struct TestClient {
    c: Client,
    sleeps: Sleeps,
    _dir: TempDir,
}

impl std::ops::Deref for TestClient {
    type Target = Client;
    fn deref(&self) -> &Client {
        &self.c
    }
}

impl TestClient {
    fn spool_dir(&self) -> &Path {
        &self.c.inner.spool_dir
    }
    fn pending_n(&self) -> usize {
        self.c.pending().unwrap()
    }
    fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.lock().unwrap().clone()
    }
}

fn base_config(url: &str, dir: &TempDir, sleeps: &Sleeps) -> Config {
    let s = sleeps.clone();
    let n = Arc::new(AtomicU64::new(0));
    Config {
        url: url.into(),
        host: "web1".into(),
        token: "tkh_secret".into(),
        spool_dir: dir.path().join("spool"),
        batch_size: 10,
        attempts: 3,
        base_backoff: Duration::from_secs(1),
        max_backoff: Duration::from_secs(10),
        sleep: Some(Arc::new(move |d, cancel: CancellationToken| {
            s.lock().unwrap().push(d);
            let cancelled = cancel.is_cancelled();
            Box::pin(async move { if cancelled { Err(Cancelled) } else { Ok(()) } })
        })),
        rand: Some(Arc::new(|| 0.5)),
        now: Some(Arc::new(move || {
            Timestamp::from_second(1_700_000_000).unwrap()
                + jiff::SignedDuration::from_nanos(n.fetch_add(1, Ordering::SeqCst) as i64 + 1)
        })),
        ..Default::default()
    }
}

fn new_client(url: &str, m: impl FnOnce(&mut Config)) -> TestClient {
    let dir = tempfile::tempdir().unwrap();
    let sleeps = Sleeps::default();
    let mut cfg = base_config(url, &dir, &sleeps);
    m(&mut cfg);
    TestClient {
        c: Client::new(cfg).unwrap(),
        sleeps,
        _dir: dir,
    }
}

fn events(prefix: &str, n: usize) -> Vec<RunEvent> {
    (0..n)
        .map(|i| RunEvent {
            run: Run {
                id: format!("{prefix}{i:03}"),
                job_id: "web1:job".into(),
                host: "web1".into(),
                scheduled: None,
                started: Timestamp::UNIX_EPOCH,
                finished: None,
                status: RunStatus::Succeeded,
                exit_code: 0,
                attempt: 0,
                reason: String::new(),
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                assertions: vec![],
            },
        })
        .collect()
}

fn ids(evs: &[RunEvent]) -> Vec<String> {
    evs.iter().map(|e| e.run.id.clone()).collect()
}

/// Captures `tracing` output of the current thread (tests run on a current-thread runtime).
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        let w = self.clone();
        let sub = tracing_subscriber::fmt()
            .with_writer(move || w.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_default(sub)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Polls `cond` for up to 5s.
async fn eventually(what: &str, cond: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}
