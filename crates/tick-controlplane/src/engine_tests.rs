//! Port of engine_test.go.
use super::*;
use crate::MemStore;
use crate::notify::Event;
use crate::testutil::*;
use tick_api::AssertionResult;

#[tokio::test]
async fn missed_alert_lifecycle() {
    let f = EngineFixture::new(&[hourly(&[])]);
    // First seen 03:00 -> expects 04:00, grace 5m.
    f.eval(t0() + hours(1) + mins(5)).await;
    assert!(f.open().is_empty(), "alert at exactly expected+grace");
    f.eval(t0() + hours(1) + mins(5) + secs(1)).await;
    let a = f
        .open()
        .remove(&AlertKind::Missed)
        .expect("no missed alert after grace");
    assert!(
        a.message.contains("2026-03-01T04:00:00Z") && a.message.contains("never seen running"),
        "message = {}",
        a.message
    );
    assert!(a.message.contains("(grace 5m0s)"), "{}", a.message);
    // Dedupe: repeated evaluation (even past the next fire time) does not notify again.
    f.eval(t0() + mins(90)).await;
    f.eval(t0() + hours(3)).await;
    let n = f.rec.all();
    assert!(
        n.len() == 1 && n[0].event == Event::Opened && n[0].job.name == "backup",
        "notifications = {n:?}"
    );
    // A successful run resolves it.
    f.put(&succeeded("r1", t0() + hours(3) + mins(10), mins(1)))
        .await;
    assert!(f.open().is_empty(), "success did not resolve missed alert");
    let n = f.rec.all();
    assert!(
        n.len() == 2
            && n[1].event == Event::Resolved
            && n[1].alert.kind == AlertKind::Missed
            && n[1].alert.resolved.is_some(),
        "resolve notification = {n:?}"
    );
    // Next expected is 07:00 now; 06:50 is fine.
    f.eval(t0() + hours(3) + mins(50)).await;
    assert!(f.open().is_empty(), "re-alerted right after resolution");
}

#[tokio::test]
async fn missed_respects_late_annotation() {
    let f = EngineFixture::new(&[hourly(&[("late", "30m")])]);
    f.eval(t0() + hours(1) + mins(20)).await;
    assert!(f.open().is_empty(), "alerted inside late= window");
    f.eval(t0() + hours(1) + mins(31)).await;
    assert!(
        f.open().contains_key(&AlertKind::Missed),
        "no missed alert after late= window"
    );
    assert_eq!(
        f.eng.grace(&hourly(&[("late", "garbage")])),
        DEFAULT_GRACE,
        "invalid late= falls back"
    );
    assert_eq!(
        f.eng.grace(&hourly(&[("late", "-5m")])),
        DEFAULT_GRACE,
        "negative late= falls back"
    );
}

#[tokio::test]
async fn missed_uses_scheduled_time_not_start() {
    let f = EngineFixture::new(&[hourly(&[])]);
    // Agent clock 2s fast: started before the fire time it answers.
    let mut r = succeeded("r1", t0() + hours(1) - secs(2), mins(1));
    r.scheduled = Some(t0() + hours(1));
    f.put(&r).await;
    f.eval(t0() + hours(1) + mins(30)).await;
    assert!(f.open().is_empty(), "false missed alert: {:?}", f.open());
    let rec = JobRecord {
        spec: hourly(&[]),
        first_seen: t0(),
        schedule_changed: t0(),
    };
    assert_eq!(f.eng.next_expected(&rec).unwrap(), Some(t0() + hours(2)));
}

#[tokio::test]
async fn missed_baseline_moves_on_schedule_change() {
    let f = EngineFixture::new(&[hourly(&[])]);
    f.eval(t0() + hours(2)).await;
    assert!(
        f.open().contains_key(&AlertKind::Missed),
        "expected missed alert"
    );
    // Schedule changes at 05:00 to every 4h: the stale missed alert resolves and the
    // baseline restarts from the change (next expected 08:00).
    let mut j = hourly(&[]);
    j.schedule = "every 4h".into();
    let d = f
        .store
        .upsert_jobs_diff("web1", std::slice::from_ref(&j), t0() + hours(2))
        .unwrap();
    assert_eq!(d.changed.len(), 1);
    f.eng.schedule_changed(&j, t0() + hours(2)).await.unwrap();
    assert!(
        f.open().is_empty(),
        "schedule change did not resolve missed alert"
    );
    f.eval(t0() + hours(5) + mins(4)).await;
    assert!(
        f.open().is_empty(),
        "alerted before new expected time + grace"
    );
    f.eval(t0() + hours(5) + mins(6)).await;
    assert_eq!(
        f.open().len(),
        1,
        "no alert after new expected time + grace"
    );
}

