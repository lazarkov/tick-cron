//! Port of server_test.go, driven through `tower::ServiceExt::oneshot` (no sockets).
use super::*;
use crate::MemStore;
use crate::engine::EngineConfig;
use crate::testutil::*;
use axum::http::Request as HttpRequest;
use std::collections::BTreeMap;
use tick_api::{Alert, AuditEntry, HostToken, JobStatus};
use tower::ServiceExt;

const ADMIN: &str = "admin-secret";
/// A ping token that meets the policy (22+ characters from [A-Za-z0-9_-]).
const PING: &str = "pg_0123456789abcdefABCDEF";

struct Api {
    f: EngineFixture,
    app: axum::Router,
}

fn new_api(m: impl FnOnce(&mut ServerConfig)) -> Api {
    let f = EngineFixture::new(&[]);
    let mut cfg = ServerConfig::new(f.store.clone(), f.eng.clone());
    cfg.admin_token = ADMIN.into();
    m(&mut cfg);
    Api {
        app: router(cfg),
        f,
    }
}

/// A request body: raw text or a JSON-able value.
enum B {
    None,
    Raw(String),
}

fn js<T: Serialize>(v: &T) -> B {
    B::Raw(serde_json::to_string(v).unwrap())
}

fn raw(s: &str) -> B {
    B::Raw(s.into())
}

impl Api {
    async fn send(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: B,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = HttpRequest::builder().method(method).uri(path);
        if !token.is_empty() {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let body = match body {
            B::None => Body::empty(),
            B::Raw(s) => Body::from(s),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let (parts, body) = resp.into_parts();
        let b = body.collect().await.unwrap().to_bytes().to_vec();
        (parts.status, parts.headers, b)
    }

    async fn expect(&self, method: &str, path: &str, token: &str, body: B, code: u16) -> Vec<u8> {
        let (got, headers, out) = self.send(method, path, token, body).await;
        let text = String::from_utf8_lossy(&out);
        assert_eq!(got.as_u16(), code, "{method} {path}: {text}");
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/json"),
            "{method} {path}: content-type (body {text})"
        );
        if code >= 400 {
            let e: ErrorBody = serde_json::from_slice(&out).unwrap_or_default();
            assert!(
                !e.error.is_empty(),
                "{method} {path}: error body not JSON {{error}}: {text}"
            );
        }
        out
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: B,
        code: u16,
    ) -> T {
        let out = self.expect(method, path, token, body, code).await;
        serde_json::from_slice(&out).unwrap_or_else(|e| {
            panic!(
                "{method} {path}: decode {}: {e}",
                String::from_utf8_lossy(&out)
            )
        })
    }

    async fn host_token(&self, host: &str) -> String {
        let ht: HostToken = self
            .get(
                "POST",
                &format!("/v1/hosts/{host}/token"),
                ADMIN,
                B::None,
                201,
            )
            .await;
        assert!(
            ht.host == host && ht.token.starts_with("tkh_"),
            "token = {ht:?}"
        );
        ht.token
    }
}

fn specs(host: &str, js: &[JobSpec]) -> Vec<JobSpec> {
    js.iter()
        .cloned()
        .map(|mut j| {
            j.host = host.into();
            j
        })
        .collect()
}

fn spec(id: &str, sched: &str) -> JobSpec {
    JobSpec {
        id: id.into(),
        schedule: sched.into(),
        ..Default::default()
    }
}

fn run1(id: &str, job: &str, start: Timestamp, st: RunStatus) -> RunEvent {
    let mut r = bare_run(id, job, start, st);
    (r.scheduled, r.attempt) = (Some(start), 1);
    if st != RunStatus::Started {
        r.finished = Some(start + mins(1));
    }
    if st == RunStatus::Failed {
        r.exit_code = 1;
    }
    RunEvent { run: r }
}

fn path_escape(s: &str) -> String {
    s.replace('%', "%25")
        .replace('/', "%2F")
        .replace(' ', "%20")
}

#[tokio::test]
async fn healthz_and_unknown_route() {
    let a = new_api(|_| {});
    let h: BTreeMap<String, String> = a.get("GET", "/healthz", "", B::None, 200).await;
    assert_eq!(h["status"], "ok");
    a.expect("HEAD", "/healthz", "", B::None, 200).await;
    a.expect("GET", "/v2/nothing", ADMIN, B::None, 404).await;
}

#[tokio::test]
async fn auth() {
    let a = new_api(|_| {});
    a.expect("GET", "/v1/jobs", "", B::None, 401).await;
    a.expect("GET", "/v1/jobs", "wrong", B::None, 401).await;
    let (_, h, _) = a.send("GET", "/v1/jobs", "", B::None).await;
    assert_eq!(h.get("www-authenticate").unwrap(), "Bearer realm=\"tickd\"");
    let tok = a.host_token("web1").await;
    a.expect("GET", "/v1/jobs", &tok, B::None, 403).await;
    a.expect("POST", "/v1/hosts/web1/token", &tok, B::None, 403)
        .await;
    a.expect("POST", "/v1/runs", "", raw("[]"), 401).await;
    a.expect("POST", "/v1/runs", &tok, raw("[]"), 200).await;
    a.expect("GET", "/v1/jobs", ADMIN, B::None, 200).await;

    // Admin disabled when no admin token is configured.
    let g = new_api(|c| c.admin_token = String::new());
    g.expect("GET", "/v1/jobs", "", B::None, 401).await;
    g.expect("GET", "/v1/jobs", "anything", B::None, 401).await;
}

#[tokio::test]
async fn inventory_push_and_audit() {
    let a = new_api(|_| {});
    let tok = a.host_token("web1").await;
    let mut backup = JobSpec {
        id: "web1:/etc/crontab:3".into(),
        name: "backup".into(),
        schedule: "every 1h".into(),
        command: "/usr/local/bin/backup.sh".into(),
        annotations: annotations(&[("late", "15m")]),
        ..Default::default()
    };
    let rotate = JobSpec {
        id: "web1:/etc/cron.d/logs:1".into(),
        name: "rotate".into(),
        schedule: "every 24h".into(),
        command: "logrotate".into(),
        ..Default::default()
    };
    let push = specs("", &[backup.clone(), rotate.clone()]);
    let res: InventoryResult = a
        .get("PUT", "/v1/hosts/web1/jobs", &tok, js(&push), 200)
        .await;
    assert_eq!(
        res,
        InventoryResult {
            added: 2,
            ..Default::default()
        },
        "first push"
    );
    let res: InventoryResult = a
        .get("PUT", "/v1/hosts/web1/jobs", &tok, js(&push), 200)
        .await;
    assert_eq!(res, InventoryResult::default(), "identical push");

    backup.schedule = "every 2h".into();
    backup.annotations = annotations(&[("late", "30m"), ("alert", "slack:#ops")]);
    let res: InventoryResult = a
        .get(
            "PUT",
            "/v1/hosts/web1/jobs",
            &tok,
            js(&specs("web1", &[backup])),
            200,
        )
        .await;
    assert_eq!(
        res,
        InventoryResult {
            removed: 1,
            changed: 1,
            ..Default::default()
        },
        "third push"
    );

    let audit: Vec<AuditEntry> = a
        .get("GET", "/v1/audit?host=web1", ADMIN, B::None, 200)
        .await;
    let mut msgs = Vec::new();
    for e in audit.iter().filter(|e| e.action != "token") {
        assert!(
            e.actor == "host:web1" && e.host == "web1" && !e.job_id.is_empty() && e.at == t0(),
            "audit entry = {e:?}"
        );
        msgs.push(format!("{}: {}", e.action, e.message));
    }
    let want = [
        r#"changed: changed job backup: schedule "every 1h" -> "every 2h", annotation alert="slack:#ops" added, annotation late "15m" -> "30m""#,
        r#"removed: removed job rotate: schedule "every 24h""#,
        r#"added: added job backup: schedule "every 1h", command "/usr/local/bin/backup.sh""#,
        r#"added: added job rotate: schedule "every 24h", command "logrotate""#,
    ];
    assert_eq!(msgs, want);
    let audit: Vec<AuditEntry> = a.get("GET", "/v1/audit?limit=1", ADMIN, B::None, 200).await;
    assert_eq!(audit.len(), 1, "limit ignored");
    a.expect("GET", "/v1/audit?limit=-1", ADMIN, B::None, 400)
        .await;
}

#[tokio::test]
async fn inventory_validation() {
    let a = new_api(|c| c.max_jobs = 2);
    let tok = a.host_token("web1").await;
    let j = spec("web1:a", "every 1h");
    a.expect(
        "PUT",
        "/v1/hosts/web2/jobs",
        &tok,
        js(&specs("", std::slice::from_ref(&j))),
        403,
    )
    .await;
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&specs("web2", std::slice::from_ref(&j))),
        400,
    )
    .await;
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&specs("", &[JobSpec::default()])),
        400,
    )
    .await;
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&specs("", &[j.clone(), j.clone()])),
        400,
    )
    .await;
    let three = specs("", &[j.clone(), spec("web1:b", ""), spec("web1:c", "")]);
    a.expect("PUT", "/v1/hosts/web1/jobs", &tok, js(&three), 413)
        .await;
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        raw(r#"{"not":"an array"}"#),
        400,
    )
    .await;
    a.expect("PUT", "/v1/hosts/web1/jobs", &tok, raw("[] []"), 400)
        .await;
    // Admin may push for any host; job IDs owned by another host conflict.
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&specs("", std::slice::from_ref(&j))),
        200,
    )
    .await;
    let out = a
        .expect(
            "PUT",
            "/v1/hosts/web2/jobs",
            ADMIN,
            js(&specs("", &[j])),
            409,
        )
        .await;
    let e: ErrorBody = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        e.error,
        r#"controlplane: job id owned by another host: "web1:a" belongs to "web1""#
    );
    // A JSON null is an empty inventory.
    let res: InventoryResult = a
        .get("PUT", "/v1/hosts/web1/jobs", &tok, raw("null"), 200)
        .await;
    assert_eq!(res.removed, 1);
}

