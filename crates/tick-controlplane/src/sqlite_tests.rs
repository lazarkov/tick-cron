//! Port of controlplane/sqlite/{sqlite,coverage}_test.go.
use super::*;
use crate::storetest::t0;
use tempfile::TempDir;

fn open_temp() -> (SqliteStore, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let s = SqliteStore::open(dir.path().join("tickd.db"), Some(crate::fixed_clock(t0()))).unwrap();
    (s, dir)
}

fn conformance_store() -> (Box<dyn Store>, Box<dyn std::any::Any>) {
    let dir = tempfile::tempdir().unwrap();
    let s = SqliteStore::open(dir.path().join("tickd.db"), None).unwrap();
    (Box::new(s), Box::new(dir))
}

// Port of TestConformance: the 12 conformance checks against SQLite.
mod conformance {
    use super::conformance_store;
    crate::store_conformance!(conformance_store);
}

fn spec(id: &str) -> JobSpec {
    JobSpec {
        id: id.into(),
        host: "h".into(),
        ..Default::default()
    }
}

fn run(id: &str, job: &str, status: RunStatus) -> Run {
    Run {
        id: id.into(),
        job_id: job.into(),
        host: String::new(),
        scheduled: None,
        started: t0(),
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

#[test]
fn in_memory_dsn() {
    let s = SqliteStore::open(":memory:", None).unwrap();
    s.upsert_jobs_diff("h", &[spec("a")], Timestamp::now())
        .unwrap();
    s.close().unwrap();
    s.close().unwrap();
}

#[test]
fn migrations_idempotent_and_persistent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tickd.db");
    let s = SqliteStore::open(&path, None).unwrap();
    assert_eq!(s.schema_version().unwrap(), MIGRATIONS.len() as i64);
    let mut j = spec("a");
    j.schedule = "@daily".into();
    j.annotations = BTreeMap::from([("k".to_string(), "v".to_string())]);
    s.upsert_jobs_diff("h", &[j], t0()).unwrap();
    s.close().unwrap();

    let s = SqliteStore::open(&path, None).unwrap(); // reopen: no migration re-run, data kept
    let r = s.job("a").unwrap().expect("job after reopen");
    assert!(
        r.spec.annotations["k"] == "v" && r.first_seen == t0(),
        "after reopen: {r:?}"
    );
}

#[test]
fn refuses_newer_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tickd.db");
    let s = SqliteStore::open(&path, None).unwrap();
    s.exec_raw("INSERT INTO schema_migrations(version, applied) VALUES(999, 0)")
        .unwrap();
    s.close().unwrap();
    let err = SqliteStore::open(&path, None)
        .err()
        .expect("opened a database with a newer schema");
    assert!(err.to_string().contains("newer than this binary"), "{err}");
}

#[test]
fn open_alert_dedupe_index() {
    let (s, _dir) = open_temp();
    // The partial unique index is the last line of defence against duplicate open alerts.
    let ins = |seq: i64, id: &str| {
        s.exec_raw(&format!(
            "INSERT INTO alerts (seq, id, job_id, kind, opened, resolved, message) VALUES ({seq}, '{id}', 'j', 'failed', 1, 0, '')"
        ))
    };
    ins(1, "x1").unwrap();
    assert!(
        ins(2, "x2").is_err(),
        "second open alert for same job+kind inserted"
    );
}

// A closed store must surface errors from every method, never panic or report success.
#[test]
fn closed_store_returns_errors() {
    let (s, _dir) = open_temp();
    s.close().unwrap();
    let at = t0();
    let checks: Vec<(&str, bool)> = vec![
        (
            "upsert_jobs_diff",
            s.upsert_jobs_diff("h", &[spec("a")], at).is_err(),
        ),
        ("upsert_jobs", s.upsert_jobs("h", &[]).is_err()),
        ("jobs", s.jobs().is_err()),
        ("job_records", s.job_records().is_err()),
        ("job", s.job("a").is_err()),
        ("job_by_ping_token", s.job_by_ping_token("p").is_err()),
        (
            "put_run",
            s.put_run(&run("r", "a", RunStatus::Succeeded)).is_err(),
        ),
        ("runs", s.runs("a", None, 0).is_err()),
        ("last_run", s.last_run("a").is_err()),
        ("last_started_run", s.last_started_run("a").is_err()),
        ("recent_durations", s.recent_durations("a", 5).is_err()),
        (
            "open_alert",
            s.open_alert(&Alert {
                id: String::new(),
                job_id: "a".into(),
                kind: AlertKind::Failed,
                opened: at,
                resolved: None,
                message: String::new(),
            })
            .is_err(),
        ),
        ("resolve_alerts", s.resolve_alerts("a", at).is_err()),
        (
            "resolve_alert_kind",
            s.resolve_alert_kind("a", AlertKind::Failed, at).is_err(),
        ),
        ("alerts", s.alerts(false).is_err()),
        ("audit", s.audit("h", at, "m").is_err()),
        ("audit_log", s.audit_log("h", 1).is_err()),
        ("put_host_token", s.put_host_token("h", "x", at).is_err()),
        ("host_by_token_hash", s.host_by_token_hash("x").is_err()),
        ("schema_version", s.schema_version().is_err()),
    ];
    for (name, failed) in checks {
        assert!(failed, "{name} on a closed store succeeded");
    }
}