#[tokio::test]
async fn unschedulable_jobs_are_skipped() {
    let job = |id: &str, sched: &str| JobSpec {
        id: id.into(),
        host: "h".into(),
        schedule: sched.into(),
        ..Default::default()
    };
    let f = EngineFixture::new(&[
        job("a", "@reboot"),
        job("b", "not a schedule"),
        job("c", ""),
    ]);
    f.eval(t0() + hours(48)).await;
    f.eval(t0() + hours(49)).await;
    assert!(
        f.open().is_empty() && f.rec.all().is_empty(),
        "alerts for unschedulable jobs"
    );
    // The bad schedule is logged once per schedule; a new bad schedule logs again.
    assert_eq!(
        f.eng.bad_sched.lock().unwrap().get("b").map(String::as_str),
        Some("not a schedule")
    );
}

#[tokio::test]
async fn failed_alerts() {
    type Mutate = fn(Run) -> Run;
    let cases: &[(&str, Mutate, &str)] = &[
        (
            "exit code",
            |mut r| {
                (r.status, r.exit_code, r.reason) =
                    (RunStatus::Failed, 2, "pg_dump: connection refused".into());
                r
            },
            "exit code 2; pg_dump: connection refused",
        ),
        (
            "timeout",
            |mut r| {
                r.status = RunStatus::TimedOut;
                r
            },
            "timed out",
        ),
        (
            "assertion",
            |mut r| {
                r.assertions = vec![
                    AssertionResult {
                        key: "expect.minsize".into(),
                        ok: false,
                        detail: "0 B < 1MB".into(),
                    },
                    AssertionResult {
                        key: "expect.file".into(),
                        ok: true,
                        detail: String::new(),
                    },
                ];
                r
            },
            "assertions failed: expect.minsize: 0 B < 1MB",
        ),
    ];
    for (name, mutate, want) in cases {
        let f = EngineFixture::new(&[hourly(&[])]);
        f.put(&mutate(succeeded("r1", t0() + hours(1), mins(1))))
            .await;
        let a = f.open().remove(&AlertKind::Failed);
        assert!(
            a.as_ref().is_some_and(|a| a.message.contains(want)),
            "{name}: alert = {a:?}, want {want:?}"
        );
        // A second failure (next run) is deduped.
        f.put(&mutate(succeeded("r2", t0() + hours(2), mins(1))))
            .await;
        assert_eq!(f.rec.all().len(), 1, "{name}: notifications");
        f.put(&succeeded("r3", t0() + hours(3), mins(1))).await;
        assert!(f.open().is_empty(), "{name}: success did not resolve");
    }
}

#[tokio::test]
async fn failure_message_details() {
    let mut r = succeeded("r9", t0(), mins(1));
    (r.status, r.exit_code, r.attempt) = (RunStatus::Failed, 1, 3);
    r.assertions = vec![AssertionResult {
        key: "expect.exit".into(),
        ok: false,
        detail: String::new(),
    }];
    assert_eq!(
        failure_message(&r),
        "run r9 failed with exit code 1; assertions failed: expect.exit; attempt 3"
    );
}

#[tokio::test]
async fn observed_resolves_only_missed() {
    let f = EngineFixture::new(&[hourly(&[])]);
    let mut fail = succeeded("r1", t0() + mins(10), mins(1));
    fail.status = RunStatus::Failed;
    f.put(&fail).await;
    f.eval(t0() + hours(3)).await;
    assert_eq!(f.open().len(), 2, "want failed+missed, got {:?}", f.open());
    let m = &f.open()[&AlertKind::Missed];
    assert!(
        m.message
            .contains("; last run failed at 2026-03-01T03:10:00Z"),
        "{}",
        m.message
    );
    let mut obs = bare_run("o1", "web1:backup", t0() + hours(3), RunStatus::Observed);
    obs.host = "web1".into();
    f.put(&obs).await;
    let open = f.open();
    assert!(
        !open.contains_key(&AlertKind::Missed) && open.len() == 1,
        "after observed: {open:?}"
    );
}