#[tokio::test]
async fn request_size_limit() {
    let a = new_api(|c| c.max_body_bytes = 256);
    let tok = a.host_token("web1").await;
    let big = format!(
        r#"[{{"run":{{"id":"r","job_id":"j","status":"failed","stdout_tail":"{}"}}}}]"#,
        "x".repeat(512)
    );
    let out = a.expect("POST", "/v1/runs", &tok, raw(&big), 413).await;
    assert!(String::from_utf8_lossy(&out).contains("request body exceeds 256 bytes"));
}

#[tokio::test]
async fn runs_ingest_alerts_and_queries() {
    let a = new_api(|_| {});
    let tok = a.host_token("web1").await;
    let job_id = "web1:/etc/crontab:3";
    let job = JobSpec {
        name: "backup".into(),
        ..spec(job_id, "every 1h")
    };
    a.expect("PUT", "/v1/hosts/web1/jobs", &tok, js(&[job]), 200)
        .await;

    let batch = [
        run1("r1", job_id, t0() + hours(1), RunStatus::Started),
        run1("r1", job_id, t0() + hours(1), RunStatus::Failed),
    ];
    let ir: IngestResult = a.get("POST", "/v1/runs", &tok, js(&batch), 200).await;
    assert_eq!(ir.accepted, 2);
    let alerts: Vec<Alert> = a
        .get("GET", "/v1/alerts?open=true", ADMIN, B::None, 200)
        .await;
    assert!(
        alerts.len() == 1 && alerts[0].kind == AlertKind::Failed && alerts[0].job_id == job_id,
        "alerts = {alerts:?}"
    );
    let n = a.f.rec.all();
    assert!(
        n.len() == 1 && n[0].job.name == "backup",
        "notifications = {n:?}"
    );

    // Job listing: inventory + state, with ?host filter.
    let jobs: Vec<JobStatus> = a.get("GET", "/v1/jobs", ADMIN, B::None, 200).await;
    assert_eq!(jobs.len(), 1);
    let j = &jobs[0];
    assert!(
        j.spec.name == "backup"
            && j.spec.host == "web1"
            && j.last_run
                .as_ref()
                .is_some_and(|r| r.status == RunStatus::Failed)
            && j.open_alerts.len() == 1
            && j.next_expected == Some(t0() + hours(2))
            && j.first_seen == t0(),
        "jobs = {jobs:?}"
    );
    let jobs: Vec<JobStatus> = a.get("GET", "/v1/jobs?host=db1", ADMIN, B::None, 200).await;
    assert!(jobs.is_empty(), "host filter: {jobs:?}");

    a.expect(
        "POST",
        "/v1/runs",
        &tok,
        js(&[run1("r2", job_id, t0() + hours(2), RunStatus::Succeeded)]),
        200,
    )
    .await;
    let alerts: Vec<Alert> = a
        .get("GET", "/v1/alerts?open=true", ADMIN, B::None, 200)
        .await;
    assert!(alerts.is_empty(), "not resolved: {alerts:?}");
    let alerts: Vec<Alert> = a.get("GET", "/v1/alerts", ADMIN, B::None, 200).await;
    assert!(
        alerts.len() == 1 && alerts[0].resolved.is_some(),
        "history: {alerts:?}"
    );
    let alerts: Vec<Alert> = a
        .get("GET", "/v1/alerts?job=other", ADMIN, B::None, 200)
        .await;
    assert!(alerts.is_empty(), "job filter");
    let alerts: Vec<Alert> = a
        .get(
            "GET",
            &format!("/v1/alerts?job={}&open=0", path_escape(job_id)),
            ADMIN,
            B::None,
            200,
        )
        .await;
    assert_eq!(alerts.len(), 1, "job filter with open=0");
    a.expect("GET", "/v1/alerts?open=maybe", ADMIN, B::None, 400)
        .await;

    // Runs: path-escaped job IDs with slashes, limit, since.
    let path = format!("/v1/jobs/{}/runs", path_escape(job_id));
    let runs: Vec<Run> = a.get("GET", &path, ADMIN, B::None, 200).await;
    assert!(
        runs.len() == 2 && runs[0].id == "r2" && runs[0].host == "web1",
        "runs = {runs:?}"
    );
    let runs: Vec<Run> = a
        .get("GET", &format!("{path}?limit=1"), ADMIN, B::None, 200)
        .await;
    assert_eq!(runs.len(), 1, "limit");
    let since = crate::rfc3339(t0() + mins(90)).replace(':', "%3A");
    let runs: Vec<Run> = a
        .get("GET", &format!("{path}?since={since}"), ADMIN, B::None, 200)
        .await;
    assert!(runs.len() == 1 && runs[0].id == "r2", "since: {runs:?}");
    a.expect(
        "GET",
        &format!("{path}?since=yesterday"),
        ADMIN,
        B::None,
        400,
    )
    .await;
    a.expect("GET", &format!("{path}?limit=x"), ADMIN, B::None, 400)
        .await;
    let runs: Vec<Run> = a
        .get("GET", &format!("{path}?limit=99999"), ADMIN, B::None, 200)
        .await;
    assert_eq!(runs.len(), 2, "limit is clamped, not rejected");
    a.expect("GET", "/v1/jobs/nope/runs", ADMIN, B::None, 404)
        .await;
}

