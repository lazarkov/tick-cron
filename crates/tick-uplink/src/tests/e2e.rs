//! Port of e2e_test.go: the real tickd router (memory store) through an outage and drain.
use super::*;
use std::sync::atomic::AtomicBool;
use tick_api::AlertKind;
use tick_controlplane::{
    Engine, EngineConfig, MemStore, NextFire, ScheduleError, ServerConfig, Store,
};
use tower::ServiceExt;

#[tokio::test]
async fn against_control_plane() {
    let now: Timestamp = "2026-03-01T03:00:00Z".parse().unwrap();
    let clock = tick_controlplane::fixed_clock(now);
    let store = Arc::new(MemStore::new(Some(clock.clone())));
    let sched: Arc<dyn NextFire> = Arc::new(|_: &str, _: &str, after: Timestamp| {
        let h = 3_600_i64;
        Ok::<_, ScheduleError>(Some(
            Timestamp::from_second(after.as_second().div_euclid(h) * h + h).unwrap(),
        ))
    });
    let mut ec = EngineConfig::new(store.clone(), sched);
    ec.clock = Some(clock);
    let eng = Arc::new(Engine::new(ec));
    let mut sc = ServerConfig::new(store.clone(), eng);
    sc.admin_token = "admin".into();
    let handler = tick_controlplane::router(sc);

    let tok = tick_controlplane::new_token("tkh_");
    store
        .put_host_token("web1", &tick_controlplane::hash_token(&tok), now)
        .unwrap();
    let up = Arc::new(AtomicBool::new(true));
    let gate = up.clone();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let (up, h) = (gate.clone(), handler.clone());
        async move {
            if !up.load(Ordering::SeqCst) {
                return (StatusCode::SERVICE_UNAVAILABLE, "maintenance").into_response();
            }
            h.oneshot(req).await.into_response()
        }
    });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", ln.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ln, app).await.ok() });

    let c = new_client(&url, |cfg| cfg.token = tok.clone());
    let jobs = vec![JobSpec {
        id: "web1:/etc/crontab:3".into(),
        name: "backup".into(),
        schedule: "0 * * * *".into(),
        ..Default::default()
    }];
    c.push_inventory(jobs.clone()).await.unwrap();

    up.store(false, Ordering::SeqCst);
    let start = now + jiff::SignedDuration::from_hours(1);
    let mut r1 = events("r1", 1).remove(0).run;
    (
        r1.id,
        r1.job_id,
        r1.host,
        r1.scheduled,
        r1.started,
        r1.status,
    ) = (
        "r1".into(),
        jobs[0].id.clone(),
        String::new(),
        Some(start),
        start,
        RunStatus::Started,
    );
    let mut r1_done = r1.clone();
    (r1_done.finished, r1_done.status, r1_done.exit_code) = (
        Some(start + jiff::SignedDuration::from_mins(1)),
        RunStatus::Failed,
        2,
    );
    c.enqueue_all(vec![RunEvent { run: r1 }, RunEvent { run: r1_done }]);
    let err = c.flush().await.unwrap_err();
    assert!(err.is_spooled(), "offline flush = {err}");
    up.store(true, Ordering::SeqCst);
    c.flush().await.unwrap();

    let r = store.last_run(&jobs[0].id).unwrap().expect("run");
    assert!(
        r.status == RunStatus::Failed && r.host == "web1" && r.exit_code == 2,
        "run = {r:?}"
    );
    let open = store.alerts(true).unwrap();
    assert!(
        open.len() == 1 && open[0].kind == AlertKind::Failed,
        "alerts = {open:?}"
    );
    let audit = store.audit_log("web1", 0).unwrap();
    assert!(
        audit.len() == 1 && audit[0].action == "added" && audit[0].actor == "host:web1",
        "audit = {audit:?}"
    );
}