#[tokio::test]
async fn stale_event_does_not_alert() {
    let f = EngineFixture::new(&[hourly(&[])]);
    f.put(&succeeded("new", t0() + hours(2), mins(1))).await;
    let mut old = succeeded("old", t0() + hours(1), mins(1));
    old.status = RunStatus::Failed;
    f.put(&old).await; // drained from a spool after the newer success
    assert!(f.open().is_empty(), "stale failure alerted: {:?}", f.open());
    assert_eq!(
        f.store.runs("web1:backup", None, 0).unwrap().len(),
        2,
        "stale run not kept in history"
    );
}

#[tokio::test]
async fn too_long_timeout_annotation() {
    let f = EngineFixture::new(&[hourly(&[("timeout", "10m")])]);
    let start = t0() + hours(1);
    f.put(&started("r1", start)).await;
    f.eval(start + mins(10)).await;
    assert!(f.open().is_empty(), "too_long at exactly the timeout");
    f.eval(start + mins(11)).await;
    let a = f.open().remove(&AlertKind::TooLong);
    assert!(
        a.as_ref().is_some_and(
            |a| a.message.contains("timeout=10m0s") && a.message.contains("after 11m0s")
        ),
        "alert = {a:?}"
    );
    // Finishing successfully resolves it.
    f.put(&succeeded("r1", start, mins(12))).await;
    assert!(f.open().is_empty(), "not resolved");
}

#[tokio::test]
async fn too_long_p95() {
    let f = EngineFixture::new(&[hourly(&[])]);
    for i in 0..4 {
        f.put(&succeeded(
            &char::from(b'a' + i as u8).to_string(),
            t0() + hours(i),
            mins(i + 1),
        ))
        .await;
    }
    let start = t0() + hours(10);
    f.put(&started("s", start)).await;
    f.eval(start + hours(1)).await;
    assert!(
        !f.open().contains_key(&AlertKind::TooLong),
        "too_long with fewer than MinSamples successes"
    );

    let f = EngineFixture::new(&[hourly(&[])]);
    for i in 0..5 {
        // durations 1..5m: p95 = 5m, threshold 15m
        f.put(&succeeded(
            &char::from(b'a' + i as u8).to_string(),
            t0() + hours(i),
            mins(i + 1),
        ))
        .await;
    }
    f.put(&started("s", start)).await;
    f.eval(start + mins(14)).await;
    assert!(
        !f.open().contains_key(&AlertKind::TooLong),
        "too_long below 3x p95"
    );
    f.eval(start + mins(16)).await;
    let a = f.open().remove(&AlertKind::TooLong);
    assert!(
        a.as_ref()
            .is_some_and(|a| a.message.contains("3× p95 5m0s")),
        "alert = {a:?}"
    );
}

#[tokio::test]
async fn job_removed_resolves() {
    let f = EngineFixture::new(&[hourly(&[])]);
    f.eval(t0() + hours(3)).await;
    f.eng
        .job_removed(&hourly(&[]), t0() + hours(4))
        .await
        .unwrap();
    assert!(f.open().is_empty(), "removed job still alerting");
}

#[tokio::test]
async fn notifier_error_does_not_fail_ingest() {
    let f = EngineFixture::new(&[hourly(&[])]);
    *f.rec.err.lock().unwrap() = Some("context deadline exceeded".into());
    f.eval(t0() + hours(3)).await;
    assert_eq!(f.open().len(), 1, "alert not stored when delivery fails");
}

#[tokio::test]
async fn evaluate_honours_cancellation() {
    let f = EngineFixture::new(&[hourly(&[])]);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = f.eng.evaluate(t0() + hours(3), &cancel).await;
    assert_eq!(
        err,
        Err(EngineError::Cancelled),
        "Evaluate ignored a cancelled token"
    );
}