#[tokio::test]
async fn runs_validation() {
    let a = new_api(|c| c.max_batch = 2);
    let web1 = a.host_token("web1").await;
    let web2 = a.host_token("web2").await;
    a.expect(
        "PUT",
        "/v1/hosts/web2/jobs",
        &web2,
        js(&[spec("web2:x", "every 1h")]),
        200,
    )
    .await;

    let ok = run1("r1", "web1:a", t0(), RunStatus::Succeeded);
    let mut bad = serde_json::to_value(run1("r2", "web1:a", t0(), RunStatus::Succeeded)).unwrap();
    bad["run"]["status"] = "exploded".into();
    let batch = serde_json::json!([ok, bad]);
    a.expect("POST", "/v1/runs", &web1, js(&batch), 400).await;
    assert!(
        a.f.store.last_run("web1:a").unwrap().is_none(),
        "rejected batch was partially applied"
    );
    let no_id = RunEvent {
        run: bare_run("", "j", t0(), RunStatus::Succeeded),
    };
    a.expect("POST", "/v1/runs", &web1, js(&[no_id]), 400).await;
    let mut no_id_late = run1("r9", "web1:a", t0(), RunStatus::Succeeded);
    no_id_late.run.job_id = String::new();
    a.expect(
        "POST",
        "/v1/runs",
        &web1,
        js(&[ok.clone(), no_id_late]),
        400,
    )
    .await;
    assert!(
        a.f.store.last_run("web1:a").unwrap().is_none(),
        "rejected batch was partially applied"
    );
    a.expect(
        "POST",
        "/v1/runs",
        &web1,
        js(&[ok.clone(), ok.clone(), ok.clone()]),
        413,
    )
    .await;
    a.expect("POST", "/v1/runs", &web1, raw(r#"[{"run":"#), 400)
        .await;

    let mut spoof = ok.clone();
    spoof.run.host = "web2".into();
    a.expect("POST", "/v1/runs", &web1, js(&[spoof.clone()]), 403)
        .await;
    a.expect(
        "POST",
        "/v1/runs",
        &web1,
        js(&[run1("r3", "web2:x", t0(), RunStatus::Failed)]),
        403,
    )
    .await;
    // Admin may post on behalf of a host.
    a.expect("POST", "/v1/runs", ADMIN, js(&[spoof]), 200).await;

    // Output tails are capped server-side, keeping the end.
    let mut long = run1("r4", "web1:a", t0() + hours(1), RunStatus::Failed);
    long.run.stderr_tail = format!("{}THE END", "a".repeat(MAX_TAIL_BYTES));
    a.expect("POST", "/v1/runs", &web1, js(&[long]), 200).await;
    let got = a.f.store.last_run("web1:a").unwrap().unwrap();
    assert!(
        got.stderr_tail.len() == MAX_TAIL_BYTES
            && got.stderr_tail.ends_with("THE END")
            && got.host == "web1",
        "tail len={} host={:?}",
        got.stderr_tail.len(),
        got.host
    );
}

#[tokio::test]
async fn ping_heartbeats() {
    let a = new_api(|_| {});
    let job = JobSpec {
        name: "nightly deploy".into(),
        annotations: annotations(&[("ping", PING)]),
        ..spec("gha:deploy", "every 24h")
    };
    a.expect("PUT", "/v1/hosts/gha/jobs", ADMIN, js(&[job]), 200)
        .await;
    a.expect("POST", "/v1/ping/unknown", "", B::None, 404).await;

    a.f.clock.set(t0() + hours(1));
    let start: PingResult = a
        .get("POST", &format!("/v1/ping/{PING}/start"), "", B::None, 200)
        .await;
    a.f.clock.set(t0() + hours(1) + mins(3));
    let done: PingResult = a
        .get(
            "POST",
            &format!("/v1/ping/{PING}"),
            "",
            raw("deployed v42"),
            200,
        )
        .await;
    assert!(
        !start.run_id.is_empty() && done.run_id == start.run_id,
        "start {} and success {} should be one run",
        start.run_id,
        done.run_id
    );
    let r = a.f.store.last_run("gha:deploy").unwrap().unwrap();
    assert!(
        r.status == RunStatus::Succeeded
            && r.finished.map(|f| f.duration_since(r.started)) == Some(mins(3))
            && r.stdout_tail == "deployed v42"
            && r.host == "gha",
        "run = {r:?}"
    );

    // A bare /fail creates a failed run and opens an alert; success resolves it.
    a.f.clock.set(t0() + hours(25));
    let fail: PingResult = a
        .get("POST", &format!("/v1/ping/{PING}/fail"), "", B::None, 200)
        .await;
    assert_ne!(fail.run_id, done.run_id, "fail reused a finished run");
    let r = a.f.store.last_run("gha:deploy").unwrap().unwrap();
    assert!(r.exit_code == 1 && r.reason == "heartbeat /fail", "{r:?}");
    assert!(
        a.f.open().contains_key(&AlertKind::Failed),
        "no failed alert from /fail"
    );
    a.f.clock.set(t0() + hours(26));
    a.expect("POST", &format!("/v1/ping/{PING}"), "", B::None, 200)
        .await;
    assert!(a.f.open().is_empty(), "success ping did not resolve");
    a.expect("GET", &format!("/v1/ping/{PING}"), "", B::None, 405)
        .await; // POST only
}

#[tokio::test]
async fn ping_body_limits() {
    let a = new_api(|c| c.max_body_bytes = 32 << 10);
    let job = JobSpec {
        annotations: annotations(&[("ping", PING)]),
        ..spec("gha:x", "")
    };
    a.expect("PUT", "/v1/hosts/gha/jobs", ADMIN, js(&[job]), 200)
        .await;
    a.expect(
        "POST",
        &format!("/v1/ping/{PING}"),
        "",
        raw(&"x".repeat(40 << 10)),
        413,
    )
    .await;
    a.expect(
        "POST",
        &format!("/v1/ping/{PING}"),
        "",
        raw(&format!("{}END", "y".repeat(20 << 10))),
        200,
    )
    .await;
    let r = a.f.store.last_run("gha:x").unwrap().unwrap();
    assert!(r.stdout_tail.len() == MAX_PING_BODY_BYTES && r.stdout_tail.ends_with("END"));
}

#[tokio::test]
async fn removed_job_alerts_resolve() {
    let a = new_api(|_| {});
    let tok = a.host_token("web1").await;
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&[spec("web1:a", "every 1h")]),
        200,
    )
    .await;
    a.f.eval(t0() + hours(3)).await;
    assert_eq!(a.f.open().len(), 1, "expected missed alert");
    a.expect("PUT", "/v1/hosts/web1/jobs", &tok, raw("[]"), 200)
        .await;
    assert!(a.f.open().is_empty(), "removed job still has open alerts");
}

#[tokio::test]
async fn schedule_change_via_api_resolves_missed() {
    let a = new_api(|_| {});
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        ADMIN,
        js(&[spec("web1:a", "every 1h")]),
        200,
    )
    .await;
    a.f.eval(t0() + hours(3)).await;
    assert_eq!(a.f.open().len(), 1);
    let changed = JobSpec {
        timezone: "Europe/Berlin".into(),
        ..spec("web1:a", "every 2h")
    };
    a.expect("PUT", "/v1/hosts/web1/jobs", ADMIN, js(&[changed]), 200)
        .await;
    assert!(
        a.f.open().is_empty(),
        "schedule change did not resolve the missed alert"
    );
    let audit: Vec<AuditEntry> = a.get("GET", "/v1/audit", ADMIN, B::None, 200).await;
    assert_eq!(audit[0].actor, "admin");
    assert!(
        audit[0]
            .message
            .contains(r#"timezone "" -> "Europe/Berlin""#),
        "{}",
        audit[0].message
    );
}

#[tokio::test]
async fn jobs_schedule_errors_and_no_schedule() {
    let a = new_api(|_| {});
    let jobs = [
        spec("h:a", "@reboot"),
        spec("h:b", "bogus"),
        spec("h:c", ""),
    ];
    a.expect("PUT", "/v1/hosts/h/jobs", ADMIN, js(&jobs), 200)
        .await;
    let got: Vec<JobStatus> = a.get("GET", "/v1/jobs?host=h", ADMIN, B::None, 200).await;
    assert_eq!(got.len(), 3);
    assert!(
        got[0].next_expected.is_none() && got[0].schedule_error.is_empty(),
        "{:?}",
        got[0]
    );
    assert!(
        got[1].schedule_error.contains("unsupported schedule bogus"),
        "{:?}",
        got[1]
    );
    assert!(
        got[2].next_expected.is_none() && got[2].schedule_error.is_empty(),
        "{:?}",
        got[2]
    );
}

