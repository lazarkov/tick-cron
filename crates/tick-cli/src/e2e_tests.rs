//! End-to-end, in process: crontab text → the real tick-crontab/tick-cronexpr parser →
//! scheduler on a fake clock → executor running real `sh` → journal + tick-uplink → tickd's
//! axum router with the SQLite store → expected-schedule engine → webhook. Port of Go's
//! TestEndToEnd and TestEndToEndOutage (cmd/tick/e2e_test.go). Servers listen on
//! 127.0.0.1:0 and stop with the test.
use crate::crond::Process;
use crate::testsupport::*;
use crate::uplink::UplinkFactory;
use axum::body::Body;
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use jiff::Timestamp;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tick_api::{AlertKind, Run, RunEvent, RunStatus};
use tick_controlplane::{
    Engine, EngineConfig, Router, ServerConfig, SqliteStore, Store, WebhookNotifier,
};
use tick_journal::{Query, Store as _};
use tick_scheduler::Clock as _;
use tick_uplink::CancellationToken;
use tower::ServiceExt as _;

/// A webhook notification as received: (event, alert kind, job ID).
type Hook = (String, String, String);

#[derive(Default)]
struct Seen {
    /// "runID/status" → times accepted by tickd.
    delivered: HashMap<String, usize>,
    /// Accepted inventory pushes.
    inventory: usize,
    hooks: Vec<Hook>,
}

/// tickd on a runtime of its own: the real router and engine over SQLite in a temp dir,
/// behind a switch that answers 503 while "down".
struct Tickd {
    store: Arc<SqliteStore>,
    eng: Arc<Engine>,
    url: String,
    token: String,
    up: Arc<AtomicBool>,
    seen: Arc<Mutex<Seen>>,
    rt: tokio::runtime::Runtime,
}

async fn serve(app: axum::Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

impl Tickd {
    fn new(dir: &Path, clock: Arc<FakeClock>) -> Tickd {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let seen: Arc<Mutex<Seen>> = Arc::default();
        let up = Arc::new(AtomicBool::new(true));

        let s = seen.clone();
        let hook = axum::Router::new().route(
            "/",
            axum::routing::post(move |axum::Json(p): axum::Json<serde_json::Value>| {
                let s = s.clone();
                async move {
                    let str_at = |ptr: &str| {
                        p.pointer(ptr)
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string()
                    };
                    s.lock().unwrap().hooks.push((
                        str_at("/event"),
                        str_at("/alert/kind"),
                        str_at("/job/id"),
                    ));
                }
            }),
        );
        let hook_url = rt.block_on(serve(hook));

        let now: tick_controlplane::Clock = {
            let c = clock.clone();
            Arc::new(move || c.now())
        };
        let store = Arc::new(SqliteStore::open(dir.join("tickd.db"), Some(now.clone())).unwrap());
        let mut ec = EngineConfig::new(
            store.clone(),
            Arc::new(tick_controlplane::CronNextFire::default()),
        );
        ec.notifier = Some(Arc::new(Router {
            webhook: Some(Arc::new(WebhookNotifier::new(hook_url))),
            default: "webhook".into(),
            ..Router::default()
        }));
        ec.clock = Some(now);
        let eng = Arc::new(Engine::new(ec));
        let mut sc = ServerConfig::new(store.clone(), eng.clone());
        sc.admin_token = "admin".into();
        let inner = tick_controlplane::router(sc);
        let token = tick_controlplane::new_token("tkh_");
        store
            .put_host_token("web1", &tick_controlplane::hash_token(&token), clock.now())
            .unwrap();

        let (s, u) = (seen.clone(), up.clone());
        let outer = axum::Router::new().fallback(move |req: Request| {
            let (inner, s, u) = (inner.clone(), s.clone(), u.clone());
            async move {
                if !u.load(Ordering::SeqCst) {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        "down for maintenance",
                    )
                        .into_response();
                }
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let path = parts.uri.path().to_string();
                let req = Request::from_parts(parts, Body::from(body.clone()));
                let resp: Response = inner.oneshot(req).await.unwrap();
                if resp.status() == axum::http::StatusCode::OK {
                    let mut s = s.lock().unwrap();
                    if path == "/v1/runs" {
                        let evs: Vec<RunEvent> = serde_json::from_slice(&body).unwrap();
                        for ev in evs {
                            let st = serde_json::to_value(ev.run.status).unwrap();
                            *s.delivered
                                .entry(format!("{}/{}", ev.run.id, st.as_str().unwrap()))
                                .or_default() += 1;
                        }
                    } else if path.ends_with("/jobs") {
                        s.inventory += 1;
                    }
                }
                resp
            }
        });
        let url = rt.block_on(serve(outer));
        Tickd {
            store,
            eng,
            url,
            token,
            up,
            seen,
            rt,
        }
    }

    fn set_up(&self, up: bool) {
        self.up.store(up, Ordering::SeqCst);
    }

    /// The uplink factory and config an agent uses to reach this tickd.
    fn agent(&self, dir: &Path, text: &str, clock: Arc<FakeClock>) -> Agent {
        let mut a = Agent::new(dir, text, clock);
        a.app.app.crontab = crate::integration::crontab_parser();
        a.factory = Arc::new(crate::uplink_proc::thread_uplink) as UplinkFactory;
        a.cfg.url = self.url.clone();
        a.cfg.token = self.token.clone();
        a
    }

    /// The job's latest finished run.
    fn last_final(&self, job: &str) -> Option<Run> {
        self.store
            .last_run(job)
            .unwrap()
            .filter(|r| r.status != RunStatus::Started)
    }

    fn open_alerts(&self) -> BTreeMap<String, Vec<AlertKind>> {
        let mut out: BTreeMap<String, Vec<AlertKind>> = BTreeMap::new();
        for a in self.store.alerts(true).unwrap() {
            out.entry(a.job_id).or_default().push(a.kind);
        }
        out.values_mut().for_each(|ks| ks.sort());
        out
    }

    fn alerts_of(&self, job: &str) -> Vec<AlertKind> {
        self.open_alerts().remove(job).unwrap_or_default()
    }

    fn hooks_for(&self, job: &str) -> Vec<Hook> {
        let s = self.seen.lock().unwrap();
        s.hooks.iter().filter(|h| h.2 == job).cloned().collect()
    }

    fn evaluate(&self, now: Timestamp) {
        self.rt
            .block_on(self.eng.evaluate(now, &CancellationToken::new()))
            .unwrap();
    }
}