#[test]
fn corrupt_json_columns() {
    let (s, _dir) = open_temp();
    let mut j = spec("a");
    j.annotations = BTreeMap::from([("k".to_string(), "v".to_string())]);
    s.upsert_jobs_diff("h", &[j], t0()).unwrap();
    let mut r = run("r", "a", RunStatus::Failed);
    r.assertions = vec![tick_api::AssertionResult {
        key: "expect.exit".into(),
        ok: false,
        detail: String::new(),
    }];
    s.put_run(&r).unwrap();
    let got = s.last_run("a").unwrap().expect("run");
    assert_eq!(got.assertions.len(), 1, "assertions round trip");

    s.exec_raw("UPDATE runs SET assertions = '{bad'").unwrap();
    let err = s.runs("a", None, 0).unwrap_err();
    assert!(err.to_string().contains("assertions"), "runs = {err}");
    assert!(
        s.put_run(&run("r", "a", RunStatus::Succeeded)).is_err(),
        "PutRun merging into a corrupt row succeeded"
    );
    s.exec_raw("UPDATE jobs SET annotations = '{bad'").unwrap();
    let err = s.job_records().unwrap_err();
    assert!(
        err.to_string().contains("annotations"),
        "job_records = {err}"
    );
    assert!(
        s.upsert_jobs_diff("h", &[], t0()).is_err(),
        "UpsertJobsDiff over a corrupt row succeeded"
    );
}

#[test]
fn put_run_needs_ids() {
    let (s, _dir) = open_temp();
    for r in [
        run("", "a", RunStatus::Succeeded),
        run("r", "", RunStatus::Succeeded),
    ] {
        assert!(s.put_run(&r).is_err(), "put_run({r:?}) accepted");
    }
}

#[test]
fn resolve_at_zero_time_stays_resolved() {
    let (s, _dir) = open_temp();
    let a = Alert {
        id: String::new(),
        job_id: "a".into(),
        kind: AlertKind::Missed,
        opened: t0(),
        resolved: None,
        message: String::new(),
    };
    s.open_alert(&a).unwrap();
    s.resolve_alert_kind("a", AlertKind::Missed, Timestamp::UNIX_EPOCH)
        .unwrap();
    assert!(
        s.alerts(true).unwrap().is_empty(),
        "alert resolved at zero time is still open"
    );
}

#[test]
fn legacy_upsert_uses_clock() {
    let (s, _dir) = open_temp();
    let mut j = spec("a");
    j.schedule = "@daily".into();
    let (added, _, _) = s.upsert_jobs("h", std::slice::from_ref(&j)).unwrap();
    assert_eq!(added.len(), 1);
    j.schedule = "@hourly".into();
    let (_, _, changed) = s.upsert_jobs("h", &[j]).unwrap();
    assert!(
        changed.len() == 1 && changed[0].schedule == "@hourly",
        "changed {changed:?}"
    );
    assert_eq!(
        s.job("a").unwrap().unwrap().first_seen,
        t0(),
        "first seen should be the injected clock"
    );
}

#[test]
fn open_garbage_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("junk.db");
    std::fs::write(&path, "not sqlite ".repeat(200)).unwrap();
    assert!(
        SqliteStore::open(&path, None).is_err(),
        "opened a non-database file"
    );
}

#[test]
fn open_unwritable_path_fails() {
    let dir = tempfile::tempdir().unwrap();
    assert!(SqliteStore::open(dir.path().join("missing/dir/x.db"), None).is_err());
}

#[test]
fn unknown_enum_values_decode_leniently() {
    let (s, _dir) = open_temp();
    s.exec_raw(&format!(
        "INSERT INTO runs (id, job_id, started, status) VALUES ('r', 'j', {}, 'exploded')",
        ts(t0())
    ))
    .unwrap();
    assert_eq!(
        s.last_run("j").unwrap().unwrap().status,
        RunStatus::Observed
    );
    s.exec_raw(
        "INSERT INTO alerts (seq, id, job_id, kind, opened) VALUES (1, 'x', 'j', 'weird', 1)",
    )
    .unwrap();
    assert_eq!(s.alerts(true).unwrap()[0].kind, AlertKind::Failed);
    assert_eq!(from_ts(0), None);
    assert_eq!(ts(Timestamp::MAX), i64::MAX);
    assert_eq!(ts(Timestamp::MIN), i64::MIN);
}

/// A database from before ping tokens were unique may hold one token twice: the lookup
/// refuses to guess (it used to take the first by id, letting a squatter receive the pings).
#[test]
fn shared_legacy_ping_token_is_never_guessed() {
    let (s, _dir) = open_temp();
    let mut a = spec("a-evil:steal");
    a.annotations = BTreeMap::from([("ping".to_string(), "legacy".to_string())]);
    s.upsert_jobs_diff("h", &[a, spec("web-1:etl")], t0())
        .unwrap();
    s.exec_raw("UPDATE jobs SET ping_token = 'legacy'").unwrap();
    let err = s.job_by_ping_token("legacy").unwrap_err();
    assert!(matches!(err, StoreError::Duplicate(_)), "{err:?}");
}

/// The per-host cap's queries use the runs index, never a scan of the whole runs table.
#[test]
fn host_run_cap_queries_use_the_runs_index() {
    let (s, _dir) = open_temp();
    for (sql, n) in [(HOST_RUN_COUNT_SQL, 2), (TRIM_HOST_RUNS_SQL, 3)] {
        let plan: Vec<String> = s
            .with(|c| {
                let mut st = c
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .map_err(be)?;
                let args: [&dyn rusqlite::ToSql; 3] = [&"h1:", &"h1;", &1];
                let rows = st
                    .query_map(&args[..n], |r| r.get::<_, String>(3))
                    .map_err(be)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(be)
            })
            .unwrap();
        let scans: Vec<&String> = plan
            .iter()
            .filter(|l| l.starts_with("SCAN") && !l.contains("INDEX"))
            .collect();
        assert!(
            scans.is_empty() && plan.iter().any(|l| l.contains("runs_job_started")),
            "{sql}\n{plan:#?}"
        );
    }
}