#[tokio::test]
async fn wrong_method_on_known_path() {
    let a = new_api(|_| {});
    for (method, path, allow) in [
        ("GET", "/v1/runs", "POST"),
        ("DELETE", "/v1/runs", "POST"),
        ("GET", "/v1/hosts/web1/jobs", "PUT"),
        ("POST", "/v1/hosts/web1/jobs", "PUT"),
        ("GET", "/v1/ping/abc", "POST"),
        ("GET", "/v1/ping/abc/start", "POST"),
        ("POST", "/v1/jobs", "GET, HEAD"),
        ("PUT", "/v1/jobs/x/runs", "GET, HEAD"),
        ("DELETE", "/v1/alerts", "GET, HEAD"),
        ("POST", "/healthz", "GET, HEAD"),
    ] {
        let (code, headers, body) = a.send(method, path, "", B::None).await;
        assert_eq!(code, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
        assert_eq!(
            headers.get("allow").and_then(|v| v.to_str().ok()),
            Some(allow),
            "{method} {path}: Allow"
        );
        let e: ErrorBody = serde_json::from_slice(&body).unwrap();
        assert!(
            e.error.contains("not allowed"),
            "{method} {path}: body {}",
            e.error
        );
    }
    // Unknown paths stay 404 whatever the method.
    for m in ["GET", "POST", "DELETE"] {
        a.expect(m, "/v1/nope", ADMIN, B::None, 404).await;
        a.expect(m, "/v1/hosts/web1/other", ADMIN, B::None, 404)
            .await;
        a.expect(m, "/v1/hosts//jobs", ADMIN, B::None, 404).await;
        a.expect(m, "/v1/jobs/", ADMIN, B::None, 404).await;
    }
}

#[tokio::test]
async fn store_failures_are_500() {
    let f = EngineFixture::new(&[]);
    let store = crate::engine::tests::failing_store();
    let eng = Arc::new(Engine::new(EngineConfig::new(
        store.clone(),
        Arc::new(crate::schedule::every_sched),
    )));
    let mut cfg = ServerConfig::new(store, eng);
    cfg.admin_token = ADMIN.into();
    let a = Api {
        app: router(cfg),
        f,
    };
    a.expect("POST", "/v1/runs", "host-token", raw("[]"), 500)
        .await; // token lookup fails
    a.expect("GET", "/v1/jobs", ADMIN, B::None, 500).await;
    a.expect("GET", "/v1/jobs/x/runs", ADMIN, B::None, 500)
        .await;
    a.expect("GET", "/v1/alerts", ADMIN, B::None, 500).await;
    a.expect("GET", "/v1/alerts?job=x", ADMIN, B::None, 500)
        .await;
    a.expect("GET", "/v1/audit", ADMIN, B::None, 500).await;
    a.expect("POST", "/v1/hosts/h/token", ADMIN, B::None, 500)
        .await;
    a.expect("POST", &format!("/v1/ping/{PING}"), "", B::None, 500)
        .await;
    a.expect(
        "PUT",
        "/v1/hosts/h/jobs",
        ADMIN,
        js(&[spec("h:a", "")]),
        500,
    )
    .await;
    a.expect(
        "POST",
        "/v1/runs",
        ADMIN,
        js(&[run1("r", "j", t0(), RunStatus::Succeeded)]),
        500,
    )
    .await;
    let out = a.expect("GET", "/v1/jobs", ADMIN, B::None, 500).await;
    assert!(String::from_utf8_lossy(&out).contains("internal error"));
}

/// A MemStore whose `job` lookups (or audit writes, or last_run) fail on demand.
struct Flaky {
    m: Arc<MemStore>,
    fail_job: bool,
    fail_audit: bool,
    fail_last_run: bool,
    fail_alerts: bool,
    fail_put_run: bool,
    /// Counts host_run_count calls.
    host_counts: Arc<std::sync::atomic::AtomicUsize>,
}

macro_rules! fwd {
    ($($name:ident($($arg:ident: $t:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&self, $($arg: $t),*) -> $ret { self.m.$name($($arg),*) })*
    };
}

fn down<T>() -> crate::store::StoreResult<T> {
    Err(StoreError::Backend("down".into()))
}

impl Store for Flaky {
    fwd! {
        upsert_jobs(h: &str, j: &[JobSpec]) -> crate::store::StoreResult<(Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>)>;
        jobs() -> crate::store::StoreResult<Vec<JobSpec>>;
        runs(j: &str, s: Option<Timestamp>, l: usize) -> crate::store::StoreResult<Vec<Run>>;
        open_alert(a: &Alert) -> crate::store::StoreResult<(Alert, bool)>;
        resolve_alerts(j: &str, at: Timestamp) -> crate::store::StoreResult<()>;
        alerts(o: bool) -> crate::store::StoreResult<Vec<Alert>>;
        audit(h: &str, at: Timestamp, m: &str) -> crate::store::StoreResult<()>;
        close() -> crate::store::StoreResult<()>;
        upsert_jobs_diff(h: &str, j: &[JobSpec], at: Timestamp) -> crate::store::StoreResult<crate::store::JobDiff>;
        job_records() -> crate::store::StoreResult<Vec<crate::store::JobRecord>>;
        job_by_ping_token(t: &str) -> crate::store::StoreResult<Option<JobSpec>>;
        last_started_run(j: &str) -> crate::store::StoreResult<Option<Run>>;
        recent_durations(j: &str, l: usize) -> crate::store::StoreResult<Vec<jiff::SignedDuration>>;
        resolve_alert_kind(j: &str, k: AlertKind, at: Timestamp) -> crate::store::StoreResult<()>;
        audit_log(h: &str, l: usize) -> crate::store::StoreResult<Vec<AuditEntry>>;
        put_host_token(h: &str, t: &str, at: Timestamp) -> crate::store::StoreResult<()>;
        host_by_token_hash(t: &str) -> crate::store::StoreResult<Option<String>>;
        revoke_host_tokens(h: &str) -> crate::store::StoreResult<usize>;
        trim_runs(j: &str, k: usize) -> crate::store::StoreResult<usize>;
        delete_runs_before(b: Timestamp) -> crate::store::StoreResult<usize>;
        unregistered_run_jobs(h: &str) -> crate::store::StoreResult<usize>;
        trim_host_runs(h: &str, keep: usize) -> crate::store::StoreResult<usize>;
    }
    fn job(&self, id: &str) -> crate::store::StoreResult<Option<crate::store::JobRecord>> {
        if self.fail_job {
            down()
        } else {
            self.m.job(id)
        }
    }
    fn add_audit(&self, e: &AuditEntry) -> crate::store::StoreResult<()> {
        if self.fail_audit {
            down()
        } else {
            self.m.add_audit(e)
        }
    }
    fn last_run(&self, j: &str) -> crate::store::StoreResult<Option<Run>> {
        if self.fail_last_run {
            down()
        } else {
            self.m.last_run(j)
        }
    }
    fn job_alerts(&self, j: &str, o: bool) -> crate::store::StoreResult<Vec<Alert>> {
        if self.fail_alerts {
            down()
        } else {
            self.m.job_alerts(j, o)
        }
    }
    fn host_run_count(&self, h: &str) -> crate::store::StoreResult<usize> {
        self.host_counts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.m.host_run_count(h)
    }
    fn put_run(&self, r: &Run) -> crate::store::StoreResult<()> {
        if self.fail_put_run {
            down()
        } else {
            self.m.put_run(r)
        }
    }
}

fn flaky_api(set: impl FnOnce(&mut Flaky)) -> (Api, Arc<MemStore>) {
    let f = EngineFixture::new(&[]);
    let m = f.store.clone();
    let mut fl = Flaky {
        m: m.clone(),
        fail_job: false,
        fail_audit: false,
        fail_last_run: false,
        fail_alerts: false,
        fail_put_run: false,
        host_counts: Arc::default(),
    };
    set(&mut fl);
    let store: Arc<dyn Store> = Arc::new(fl);
    let mut ec = EngineConfig::new(store.clone(), Arc::new(crate::schedule::every_sched));
    ec.clock = Some(f.clock.clock());
    let mut cfg = ServerConfig::new(store, Arc::new(Engine::new(ec)));
    cfg.admin_token = ADMIN.into();
    (
        Api {
            app: router(cfg),
            f,
        },
        m,
    )
}

#[tokio::test]
async fn partial_store_failures() {
    // Host-token ingest checks job ownership; a failing lookup is a 500.
    let (a, m) = flaky_api(|f| f.fail_job = true);
    m.put_host_token("web1", &hash_token("tok"), t0()).unwrap();
    a.expect(
        "POST",
        "/v1/runs",
        "tok",
        js(&[run1("r", "web1:a", t0(), RunStatus::Succeeded)]),
        500,
    )
    .await;
    // Runs of an unknown job: the existence check fails.
    a.expect("GET", "/v1/jobs/x/runs", ADMIN, B::None, 500)
        .await;

    // Audit write failures are logged, never fail the push or the token mint.
    let (a, _) = flaky_api(|f| f.fail_audit = true);
    a.expect(
        "PUT",
        "/v1/hosts/h/jobs",
        ADMIN,
        js(&[spec("h:a", "every 1h")]),
        200,
    )
    .await;
    a.expect("POST", "/v1/hosts/h/token", ADMIN, B::None, 201)
        .await;

    // Failing alert lookups: engine errors are logged, the listing is a 500.
    let (a, m) = flaky_api(|f| f.fail_alerts = true);
    m.upsert_jobs_diff(
        "h",
        &[JobSpec {
            host: "h".into(),
            ..spec("h:a", "every 1h")
        }],
        t0(),
    )
    .unwrap();
    a.expect(
        "POST",
        "/v1/runs",
        ADMIN,
        js(&[run1("r", "h:a", t0(), RunStatus::Succeeded)]),
        200,
    )
    .await;
    a.expect(
        "PUT",
        "/v1/hosts/h/jobs",
        ADMIN,
        js(&[spec("h:a", "every 2h")]),
        200,
    )
    .await;
    a.expect("PUT", "/v1/hosts/h/jobs", ADMIN, raw("[]"), 200)
        .await;
    m.upsert_jobs_diff(
        "h",
        &[JobSpec {
            host: "h".into(),
            ..spec("h:a", "every 1h")
        }],
        t0(),
    )
    .unwrap();
    a.expect("GET", "/v1/jobs", ADMIN, B::None, 500).await;

    // Ping: last_run fails while closing a heartbeat; put_run fails.
    let ping_job = JobSpec {
        host: "gha".into(),
        annotations: annotations(&[("ping", PING)]),
        ..spec("gha:x", "")
    };
    let (a, m) = flaky_api(|f| f.fail_last_run = true);
    m.upsert_jobs_diff("gha", std::slice::from_ref(&ping_job), t0())
        .unwrap();
    a.expect("POST", &format!("/v1/ping/{PING}"), "", B::None, 500)
        .await;
    a.expect("POST", &format!("/v1/ping/{PING}/start"), "", B::None, 200)
        .await; // observe error is only logged
    let (a, m) = flaky_api(|f| f.fail_put_run = true);
    m.upsert_jobs_diff("gha", &[ping_job], t0()).unwrap();
    a.expect("POST", &format!("/v1/ping/{PING}/start"), "", B::None, 500)
        .await;
}

#[test]
fn helpers() {
    let a = spec("a", "x");
    let b = JobSpec {
        command: "c".into(),
        user: "u".into(),
        name: "n".into(),
        source: "s".into(),
        annotations: annotations(&[("k", "v")]),
        ..a.clone()
    };
    let c = JobSpec {
        annotations: annotations(&[]),
        ..b.clone()
    };
    assert_eq!(
        describe_change(&a, &b),
        r#"command "" -> "c", user "" -> "u", name "" -> "n", source "" -> "s", annotation k="v" added"#
    );
    assert_eq!(describe_change(&b, &c), r#"annotation k removed (was "v")"#);
    assert_eq!(truncate_tail("héllo", 4), "llo");
    assert_eq!(truncate_tail("abc", 4), "abc");
    assert_eq!(percent_decode("a%2Fb%zz%4", false), "a/b%zz%4");
    assert_eq!(percent_decode("a+b", true), "a b");
    let mut h = HeaderMap::new();
    assert_eq!(bearer(&h), "");
    h.insert("authorization", HeaderValue::from_static("BEARER  tok "));
    assert_eq!(bearer(&h), "tok");
    h.insert("authorization", HeaderValue::from_static("Basic dXNlcg=="));
    assert_eq!(bearer(&h), "");
    assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"abc", b"ab"));
    let mut t = Some("0001-01-01T00:00:00Z".parse::<Timestamp>().unwrap());
    go_zero_to_none(&mut t);
    assert_eq!(t, None);
    for (v, w) in [
        ("1", Some(true)),
        ("T", Some(true)),
        ("False", Some(false)),
        ("yes", None),
    ] {
        assert_eq!(parse_go_bool(v), w);
    }
}

#[tokio::test]
async fn go_agent_zero_times_are_unset() {
    let a = new_api(|_| {});
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        ADMIN,
        js(&[spec("web1:a", "every 1h")]),
        200,
    )
    .await;
    let body = r#"[{"run":{"id":"r","job_id":"web1:a","host":"web1","scheduled":"0001-01-01T00:00:00Z",
        "started":"2026-03-01T04:00:00Z","finished":"0001-01-01T00:00:00Z","status":"started","exit_code":0,"attempt":1}}]"#;
    a.expect("POST", "/v1/runs", ADMIN, raw(body), 200).await;
    let r = a.f.store.last_run("web1:a").unwrap().unwrap();
    assert!(r.scheduled.is_none() && r.finished.is_none(), "{r:?}");
}

