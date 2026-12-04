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