const E2E_CRONTAB: &str = "# Integration fixture: a plain cronie crontab with tick annotations.
CRON_TZ=UTC
# tick: name=ok expect.stdout~=hello
*/5 * * * * echo hello
# tick: name=bad
*/5 * * * * echo boom >&2; exit 3
# tick: name=assert-bad expect.stdout~=OK
*/5 * * * * echo nope
# tick: name=locked
*/5 * * * * echo locked-run
# tick: name=hourly late=10m alert=webhook
0 * * * * echo hourly
";

use AlertKind::{Failed, Missed};

#[test]
fn end_to_end_with_tickd() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(utc(2026, 3, 2, 10, 2, 30));
    let cp = Tickd::new(dir.path(), clock.clone());
    let mut a = cp.agent(dir.path(), E2E_CRONTAB, clock.clone());

    std::fs::create_dir_all(&a.locks).unwrap();
    let held = tick_executor::acquire_lock(&tick_executor::lock_path(&a.locks, "locked")).unwrap();
    a.start(Some(Arc::new(|| {
        Ok(vec![Process {
            pid: 4242,
            name: "crond".into(),
        }])
    })));
    assert!(
        a.log().contains("crond (pid 4242) is running"),
        "{}",
        a.log()
    );

    // The inventory arrives with wire IDs and an explicit zone.
    eventually("inventory", || cp.store.jobs().unwrap().len() == 5);
    for j in cp.store.jobs().unwrap() {
        assert!(
            j.id.starts_with("web1:")
                && j.host == "web1"
                && j.timezone == "UTC"
                && !j.source.is_empty(),
            "{j:?}"
        );
    }

    let fire = utc(2026, 3, 2, 10, 5, 0);
    a.fire(fire);
    for id in ["ok", "bad", "assert-bad", "locked"] {
        eventually(&format!("final run of {id}"), || {
            cp.last_final(&format!("web1:{id}")).is_some()
        });
    }
    drop(held);
    for (id, st) in [
        ("ok", RunStatus::Succeeded),
        ("bad", RunStatus::Failed),
        ("assert-bad", RunStatus::Failed),
        ("locked", RunStatus::Skipped),
    ] {
        let r = cp.last_final(&format!("web1:{id}")).unwrap();
        assert_eq!(
            (r.status, r.scheduled, r.host.as_str()),
            (st, Some(fire), "web1"),
            "{id}: {r:?}"
        );
    }
    let r = cp.last_final("web1:bad").unwrap();
    assert!(r.exit_code == 3 && r.stderr_tail.contains("boom"), "{r:?}");
    let r = cp.last_final("web1:assert-bad").unwrap();
    assert!(
        r.assertions.len() == 1 && !r.assertions[0].ok && r.exit_code == 0,
        "{r:?}"
    );
    let r = cp.last_final("web1:ok").unwrap();
    assert!(
        r.assertions.len() == 1 && r.assertions[0].ok && r.stdout_tail.trim() == "hello",
        "{r:?}"
    );
    let r = cp.last_final("web1:locked").unwrap();
    assert!(r.reason.contains("overlap"), "{r:?}");
    // Runs were journaled locally too, under the local names.
    {
        let store = tick_journal::Sqlite::open(&a.journal).unwrap();
        let local = store
            .runs(&Query {
                job_id: "bad".into(),
                ..Query::default()
            })
            .unwrap();
        assert!(
            local.len() == 1 && local[0].status == RunStatus::Failed,
            "{local:?}"
        );
        let _ = store.close();
    }

    eventually("failed alerts", || cp.open_alerts().len() == 2);
    for id in ["web1:bad", "web1:assert-bad"] {
        assert_eq!(cp.alerts_of(id), [Failed], "{id}: {:?}", cp.open_alerts());
    }
    eventually("failed webhooks", || {
        cp.hooks_for("web1:bad").len() == 1 && cp.hooks_for("web1:assert-bad").len() == 1
    });
    assert_eq!(
        cp.hooks_for("web1:bad")[0],
        ("opened".into(), "failed".into(), "web1:bad".into())
    );

    // The agent goes down. Without runs, tickd notices the missed fire times: the */5 jobs
    // after the default 5m grace, the hourly job only after its late=10m.
    a.stop();
    clock.set(utc(2026, 3, 2, 11, 9, 0));
    cp.evaluate(clock.now());
    assert_eq!(cp.alerts_of("web1:ok"), [Missed], "{:?}", cp.open_alerts());
    assert!(
        cp.alerts_of("web1:hourly").is_empty(),
        "{:?}",
        cp.open_alerts()
    );
    clock.set(utc(2026, 3, 2, 11, 11, 0));
    cp.evaluate(clock.now());
    assert_eq!(
        cp.alerts_of("web1:hourly"),
        [Missed],
        "{:?}",
        cp.open_alerts()
    );
    assert_eq!(cp.alerts_of("web1:bad"), [Failed, Missed]);
    eventually("missed webhook", || cp.hooks_for("web1:hourly").len() == 1);

    // The agent comes back at 11:59:30. Like cron, it does not replay the fire times it was
    // down for (catch-up is off), so the missed alerts stay open until the next real run.
    clock.set(utc(2026, 3, 2, 11, 59, 30));
    a.start(None);
    eventually("missed fire times logged", || a.log().contains("missed"));
    assert_eq!(cp.alerts_of("web1:ok"), [Missed]);
    assert_eq!(cp.alerts_of("web1:hourly"), [Missed]);

    // 12:00: the jobs succeed and their missed alerts resolve; bad keeps failing.
    let noon = utc(2026, 3, 2, 12, 0, 0);
    a.fire(noon);
    eventually("hourly success", || {
        cp.last_final("web1:hourly")
            .is_some_and(|r| r.status == RunStatus::Succeeded && r.scheduled == Some(noon))
    });
    eventually("bad failed again", || {
        cp.last_final("web1:bad")
            .is_some_and(|r| r.status == RunStatus::Failed && r.scheduled == Some(noon))
    });
    eventually("successes resolve", || {
        cp.alerts_of("web1:hourly").is_empty()
            && cp.alerts_of("web1:ok").is_empty()
            && cp.alerts_of("web1:locked").is_empty()
    });
    assert_eq!(cp.alerts_of("web1:bad"), [Failed, Missed]);
    eventually("resolved webhook", || {
        cp.hooks_for("web1:hourly").len() == 2
    });
    assert_eq!(
        cp.hooks_for("web1:hourly")[1],
        ("resolved".into(), "missed".into(), "web1:hourly".into())
    );
    a.stop();
    // Five "added"; the second push changed nothing.
    let audit = cp.store.audit_log("web1", 0).unwrap();
    assert_eq!(audit.len(), 5, "{audit:?}");
    assert!(
        cp.seen.lock().unwrap().inventory >= 2,
        "inventory pushes: {}",
        cp.seen.lock().unwrap().inventory
    );
    // Delivery is at least once: a batch in flight when the agent stops is spooled and sent
    // again on the final flush, and tickd upserts by run ID. ok ran at 10:05 and 12:00; the
    // 11:55 fire time, while the agent was down, is recorded as missed (skipped), not run.
    let ok_runs: Vec<_> = cp
        .store
        .runs("web1:ok", None, 100)
        .unwrap()
        .into_iter()
        .map(|r| (r.scheduled.unwrap().to_string(), r.status))
        .collect();
    assert_eq!(
        ok_runs,
        [
            ("2026-03-02T12:00:00Z".to_string(), RunStatus::Succeeded),
            ("2026-03-02T11:55:00Z".to_string(), RunStatus::Skipped),
            ("2026-03-02T10:05:00Z".to_string(), RunStatus::Succeeded),
        ]
    );
}