#[tokio::test]
async fn web_ui_is_served_with_strict_headers() {
    let a = new_api(|_| {});
    for (path, ct, needle) in [
        ("/", "text/html; charset=utf-8", "<title>tickd</title>"),
        ("/ui", "text/html; charset=utf-8", "/ui/app.js"),
        ("/ui/", "text/html; charset=utf-8", "/ui/app.css"),
        (
            "/ui/app.js",
            "text/javascript; charset=utf-8",
            "'use strict';",
        ),
        (
            "/ui/app.css",
            "text/css; charset=utf-8",
            "prefers-color-scheme: dark",
        ),
    ] {
        // No token needed: the page carries no data.
        let (code, h, body) = a.send("GET", path, "", B::None).await;
        let body = String::from_utf8(body).unwrap();
        assert_eq!(code, StatusCode::OK, "{path}");
        let hv = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or_default();
        assert_eq!(hv("content-type"), ct, "{path}");
        assert_eq!(hv("content-security-policy"), crate::ui::CSP, "{path}");
        assert_eq!(hv("x-content-type-options"), "nosniff");
        assert_eq!(hv("x-frame-options"), "DENY");
        assert_eq!(hv("referrer-policy"), "no-referrer");
        assert!(body.contains(needle), "{path}: no {needle:?}");
        let (hc, _, hb) = a.send("HEAD", path, "", B::None).await;
        assert!(hc == StatusCode::OK && hb.is_empty(), "HEAD {path}");
    }
    let csp = crate::ui::CSP;
    for d in [
        "default-src 'none'",
        "script-src 'self'",
        "style-src 'self'",
        "connect-src 'self'",
        "frame-ancestors 'none'",
        "base-uri 'none'",
        "form-action 'none'",
    ] {
        assert!(csp.contains(d), "CSP lacks {d}");
    }
    assert!(!csp.contains("unsafe"), "{csp}");
    let (code, h, _) = a.send("POST", "/", "", B::None).await;
    assert_eq!(code, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(h.get("allow").unwrap(), "GET, HEAD");
    a.expect("GET", "/ui/nope.js", "", B::None, 404).await;
}

#[test]
fn web_ui_has_no_external_urls_inline_code_or_html_sinks() {
    use crate::ui::{APP_CSS, APP_JS, INDEX_HTML};
    for (name, src) in [
        ("index.html", INDEX_HTML),
        ("app.js", APP_JS),
        ("app.css", APP_CSS),
    ] {
        let lower = src.to_ascii_lowercase();
        for bad in ["http:", "https:", "//cdn", "ws:", "wss:", "@import", "url("] {
            assert!(!lower.contains(bad), "{name} contains {bad:?}");
        }
    }
    // Every <script> is external and same-origin; no inline handlers or styles.
    let html = INDEX_HTML.to_ascii_lowercase();
    assert_eq!(html.matches("<script").count(), 1);
    assert!(html.contains("<script src=\"/ui/app.js\" defer></script>"));
    assert!(!html.contains("<style") && !html.contains(" style="));
    for (i, _) in html.match_indices(" on") {
        let rest = &html[i + 3..];
        let word: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        assert!(
            !rest[word.len()..].starts_with('='),
            "inline handler on{word} in index.html"
        );
    }
    for (attr, quote) in [("src=", '"'), ("href=", '"')] {
        for (i, _) in html.match_indices(attr) {
            let v = &html[i + attr.len()..];
            assert!(v.starts_with(quote));
            let v = &v[1..v[1..].find(quote).unwrap() + 1];
            assert!(
                v.starts_with('/') && !v.starts_with("//") || v.starts_with('#') || v == "data:,",
                "non-local {attr}{v}"
            );
        }
    }
    // Data reaches the DOM only as text.
    for sink in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
        "setAttribute('style'",
        "javascript:",
    ] {
        assert!(!APP_JS.contains(sink), "app.js uses {sink}");
    }
    assert!(APP_JS.contains("sessionStorage") && !APP_JS.contains("localStorage"));
    assert!(APP_JS.contains("'Authorization': 'Bearer '"));
    assert!(APP_JS.contains("REFRESH_MS = 30000"));
}

fn ops_router() -> Arc<Router> {
    let rec = Arc::new(Recorder::default());
    Arc::new(Router {
        webhook: Some(rec.clone()),
        named: [(
            "email:ops".to_string(),
            crate::NamedDestination {
                notifier: rec,
                description: "1 recipient: ops@example.com".into(),
            },
        )]
        .into(),
        default: "webhook".into(),
        ..Default::default()
    })
}