#[test]
fn p95_nearest_rank() {
    let ms = |xs: &[i64]| {
        xs.iter()
            .map(|x| SignedDuration::from_millis(*x))
            .collect::<Vec<_>>()
    };
    let cases: &[(Vec<SignedDuration>, i64)] = &[
        (ms(&[7]), 7),
        (ms(&[5, 1, 3, 2, 4]), 5),
        (
            ms(&[
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 100,
            ]),
            19,
        ),
    ];
    for (input, want) in cases {
        assert_eq!(
            p95(input),
            SignedDuration::from_millis(*want),
            "p95({input:?})"
        );
    }
}

/// A store whose every call fails, to check that the engine surfaces store errors.
struct FailingStore;

macro_rules! fail_all {
    ($($name:ident($($arg:ident: $t:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&self, $($arg: $t),*) -> $ret { $(let _ = $arg;)* Err(StoreError::Backend("down".into())) })*
    };
}

impl Store for FailingStore {
    fail_all! {
        upsert_jobs(h: &str, j: &[JobSpec]) -> crate::store::StoreResult<(Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>)>;
        jobs() -> crate::store::StoreResult<Vec<JobSpec>>;
        put_run(r: &Run) -> crate::store::StoreResult<()>;
        runs(j: &str, s: Option<Timestamp>, l: usize) -> crate::store::StoreResult<Vec<Run>>;
        last_run(j: &str) -> crate::store::StoreResult<Option<Run>>;
        open_alert(a: &Alert) -> crate::store::StoreResult<(Alert, bool)>;
        resolve_alerts(j: &str, at: Timestamp) -> crate::store::StoreResult<()>;
        alerts(o: bool) -> crate::store::StoreResult<Vec<Alert>>;
        audit(h: &str, at: Timestamp, m: &str) -> crate::store::StoreResult<()>;
        close() -> crate::store::StoreResult<()>;
        upsert_jobs_diff(h: &str, j: &[JobSpec], at: Timestamp) -> crate::store::StoreResult<crate::store::JobDiff>;
        job_records() -> crate::store::StoreResult<Vec<JobRecord>>;
        job(id: &str) -> crate::store::StoreResult<Option<JobRecord>>;
        job_by_ping_token(t: &str) -> crate::store::StoreResult<Option<JobSpec>>;
        last_started_run(j: &str) -> crate::store::StoreResult<Option<Run>>;
        recent_durations(j: &str, l: usize) -> crate::store::StoreResult<Vec<SignedDuration>>;
        job_alerts(j: &str, o: bool) -> crate::store::StoreResult<Vec<Alert>>;
        resolve_alert_kind(j: &str, k: AlertKind, at: Timestamp) -> crate::store::StoreResult<()>;
        add_audit(e: &tick_api::AuditEntry) -> crate::store::StoreResult<()>;
        audit_log(h: &str, l: usize) -> crate::store::StoreResult<Vec<tick_api::AuditEntry>>;
        put_host_token(h: &str, t: &str, at: Timestamp) -> crate::store::StoreResult<()>;
        host_by_token_hash(t: &str) -> crate::store::StoreResult<Option<String>>;
        revoke_host_tokens(h: &str) -> crate::store::StoreResult<usize>;
        trim_runs(j: &str, k: usize) -> crate::store::StoreResult<usize>;
        delete_runs_before(b: Timestamp) -> crate::store::StoreResult<usize>;
        unregistered_run_jobs(h: &str) -> crate::store::StoreResult<usize>;
        host_run_count(h: &str) -> crate::store::StoreResult<usize>;
        trim_host_runs(h: &str, keep: usize) -> crate::store::StoreResult<usize>;
    }
}

pub(crate) fn failing_store() -> Arc<dyn Store> {
    Arc::new(FailingStore)
}

#[tokio::test]
async fn store_errors_surface() {
    let eng = Engine::new(EngineConfig::new(
        failing_store(),
        Arc::new(crate::schedule::every_sched),
    ));
    let never = CancellationToken::new();
    assert!(eng.evaluate(t0(), &never).await.is_err());
    let r = succeeded("r", t0(), mins(1));
    assert!(eng.observe_run(&r).await.is_err());
    let rec = JobRecord {
        spec: hourly(&[]),
        first_seen: t0(),
        schedule_changed: t0(),
    };
    assert!(eng.next_expected(&rec).is_err());
    assert!(eng.long_run_threshold(&hourly(&[])).is_err());
    assert!(eng.job_removed(&hourly(&[]), t0()).await.is_err());

    // A scheduler that always errors: logged once, never an engine error.
    let ms = MemStore::default();
    ms.upsert_jobs_diff("web1", &[hourly(&[])], t0()).unwrap();
    let store: Arc<dyn Store> = Arc::new(ms);
    let flaky = Arc::new(|_: &str, _: &str, _: Timestamp| {
        Err::<Option<Timestamp>, _>(ScheduleError("bad".into()))
    });
    let eng = Engine::new(EngineConfig::new(store, flaky));
    eng.evaluate(t0() + hours(5), &never).await.unwrap(); // a bad schedule is not an engine error
}

#[tokio::test]
async fn evaluate_joins_per_job_errors() {
    // job_records works, everything else fails.
    struct RecordsOnly(MemStore);
    impl Store for RecordsOnly {
        fn job_records(&self) -> crate::store::StoreResult<Vec<JobRecord>> {
            self.0.job_records()
        }
        fn upsert_jobs_diff(
            &self,
            h: &str,
            j: &[JobSpec],
            at: Timestamp,
        ) -> crate::store::StoreResult<crate::store::JobDiff> {
            self.0.upsert_jobs_diff(h, j, at)
        }
        fail_all! {
            upsert_jobs(h: &str, j: &[JobSpec]) -> crate::store::StoreResult<(Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>)>;
            jobs() -> crate::store::StoreResult<Vec<JobSpec>>;
            put_run(r: &Run) -> crate::store::StoreResult<()>;
            runs(j: &str, s: Option<Timestamp>, l: usize) -> crate::store::StoreResult<Vec<Run>>;
            last_run(j: &str) -> crate::store::StoreResult<Option<Run>>;
            open_alert(a: &Alert) -> crate::store::StoreResult<(Alert, bool)>;
            resolve_alerts(j: &str, at: Timestamp) -> crate::store::StoreResult<()>;
            alerts(o: bool) -> crate::store::StoreResult<Vec<Alert>>;
            audit(h: &str, at: Timestamp, m: &str) -> crate::store::StoreResult<()>;
            close() -> crate::store::StoreResult<()>;
            job(id: &str) -> crate::store::StoreResult<Option<JobRecord>>;
            job_by_ping_token(t: &str) -> crate::store::StoreResult<Option<JobSpec>>;
            last_started_run(j: &str) -> crate::store::StoreResult<Option<Run>>;
            recent_durations(j: &str, l: usize) -> crate::store::StoreResult<Vec<SignedDuration>>;
            job_alerts(j: &str, o: bool) -> crate::store::StoreResult<Vec<Alert>>;
            resolve_alert_kind(j: &str, k: AlertKind, at: Timestamp) -> crate::store::StoreResult<()>;
            add_audit(e: &tick_api::AuditEntry) -> crate::store::StoreResult<()>;
            audit_log(h: &str, l: usize) -> crate::store::StoreResult<Vec<tick_api::AuditEntry>>;
            put_host_token(h: &str, t: &str, at: Timestamp) -> crate::store::StoreResult<()>;
            host_by_token_hash(t: &str) -> crate::store::StoreResult<Option<String>>;
            revoke_host_tokens(h: &str) -> crate::store::StoreResult<usize>;
            trim_runs(j: &str, k: usize) -> crate::store::StoreResult<usize>;
            delete_runs_before(b: Timestamp) -> crate::store::StoreResult<usize>;
            unregistered_run_jobs(h: &str) -> crate::store::StoreResult<usize>;
            host_run_count(h: &str) -> crate::store::StoreResult<usize>;
            trim_host_runs(h: &str, keep: usize) -> crate::store::StoreResult<usize>;
        }
    }
    let s = RecordsOnly(MemStore::default());
    s.upsert_jobs_diff("web1", &[hourly(&[])], t0()).unwrap();
    let eng = Engine::new(EngineConfig::new(
        Arc::new(s),
        Arc::new(crate::schedule::every_sched),
    ));
    let err = eng
        .evaluate(t0() + hours(5), &CancellationToken::new())
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("job web1:backup: missed: down")
            && msg.contains("job web1:backup: too_long: down"),
        "{msg}"
    );
}