#[test]
fn end_to_end_outage() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(utc(2026, 3, 2, 10, 2, 30));
    let cp = Tickd::new(dir.path(), clock.clone());
    cp.set_up(false);
    let mut a = cp.agent(
        dir.path(),
        "CRON_TZ=UTC\n# tick: name=a\n*/5 * * * * echo a\n# tick: name=b\n*/5 * * * * exit 1\n",
        clock.clone(),
    );
    a.start(None);
    let pending = |a: &Agent| a.reporter.as_ref().unwrap().c.pending().unwrap();

    // Outage while running: runs and the inventory go to the spool.
    a.fire(utc(2026, 3, 2, 10, 5, 0));
    // 2 started + 2 finished.
    eventually("spooled runs", || pending(&a) == 4);
    assert!(
        a.spool.join("inventory.json").exists(),
        "inventory not spooled"
    );
    // Recovery while running: the loop drains the spool.
    cp.set_up(true);
    eventually("drained", || {
        pending(&a) == 0 && cp.last_final("web1:b").is_some()
    });

    // Outage at shutdown: the final flush spools; the next start drains it.
    cp.set_up(false);
    a.fire(utc(2026, 3, 2, 10, 10, 0));
    eventually("second round spooled", || pending(&a) == 4);
    a.stop();
    assert_eq!(pending(&a), 4, "after stop");
    cp.set_up(true);
    a.start(None);
    eventually("drained after restart", || {
        pending(&a) == 0
            && cp
                .last_final("web1:a")
                .is_some_and(|r| r.scheduled == Some(utc(2026, 3, 2, 10, 10, 0)))
    });
    a.stop();

    let seen = cp.seen.lock().unwrap();
    assert_eq!(seen.delivered.len(), 8, "{:?}", seen.delivered);
    for (k, n) in &seen.delivered {
        assert_eq!(*n, 1, "event {k} delivered {n} times");
    }
    assert!(seen.inventory >= 1, "inventory never delivered");
    for id in ["web1:a", "web1:b"] {
        let runs = cp.store.runs(id, None, 100).unwrap();
        assert_eq!(runs.len(), 2, "{id}: {runs:?}");
    }
    assert_eq!(cp.alerts_of("web1:b"), [Failed], "{:?}", cp.open_alerts());
    assert!(cp.alerts_of("web1:a").is_empty());
}