#[tokio::test]
async fn unknown_alert_destinations_are_audited_and_fall_back() {
    let a = new_api(|c| c.alert_router = Some(ops_router()));
    let tok = a.host_token("web1").await;
    let mut job = hourly(&[("alert", "email:ops,email:opz,pagerduty:db")]);
    let ok = JobSpec {
        id: "web1:ok".into(),
        annotations: annotations(&[("alert", "email:ops")]),
        ..hourly(&[])
    };
    let res: InventoryResult = a
        .get(
            "PUT",
            "/v1/hosts/web1/jobs",
            &tok,
            js(&[job.clone(), ok.clone()]),
            200,
        )
        .await;
    let want = r#"job backup: alert="email:ops,email:opz,pagerduty:db": route email:opz: unknown email destination "opz" (configured: ops); route pagerduty:db: unknown pagerduty destination "db" (none are configured); alerts also go to the default route "webhook""#;
    assert_eq!(res.added, 2);
    assert_eq!(res.warnings, [want]);
    let audit: Vec<AuditEntry> = a
        .get("GET", "/v1/audit?host=web1", ADMIN, B::None, 200)
        .await;
    let e = audit
        .iter()
        .find(|e| e.action == "alert-route")
        .expect("no alert-route audit entry");
    assert!(e.job_id == "web1:backup" && e.message == want && e.actor == "host:web1");

    // Re-pushing the same annotation does not audit again; changing it to a valid one is quiet.
    let res: InventoryResult = a
        .get(
            "PUT",
            "/v1/hosts/web1/jobs",
            &tok,
            js(&[job.clone(), ok.clone()]),
            200,
        )
        .await;
    assert!(res.warnings.is_empty());
    job.annotations = annotations(&[("alert", "email:ops")]);
    let res: InventoryResult = a
        .get(
            "PUT",
            "/v1/hosts/web1/jobs",
            &tok,
            js(&[job.clone(), ok]),
            200,
        )
        .await;
    assert!(res.changed == 1 && res.warnings.is_empty(), "{res:?}");
    let v: serde_json::Value = a
        .get("PUT", "/v1/hosts/web1/jobs", &tok, js(&[job]), 200)
        .await;
    assert!(
        v.get("warnings").is_none(),
        "warnings omitted when empty: {v}"
    );

    // Without a router (library users), annotations are not checked.
    let b = new_api(|_| {});
    let tok = b.host_token("web1").await;
    let res: InventoryResult = b
        .get(
            "PUT",
            "/v1/hosts/web1/jobs",
            &tok,
            js(&[hourly(&[("alert", "email:nope")])]),
            200,
        )
        .await;
    assert!(res.warnings.is_empty());
}

#[tokio::test]
async fn destinations_and_job_routes_endpoints() {
    let a = new_api(|c| c.alert_router = Some(ops_router()));
    let tok = a.host_token("web1").await;
    a.expect("GET", "/v1/destinations", &tok, B::None, 403)
        .await;
    a.expect("GET", "/v1/jobs/web1:backup/routes", &tok, B::None, 403)
        .await;
    let list: crate::DestinationList = a.get("GET", "/v1/destinations", ADMIN, B::None, 200).await;
    let routes: Vec<&str> = list.destinations.iter().map(|d| d.route.as_str()).collect();
    assert_eq!(
        (list.default.as_str(), routes),
        ("webhook", vec!["webhook", "email:ops"])
    );

    let e: ErrorBody = a
        .get("GET", "/v1/jobs/nope/routes", ADMIN, B::None, 404)
        .await;
    assert_eq!(e.error, "unknown job \"nope\"");
    a.get::<InventoryResult>(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&[hourly(&[("alert", "email:typo")])]),
        200,
    )
    .await;
    let plan: crate::RoutePlan = a
        .get("GET", "/v1/jobs/web1%3Abackup/routes", ADMIN, B::None, 200)
        .await;
    assert!(plan.fallback && plan.annotation.as_deref() == Some("email:typo"));
    assert_eq!(plan.routes[0].route, "webhook");
    assert_eq!(plan.rejected.len(), 1);

    // No router: an empty list.
    let b = new_api(|_| {});
    let list: crate::DestinationList = b.get("GET", "/v1/destinations", ADMIN, B::None, 200).await;
    assert_eq!(list, crate::DestinationList::default());
}

// ---- security: the attacks of the red-team pass must fail ----

impl Api {
    /// A ping as it arrives through tickd's listener, which records the client address.
    async fn ping_from(&self, ip: &str, path: &str) -> (StatusCode, HeaderMap) {
        let addr: SocketAddr = format!("{ip}:40000").parse().unwrap();
        let mut req = HttpRequest::builder()
            .method("POST")
            .uri(path)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
        let resp = self.app.clone().oneshot(req).await.unwrap();
        (resp.status(), resp.headers().clone())
    }
}

/// Finding 2: a host token can neither squat another host's job IDs nor forge or overwrite
/// its runs.
#[tokio::test]
async fn host_tokens_stay_in_their_own_namespace() {
    let a = new_api(|_| {});
    let web = a.host_token("web-1").await;
    let evil = a.host_token("evil-host").await;
    let real = [spec("web-1:nightly-db", "every 24h")];

    // Squatting web-1's job ID before web-1 registers it is refused; web-1 then registers.
    let out = a
        .expect("PUT", "/v1/hosts/evil-host/jobs", &evil, js(&real), 403)
        .await;
    assert!(String::from_utf8_lossy(&out).contains(r#"id must start with \"evil-host:\""#));
    a.expect("PUT", "/v1/hosts/web-1/jobs", &web, js(&real), 200)
        .await;
    // "evil" is a prefix of "evil-host", not its namespace.
    a.expect(
        "PUT",
        "/v1/hosts/evil-host/jobs",
        &evil,
        js(&[spec("evil:x", "")]),
        403,
    )
    .await;

    // Pre-seeding runs for a job web-1 has not registered yet, and runs for its registered one.
    for job in ["web-1:backup", "web-1:nightly-db"] {
        a.expect(
            "POST",
            "/v1/runs",
            &evil,
            js(&[run1("fake", job, t0(), RunStatus::Succeeded)]),
            403,
        )
        .await;
    }
    assert!(a.f.store.last_run("web-1:backup").unwrap().is_none());

    // Overwriting web-1's run by reusing its run ID under the attacker's own job.
    a.expect(
        "POST",
        "/v1/runs",
        &web,
        js(&[run1("real-1", "web-1:nightly-db", t0(), RunStatus::Failed)]),
        200,
    )
    .await;
    let out = a
        .expect(
            "POST",
            "/v1/runs",
            &evil,
            js(&[run1("real-1", "evil-host:x", t0(), RunStatus::Succeeded)]),
            409,
        )
        .await;
    assert!(String::from_utf8_lossy(&out).contains("reported by another host"));
    let r = a.f.store.last_run("web-1:nightly-db").unwrap().unwrap();
    assert!(
        r.id == "real-1" && r.status == RunStatus::Failed && r.host == "web-1",
        "{r:?}"
    );
    assert!(a.f.store.last_run("evil-host:x").unwrap().is_none());
    // The owner may still update its own run.
    a.expect(
        "POST",
        "/v1/runs",
        &web,
        js(&[run1(
            "real-1",
            "web-1:nightly-db",
            t0(),
            RunStatus::Succeeded,
        )]),
        200,
    )
    .await;

    // Admin keeps acting for any host, inside or outside the namespace.
    a.expect(
        "PUT",
        "/v1/hosts/legacy/jobs",
        ADMIN,
        js(&[spec("plain-id", "")]),
        200,
    )
    .await;
    // A host name with ':' would make namespaces overlap ("a" vs "a:b"): no token for it.
    a.expect("POST", "/v1/hosts/a:b/token", ADMIN, B::None, 400)
        .await;
    a.expect("POST", "/v1/hosts/a%0Ab/token", ADMIN, B::None, 400)
        .await;
}

/// Finding 7 (storage): runs per job are capped, and so are job IDs with runs but no
/// inventory entry (one token flooding made-up jobs).
#[tokio::test]
async fn run_storage_is_bounded() {
    let a = new_api(|c| {
        c.max_runs_per_job = 3;
        c.max_unregistered_jobs = 2;
    });
    let tok = a.host_token("web1").await;
    a.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&[spec("web1:a", "every 1h")]),
        200,
    )
    .await;
    let batch: Vec<RunEvent> = (0..5)
        .map(|i| {
            run1(
                &format!("r{i}"),
                "web1:a",
                t0() + hours(i),
                RunStatus::Succeeded,
            )
        })
        .collect();
    let ir: IngestResult = a.get("POST", "/v1/runs", &tok, js(&batch), 200).await;
    assert_eq!(ir.accepted, 5);
    let ids: Vec<String> =
        a.f.store
            .runs("web1:a", None, 0)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
    assert_eq!(ids, ["r4", "r3", "r2"], "oldest runs not trimmed");

    // tick exec style runs (job not in the inventory): two job IDs fit, the third does not.
    let adhoc = |id: &str, job: &str| run1(id, job, t0(), RunStatus::Succeeded);
    let ir: IngestResult = a
        .get(
            "POST",
            "/v1/runs",
            &tok,
            js(&[
                adhoc("x1", "web1:x1"),
                adhoc("x2", "web1:x2"),
                adhoc("x3", "web1:x3"),
                adhoc("x3b", "web1:x3"),
            ]),
            200,
        )
        .await;
    assert_eq!(
        ir,
        IngestResult {
            accepted: 2,
            ignored: 2
        }
    );
    assert!(a.f.store.last_run("web1:x3").unwrap().is_none());
    // Known unregistered job IDs keep working; new ones stay refused.
    let ir: IngestResult = a
        .get(
            "POST",
            "/v1/runs",
            &tok,
            js(&[adhoc("x1b", "web1:x1"), adhoc("x4", "web1:x4")]),
            200,
        )
        .await;
    assert_eq!((ir.accepted, ir.ignored), (1, 1));
    let v: serde_json::Value = a
        .get(
            "POST",
            "/v1/runs",
            &tok,
            js(&[adhoc("x1c", "web1:x1")]),
            200,
        )
        .await;
    assert_eq!(
        v,
        serde_json::json!({"accepted": 1}),
        "ignored omitted when 0"
    );
    // 0 refuses every run of an unregistered job.
    let b = new_api(|c| c.max_unregistered_jobs = 0);
    let tok = b.host_token("web1").await;
    let ir: IngestResult = b
        .get("POST", "/v1/runs", &tok, js(&[adhoc("y", "web1:y")]), 200)
        .await;
    assert_eq!((ir.accepted, ir.ignored), (0, 1));
}

/// A host past -max-runs-per-host loses its oldest runs, never a job's newest; other hosts
/// keep theirs; heartbeats count too; and the host is not counted on every request.
#[tokio::test]
async fn run_storage_per_host_is_bounded() {
    let a = new_api(|c| c.max_runs_per_host = 10);
    let (t1, t2) = (a.host_token("web1").await, a.host_token("web2").await);
    let mut ping = spec("web1:p", "every 1h");
    ping.annotations.insert("ping".into(), PING.into());
    let jobs = [spec("web1:a", "every 1h"), spec("web1:b", "every 1h"), ping];
    a.expect("PUT", "/v1/hosts/web1/jobs", &t1, js(&jobs), 200)
        .await;
    a.expect(
        "PUT",
        "/v1/hosts/web2/jobs",
        &t2,
        js(&[spec("web2:z", "every 1h")]),
        200,
    )
    .await;
    let ev = |id: &str, job: &str, h: i64| run1(id, job, t0() + hours(h), RunStatus::Succeeded);
    let other: Vec<RunEvent> = (0..8)
        .map(|i| ev(&format!("z{i}"), "web2:z", i - 100))
        .collect();
    a.expect("POST", "/v1/runs", &t2, js(&other), 200).await;
    // web1:b's only run is the host's oldest; 12 runs of web1:a push web1 to 13.
    let mut batch = vec![ev("b0", "web1:b", -50)];
    batch.extend((0..12).map(|i| ev(&format!("a{i}"), "web1:a", i)));
    let ir: IngestResult = a.get("POST", "/v1/runs", &t1, js(&batch), 200).await;
    assert_eq!(ir.accepted, 13, "the cap deletes old runs, it refuses none");
    let ids = |j: &str| -> Vec<String> {
        a.f.store
            .runs(j, None, 0)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    };
    assert_eq!(a.f.store.host_run_count("web1").unwrap(), 10);
    assert_eq!(ids("web1:b"), ["b0"], "a job's newest run was deleted");
    assert_eq!(ids("web1:a").last().map(String::as_str), Some("a3"));
    assert_eq!(ids("web2:z").len(), 8, "another host's runs were trimmed");
    // A heartbeat is a run too: web1 is at its cap, so the oldest a-run goes.
    a.expect("POST", &format!("/v1/ping/{PING}"), "", B::None, 200)
        .await;
    assert_eq!(a.f.store.host_run_count("web1").unwrap(), 10);
    assert_eq!(ids("web1:a").last().map(String::as_str), Some("a4"));
    assert_eq!(ids("web1:p").len(), 1);

    // With room left, reports use the remembered headroom instead of counting.
    let f = EngineFixture::new(&[]);
    let counts: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
    let store: Arc<dyn Store> = Arc::new(Flaky {
        m: f.store.clone(),
        fail_job: false,
        fail_audit: false,
        fail_last_run: false,
        fail_alerts: false,
        fail_put_run: false,
        host_counts: counts.clone(),
    });
    let mut cfg = ServerConfig::new(store, f.eng.clone());
    cfg.admin_token = ADMIN.into();
    cfg.max_runs_per_host = 1000;
    let b = Api {
        app: router(cfg),
        f,
    };
    let tok = b.host_token("web1").await;
    b.expect(
        "PUT",
        "/v1/hosts/web1/jobs",
        &tok,
        js(&[spec("web1:a", "every 1h")]),
        200,
    )
    .await;
    for i in 0..50 {
        let batch: Vec<RunEvent> = (0..10)
            .map(|k| ev(&format!("r{i}-{k}"), "web1:a", i * 10 + k))
            .collect();
        b.expect("POST", "/v1/runs", &tok, js(&batch), 200).await;
    }
    let n = counts.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        n, 1,
        "500 runs in 50 reports under a cap of 1000 counted {n} times"
    );
    // Past the cap the host is counted again and trimmed to 99% of it.
    for i in 50..110 {
        let batch: Vec<RunEvent> = (0..10)
            .map(|k| ev(&format!("r{i}-{k}"), "web1:a", i * 10 + k))
            .collect();
        b.expect("POST", "/v1/runs", &tok, js(&batch), 200).await;
    }
    let left = b.f.store.host_run_count("web1").unwrap();
    assert!((990..=1000).contains(&left), "{left} runs left");
    let n = counts.load(std::sync::atomic::Ordering::Relaxed);
    // At most once per 1% of the cap (10 runs) past it: 600 runs, 60 counts.
    assert!((2..=61).contains(&n), "counted {n} times for 1100 runs");
}

/// Finding 3: ping tokens are strong, unique, and failed lookups are rate limited.
#[tokio::test]
async fn ping_tokens_are_strong_unique_and_rate_limited() {
    let a = new_api(|c| c.ping_fail_limit = 3);
    let web = a.host_token("web-1").await;
    let evil = a.host_token("a-evil").await;
    let with_ping = |id: &str, tok: &str| JobSpec {
        annotations: annotations(&[("ping", tok)]),
        ..spec(id, "every 1h")
    };

    // Weak tokens are refused at registration, with how to make a good one.
    for weak in [
        "abc",
        "p-123",
        &"x".repeat(21),
        "has space and is long enough",
        &"é".repeat(22),
    ] {
        let out = a
            .expect(
                "PUT",
                "/v1/hosts/web-1/jobs",
                &web,
                js(&[with_ping("web-1:etl", weak)]),
                400,
            )
            .await;
        assert!(
            String::from_utf8_lossy(&out).contains("openssl rand -hex 16"),
            "{weak}: {}",
            String::from_utf8_lossy(&out)
        );
    }
    a.expect(
        "PUT",
        "/v1/hosts/web-1/jobs",
        &web,
        js(&[with_ping("web-1:etl", PING)]),
        200,
    )
    .await;

    // Another host cannot register the same token to receive web-1's pings.
    let out = a
        .expect(
            "PUT",
            "/v1/hosts/a-evil/jobs",
            &evil,
            js(&[with_ping("a-evil:steal", PING)]),
            409,
        )
        .await;
    assert!(String::from_utf8_lossy(&out).contains("already used by another job"));
    assert!(a.f.store.job("a-evil:steal").unwrap().is_none());
    // Two jobs of one push cannot share one either.
    let other = "pg_ZYXWVUTSRQPONMLKJIHGFE";
    a.expect(
        "PUT",
        "/v1/hosts/a-evil/jobs",
        &evil,
        js(&[with_ping("a-evil:1", other), with_ping("a-evil:2", other)]),
        409,
    )
    .await;
    let ok: PingResult = a
        .get("POST", &format!("/v1/ping/{PING}"), "", B::None, 200)
        .await;
    assert!(ok.ok);
    assert_eq!(
        a.f.store.last_run("web-1:etl").unwrap().unwrap().host,
        "web-1"
    );

    // Brute force: after 3 unknown tokens the address is refused, even with a valid token.
    let bad = "/v1/ping/guessguessguessguessguess";
    for _ in 0..2 {
        assert_eq!(a.ping_from("192.0.2.7", bad).await.0, StatusCode::NOT_FOUND);
    }
    // A token that could never be registered counts as a failure too (no lookup).
    assert_eq!(
        a.ping_from("192.0.2.7", "/v1/ping/abc").await.0,
        StatusCode::NOT_FOUND
    );
    let (code, h) = a.ping_from("192.0.2.7", bad).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = h["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=60).contains(&wait), "retry-after {wait}");
    let good = format!("/v1/ping/{PING}");
    assert_eq!(
        a.ping_from("192.0.2.7", &good).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Other addresses are not affected; IPv6 is limited per /64.
    assert_eq!(a.ping_from("192.0.2.8", &good).await.0, StatusCode::OK);
    for i in 1..=3 {
        let ip = format!("[2001:db8:1:2::{i}]");
        assert_eq!(a.ping_from(&ip, bad).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        a.ping_from("[2001:db8:1:2:ffff::9]", &good).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        a.ping_from("[2001:db8:1:3::1]", &good).await.0,
        StatusCode::OK
    );
}

#[test]
fn ping_limiter_memory_is_bounded_and_windows_expire() {
    let l = PingLimiter::default();
    let w = Duration::from_secs(60);
    for i in 0..(PING_LIMITER_MAX_ADDRS as u32 + 10) {
        l.failed(IpAddr::from(i.to_be_bytes()), w);
    }
    assert!(l.len() <= PING_LIMITER_MAX_ADDRS, "{} entries", l.len());
    let ip = IpAddr::from([198, 51, 100, 1]);
    let short = Duration::from_millis(30);
    l.failed(ip, short);
    l.failed(ip, short);
    assert!(l.blocked(ip, 2, short).is_some());
    std::thread::sleep(Duration::from_millis(40));
    assert!(l.blocked(ip, 2, short).is_none(), "window did not expire");
    assert_eq!(
        limiter_key(Some("::ffff:10.0.0.1".parse().unwrap())),
        IpAddr::from([10, 0, 0, 1])
    );
}

/// Finding 4: host tokens can be revoked, and minting a new one revokes the old ones.
#[tokio::test]
async fn host_tokens_are_revocable() {
    let a = new_api(|_| {});
    let t1 = a.host_token("web1").await;
    a.expect("POST", "/v1/runs", &t1, raw("[]"), 200).await;
    let t2 = a.host_token("web1").await;
    a.expect("POST", "/v1/runs", &t1, raw("[]"), 401).await;
    a.expect("POST", "/v1/runs", &t2, raw("[]"), 200).await;

    // keep_old=true stages a rotation: both work until the old ones are revoked.
    let ht: HostToken = a
        .get(
            "POST",
            "/v1/hosts/web1/token?keep_old=true",
            ADMIN,
            B::None,
            201,
        )
        .await;
    let t3 = ht.token;
    a.expect("POST", "/v1/runs", &t2, raw("[]"), 200).await;
    a.expect("POST", "/v1/runs", &t3, raw("[]"), 200).await;
    a.expect(
        "POST",
        "/v1/hosts/web1/token?keep_old=maybe",
        ADMIN,
        B::None,
        400,
    )
    .await;
    let other = a.host_token("web2").await;

    // Revocation: admin only, every token of the host, no other host's.
    a.expect("DELETE", "/v1/hosts/web1/token", &t3, B::None, 403)
        .await;
    let res: RevokeResult = a
        .get("DELETE", "/v1/hosts/web1/token", ADMIN, B::None, 200)
        .await;
    assert_eq!(
        res,
        RevokeResult {
            host: "web1".into(),
            revoked: 2
        }
    );
    for t in [&t1, &t2, &t3] {
        a.expect("POST", "/v1/runs", t, raw("[]"), 401).await;
    }
    a.expect("POST", "/v1/runs", &other, raw("[]"), 200).await;

    let audit: Vec<AuditEntry> = a
        .get("GET", "/v1/audit?host=web1", ADMIN, B::None, 200)
        .await;
    let msgs: Vec<&str> = audit.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        msgs,
        [
            "revoked 2 host token(s)",
            "minted host token (previous tokens kept)",
            "minted host token; revoked 1 previous",
            "minted host token",
        ]
    );
}

/// Finding 5: an agent's alert= may only name destinations the server defines, never a
/// literal Slack channel or user.
#[tokio::test]
async fn alert_annotations_cannot_target_arbitrary_slack_channels() {
    let slack = crate::notify::SlackNotifier::new("http://127.0.0.1:9/unused", "#alerts");
    let mut r = (*ops_router()).clone();
    r.slack = Some(slack);
    let a = new_api(|c| c.alert_router = Some(Arc::new(r)));
    let tok = a.host_token("evil-host").await;
    let job = JobSpec {
        id: "evil-host:x".into(),
        name: "x".into(),
        annotations: annotations(&[("alert", "slack:@ceo,slack:#general,slack")]),
        ..spec("evil-host:x", "every 1h")
    };
    let res: InventoryResult = a
        .get("PUT", "/v1/hosts/evil-host/jobs", &tok, js(&[job]), 200)
        .await;
    assert_eq!(res.warnings.len(), 1, "{res:?}");
    assert!(
        res.warnings[0].contains(r#"slack channel or user "@ceo" is not allowed in alert="#)
            && res.warnings[0].contains(r##"slack channel or user "#general" is not allowed"##),
        "{}",
        res.warnings[0]
    );
    let plan: crate::RoutePlan = a
        .get("GET", "/v1/jobs/evil-host:x/routes", ADMIN, B::None, 200)
        .await;
    let routes: Vec<(&str, &str)> = plan
        .routes
        .iter()
        .map(|i| (i.route.as_str(), i.name.as_str()))
        .collect();
    assert_eq!(routes, [("slack", "#alerts"), ("webhook", "")]);
}

/// Finding 6: job names and annotations cannot forge log lines or audit entries. (What
/// reaches tickd's log is checked end to end in tickd's tests.)
#[tokio::test]
async fn untrusted_fields_are_escaped_in_warnings_and_audit() {
    let a = new_api(|c| c.alert_router = Some(ops_router()));
    let tok = a.host_token("evil-host").await;
    let name = "x\nFORGED-LOG-LINE level=INFO\r\x1b[31mANSI\u{202e}";
    let job = JobSpec {
        name: name.into(),
        command: "rm -rf /\nFORGED-AUDIT".into(),
        annotations: annotations(&[("alert", "email:nope\n2026-01-01 INFO forged")]),
        ..spec("evil-host:x\x1b[2J", "every 1h")
    };
    let res: InventoryResult = a
        .get(
            "PUT",
            "/v1/hosts/evil-host/jobs",
            &tok,
            js(&vec![job.clone()]),
            200,
        )
        .await;
    // This string is also what tickd logs for the route warning.
    let w = &res.warnings[0];
    assert!(
        w.starts_with(r"job x\nFORGED-LOG-LINE level=INFO\r\x1b[31mANSI\u{202e}: alert=")
            && !w.chars().any(char::is_control),
        "{w:?}"
    );
    assert_eq!(route_warning(&ops_router(), &job).as_ref(), Some(w));
    let audit: Vec<AuditEntry> = a
        .get("GET", "/v1/audit?host=evil-host", ADMIN, B::None, 200)
        .await;
    for e in &audit {
        assert!(
            !e.message.chars().any(char::is_control),
            "control character in audit message {:?}",
            e.message
        );
    }
    assert!(
        audit.iter().any(|e| e.action == "added"
            && e.message.starts_with(r"added job x\nFORGED-LOG-LINE")
            && e.message.contains(r#"command "rm -rf /\nFORGED-AUDIT""#)),
        "{audit:?}"
    );
}
