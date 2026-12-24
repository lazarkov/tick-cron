//! A conformance suite every [`Store`] implementation must pass.
//!
//! Each check panics (via `assert!`) on the first violation. Run them all with [`run_all`], or
//! generate one `#[test]` per check with [`store_conformance!`](crate::store_conformance).
use crate::store::{Store, StoreError};
use jiff::{SignedDuration, Timestamp};
use std::collections::BTreeMap;
use tick_api::{Alert, AlertKind, AssertionResult, AuditEntry, JobSpec, Run, RunStatus};

/// The fixed reference time used by the suite: 2026-01-02T03:00:00Z.
pub fn t0() -> Timestamp {
    Timestamp::from_second(1_767_322_800).expect("valid")
}

/// A check of the suite.
pub type Check = fn(&dyn Store);

/// The suite's checks, in order.
pub const CASES: &[(&str, Check)] = &[
    ("UpsertDiff", upsert_diff),
    ("UpsertConflict", upsert_conflict),
    ("ScheduleChangedTimestamp", schedule_changed_timestamp),
    ("LegacyUpsertJobs", legacy_upsert),
    ("PingToken", ping_token),
    ("RunsOrderingAndLimits", runs_ordering_and_limits),
    ("RunNoRegression", run_no_regression),
    ("RunValidation", run_validation),
    ("Durations", durations),
    ("AlertDedupeResolve", alerts),
    ("Audit", audit),
    ("HostTokens", host_tokens),
    ("RunOwner", run_owner),
    ("PingTokenUnique", ping_token_unique),
    ("RunRetention", run_retention),
    ("UnregisteredRunJobs", unregistered_run_jobs),
    ("HostRunCap", host_run_cap),
];

/// Runs check `name` against `s`, then closes `s`. Panics if the check fails or does not exist.
pub fn check(name: &str, s: &dyn Store) {
    let (_, f) = CASES
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("no check {name}"));
    f(s);
    let _ = s.close();
}

/// Runs every check, each against a fresh store from `new_store`.
pub fn run_all(new_store: &dyn Fn() -> Box<dyn Store>) {
    for (name, _) in CASES {
        check(name, &*new_store());
    }
}

/// Generates one `#[test]` per conformance check. `$ctor` is an expression evaluating to a
/// `fn() -> (Box<dyn Store>, Box<dyn std::any::Any>)`; the second value (e.g. a temp dir) is
/// kept alive for the duration of the check.
#[macro_export]
macro_rules! store_conformance {
    ($ctor:expr) => {
        $crate::store_conformance!(@each $ctor;
            upsert_diff "UpsertDiff",
            upsert_conflict "UpsertConflict",
            schedule_changed_timestamp "ScheduleChangedTimestamp",
            legacy_upsert_jobs "LegacyUpsertJobs",
            ping_token "PingToken",
            runs_ordering_and_limits "RunsOrderingAndLimits",
            run_no_regression "RunNoRegression",
            run_validation "RunValidation",
            durations "Durations",
            alert_dedupe_resolve "AlertDedupeResolve",
            audit "Audit",
            host_tokens "HostTokens",
            run_owner "RunOwner",
            ping_token_unique "PingTokenUnique",
            run_retention "RunRetention",
            unregistered_run_jobs "UnregisteredRunJobs",
            host_run_cap "HostRunCap"
        );
    };
    (@each $ctor:expr; $($fn_name:ident $check:literal),*) => {
        $(
            #[test]
            fn $fn_name() {
                let (store, _guard) = ($ctor)();
                $crate::storetest::check($check, &*store);
            }
        )*
    };
}

fn job(host: &str, id: &str, sched: &str) -> JobSpec {
    JobSpec {
        id: id.into(),
        host: host.into(),
        name: id.into(),
        schedule: sched.into(),
        command: format!("/bin/{id}"),
        source: "/etc/crontab:1".into(),
        ..Default::default()
    }
}

fn ann(k: &str, v: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(k.to_string(), v.to_string())])
}

fn ids(js: &[JobSpec]) -> Vec<&str> {
    js.iter().map(|j| j.id.as_str()).collect()
}

fn mins(n: i64) -> SignedDuration {
    SignedDuration::from_mins(n)
}

fn hours(n: i64) -> SignedDuration {
    SignedDuration::from_hours(n)
}

fn run(id: &str, job: &str, started: Timestamp, st: RunStatus) -> Run {
    Run {
        id: id.into(),
        job_id: job.into(),
        host: "h1".into(),
        scheduled: Some(started),
        started,
        finished: (st != RunStatus::Started).then(|| started + mins(1)),
        status: st,
        exit_code: 0,
        attempt: 1,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    }
}

fn alert(job: &str, kind: AlertKind, opened: Timestamp, msg: &str) -> Alert {
    Alert {
        id: String::new(),
        job_id: job.into(),
        kind,
        opened,
        resolved: None,
        message: msg.into(),
    }
}

fn upsert_diff(s: &dyn Store) {
    let (mut a, b, c) = (
        job("h1", "a", "* * * * *"),
        job("h1", "b", "0 * * * *"),
        job("h1", "c", "@daily"),
    );
    a.annotations = ann("late", "10m");
    let d = s
        .upsert_jobs_diff("h1", &[c.clone(), a.clone(), b.clone()], t0())
        .unwrap();
    assert!(
        ids(&d.added) == ["a", "b", "c"] && d.removed.len() + d.changed.len() == 0,
        "first push diff = {d:?}"
    );
    // Same push again: no diff.
    let d = s
        .upsert_jobs_diff("h1", &[a.clone(), b.clone(), c], t0() + mins(1))
        .unwrap();
    assert!(
        d.added.len() + d.removed.len() + d.changed.len() == 0,
        "idempotent push diff = {d:?}"
    );
    // Change b's schedule, change a's annotations, drop c, add e.
    let mut b2 = b;
    b2.schedule = "*/5 * * * *".into();
    let mut a2 = a;
    a2.annotations = ann("late", "20m");
    let e = job("h1", "e", "@hourly");
    let d = s
        .upsert_jobs_diff("h1", &[a2, b2, e], t0() + mins(2))
        .unwrap();
    assert!(
        ids(&d.added) == ["e"] && ids(&d.removed) == ["c"] && d.changed.len() == 2,
        "diff = {d:?}"
    );
    let c0 = &d.changed[0];
    assert!(
        c0.new.id == "a"
            && c0.old.annotations["late"] == "10m"
            && c0.new.annotations["late"] == "20m",
        "changed[0] = {c0:?}"
    );
    let c1 = &d.changed[1];
    assert!(
        c1.old.schedule == "0 * * * *" && c1.new.schedule == "*/5 * * * *",
        "changed[1] = {c1:?}"
    );
    let jobs = s.jobs().unwrap();
    assert_eq!(ids(&jobs), ["a", "b", "e"]);
    assert!(
        jobs[0].annotations["late"] == "20m" && jobs[1].schedule == "*/5 * * * *",
        "stored jobs not updated: {jobs:?}"
    );
    // Other hosts are untouched by h1's push.
    s.upsert_jobs_diff("h2", &[job("h2", "x", "@daily")], t0())
        .unwrap();
    s.upsert_jobs_diff("h1", &[], t0() + mins(3)).unwrap();
    assert_eq!(ids(&s.jobs().unwrap()), ["x"], "after empty h1 push");
}

fn upsert_conflict(s: &dyn Store) {
    s.upsert_jobs_diff("h1", &[job("h1", "a", "@daily")], t0())
        .unwrap();
    let err = s.upsert_jobs_diff(
        "h2",
        &[job("h2", "b", "@daily"), job("h2", "a", "@daily")],
        t0(),
    );
    assert!(
        matches!(err, Err(StoreError::Conflict(_))),
        "err = {err:?}, want Conflict"
    );
    let jobs = s.jobs().unwrap();
    assert!(
        ids(&jobs) == ["a"] && jobs[0].host == "h1",
        "conflicting push must not partially apply: {jobs:?}"
    );
}

fn schedule_changed_timestamp(s: &dyn Store) {
    let mut a = job("h1", "a", "@daily");
    s.upsert_jobs_diff("h1", std::slice::from_ref(&a), t0())
        .unwrap();
    a.command = "/bin/other".into();
    s.upsert_jobs_diff("h1", std::slice::from_ref(&a), t0() + hours(1))
        .unwrap();
    let r = s.job("a").unwrap().expect("job a");
    assert!(
        r.first_seen == t0() && r.schedule_changed == t0(),
        "command change must not move timestamps: {r:?}"
    );
    a.schedule = "@hourly".into();
    s.upsert_jobs_diff("h1", std::slice::from_ref(&a), t0() + hours(2))
        .unwrap();
    let r = s.job("a").unwrap().expect("job a");
    assert!(
        r.first_seen == t0() && r.schedule_changed == t0() + hours(2),
        "schedule change timestamps: {r:?}"
    );
    let recs = s.job_records().unwrap();
    assert!(
        recs.len() == 1
            && recs[0].spec.schedule == "@hourly"
            && recs[0].first_seen == t0()
            && recs[0].schedule_changed == t0() + hours(2),
        "records = {recs:?}"
    );
    assert!(s.job("nope").unwrap().is_none(), "Job(nope) found");
}

fn legacy_upsert(s: &dyn Store) {
    let (added, removed, changed) = s.upsert_jobs("h1", &[job("h1", "a", "@daily")]).unwrap();
    assert!(
        added.len() == 1 && removed.len() + changed.len() == 0,
        "got {added:?} {removed:?} {changed:?}"
    );
    let (_, _, changed) = s.upsert_jobs("h1", &[job("h1", "a", "@hourly")]).unwrap();
    assert!(
        changed.len() == 1 && changed[0].schedule == "@hourly",
        "changed = {changed:?}"
    );
}

fn ping_token(s: &dyn Store) {
    let mut a = job("gha", "deploy", "0 4 * * *");
    a.annotations = ann("ping", "tok123");
    s.upsert_jobs_diff("gha", &[a, job("gha", "other", "@daily")], t0())
        .unwrap();
    let got = s.job_by_ping_token("tok123").unwrap();
    assert!(
        got.as_ref().is_some_and(|j| j.id == "deploy"),
        "JobByPingToken = {got:?}"
    );
    assert!(
        s.job_by_ping_token("nope").unwrap().is_none(),
        "unknown token matched"
    );
    assert!(
        s.job_by_ping_token("").unwrap().is_none(),
        "empty token matched"
    );
}

fn letter(i: u8) -> String {
    char::from(b'a' + i).to_string()
}

fn runs_ordering_and_limits(s: &dyn Store) {
    for i in 0..5u8 {
        s.put_run(&run(
            &letter(i),
            "j",
            t0() + hours(i64::from(i)),
            RunStatus::Succeeded,
        ))
        .unwrap();
    }
    let mut r = run("z", "other", t0(), RunStatus::Failed);
    r.assertions = vec![AssertionResult {
        key: "expect.file".into(),
        ok: false,
        detail: "missing".into(),
    }];
    (r.stdout_tail, r.stderr_tail, r.exit_code, r.reason) =
        ("out".into(), "err".into(), 3, "exit 3".into());
    s.put_run(&r).unwrap();

    let all = s.runs("j", None, 0).unwrap();
    assert!(
        all.len() == 5 && all[0].id == "e" && all[4].id == "a",
        "runs newest first: {all:?}"
    );
    let lim = s.runs("j", None, 2).unwrap();
    assert!(lim.len() == 2 && lim[1].id == "d", "limit: {lim:?}");
    let since = s.runs("j", Some(t0() + hours(3)), 0).unwrap();
    assert_eq!(since.len(), 2, "since: {since:?}");
    let last = s.last_run("j").unwrap().expect("last run");
    assert!(
        last.id == "e"
            && last.started == t0() + hours(4)
            && last.finished == Some(t0() + hours(4) + mins(1)),
        "last = {last:?}"
    );
    assert!(s.last_run("none").unwrap().is_none(), "LastRun(none) found");
    let got = s.last_run("other").unwrap().expect("other");
    assert!(
        got.exit_code == 3
            && got.reason == "exit 3"
            && got.stdout_tail == "out"
            && got.stderr_tail == "err"
            && got.assertions.len() == 1
            && got.assertions[0].detail == "missing"
            && got.status == RunStatus::Failed
            && got.attempt == 1,
        "round trip = {got:?}"
    );
    s.put_run(&run("s1", "j", t0() + hours(5), RunStatus::Started))
        .unwrap();
    let sr = s.last_started_run("j").unwrap();
    assert!(
        sr.as_ref()
            .is_some_and(|r| r.id == "s1" && r.finished.is_none()),
        "LastStartedRun = {sr:?}"
    );
    assert!(
        s.last_started_run("other").unwrap().is_none(),
        "LastStartedRun(other) found"
    );
}

fn run_no_regression(s: &dyn Store) {
    s.put_run(&run("r", "j", t0(), RunStatus::Started)).unwrap();
    s.put_run(&run("r", "j", t0(), RunStatus::Succeeded))
        .unwrap();
    s.put_run(&run("r", "j", t0(), RunStatus::Started)).unwrap(); // late duplicate start
    let got = s.last_run("j").unwrap().expect("run");
    assert!(
        got.status == RunStatus::Succeeded && got.finished.is_some(),
        "regressed: {got:?}"
    );
    // Finished -> finished (e.g. retried attempt result) replaces.
    s.put_run(&run("r", "j", t0(), RunStatus::Failed)).unwrap();
    let got = s.last_run("j").unwrap().expect("run");
    assert_eq!(got.status, RunStatus::Failed, "finished overwrite: {got:?}");
}

fn run_validation(s: &dyn Store) {
    let mut r = run("", "j", t0(), RunStatus::Succeeded);
    assert!(s.put_run(&r).is_err(), "run without id accepted");
    (r.id, r.job_id) = ("x".into(), String::new());
    assert!(s.put_run(&r).is_err(), "run without job_id accepted");
}

fn durations(s: &dyn Store) {
    for i in 0..4u8 {
        let mut r = run(
            &letter(i),
            "j",
            t0() + hours(i64::from(i)),
            RunStatus::Succeeded,
        );
        r.finished = Some(r.started + SignedDuration::from_secs(i64::from(i) + 1));
        s.put_run(&r).unwrap();
    }
    s.put_run(&run("f", "j", t0() + hours(10), RunStatus::Failed))
        .unwrap();
    s.put_run(&run("s", "j", t0() + hours(11), RunStatus::Started))
        .unwrap();
    let ds = s.recent_durations("j", 3).unwrap();
    assert!(
        ds.len() == 3
            && ds[0] == SignedDuration::from_secs(4)
            && ds[2] == SignedDuration::from_secs(2),
        "durations = {ds:?}"
    );
}

fn alerts(s: &dyn Store) {
    let (a1, existed) = s
        .open_alert(&alert("j", AlertKind::Failed, t0(), "boom"))
        .unwrap();
    assert!(
        !existed && !a1.id.is_empty(),
        "first open: {a1:?} existed={existed}"
    );
    let (a2, existed) = s
        .open_alert(&alert("j", AlertKind::Failed, t0() + mins(1), "again"))
        .unwrap();
    assert!(
        existed && a2.id == a1.id && a2.message == "boom" && a2.opened == t0(),
        "dedupe: {a2:?} existed={existed}"
    );
    let (m, _) = s
        .open_alert(&alert("j", AlertKind::Missed, t0() + mins(2), ""))
        .unwrap();
    s.open_alert(&alert("k", AlertKind::Failed, t0() + mins(3), ""))
        .unwrap();

    let open = s.alerts(true).unwrap();
    assert!(open.len() == 3 && open[0].job_id == "k", "open = {open:?}");
    s.resolve_alert_kind("j", AlertKind::Missed, t0() + hours(1))
        .unwrap();
    let ja = s.job_alerts("j", true).unwrap();
    assert!(
        ja.len() == 1 && ja[0].kind == AlertKind::Failed,
        "after kind resolve = {ja:?}"
    );
    s.resolve_alerts("j", t0() + hours(2)).unwrap();
    let open = s.alerts(true).unwrap();
    assert!(
        open.len() == 1 && open[0].job_id == "k",
        "after resolve = {open:?}"
    );
    let all = s.alerts(false).unwrap();
    assert_eq!(all.len(), 3, "all = {all:?}");
    for a in s.job_alerts("j", false).unwrap() {
        assert!(a.resolved.is_some(), "unresolved: {a:?}");
        if a.id == m.id {
            assert_eq!(a.resolved, Some(t0() + hours(1)), "missed resolved at");
        }
    }
    // A new alert of a resolved kind opens fresh.
    let (a3, existed) = s
        .open_alert(&alert("j", AlertKind::Failed, t0() + hours(3), ""))
        .unwrap();
    assert!(
        !existed && a3.id != a1.id,
        "reopen after resolve: {a3:?} existed={existed}"
    );
}

fn audit(s: &dyn Store) {
    let entry = |host: &str, at, actor: &str, job: &str, action: &str, msg: &str| AuditEntry {
        id: 0,
        host: host.into(),
        at,
        actor: actor.into(),
        job_id: job.into(),
        action: action.into(),
        message: msg.into(),
    };
    s.audit("h1", t0(), "legacy").unwrap();
    s.add_audit(&entry(
        "h2",
        t0() + mins(1),
        "admin",
        "x",
        "added",
        "added x",
    ))
    .unwrap();
    s.add_audit(&entry(
        "h1",
        t0() + mins(2),
        "host:h1",
        "a",
        "removed",
        "removed a",
    ))
    .unwrap();
    let all = s.audit_log("", 0).unwrap();
    assert!(
        all.len() == 3
            && all[0].message == "removed a"
            && all[2].message == "legacy"
            && all[0].id > all[1].id,
        "audit = {all:?}"
    );
    let h1 = s.audit_log("h1", 1).unwrap();
    assert!(
        h1.len() == 1
            && h1[0].actor == "host:h1"
            && h1[0].job_id == "a"
            && h1[0].action == "removed"
            && h1[0].at == t0() + mins(2),
        "h1 audit = {h1:?}"
    );
}

fn host_tokens(s: &dyn Store) {
    s.put_host_token("web1", "hash1", t0()).unwrap();
    assert_eq!(
        s.host_by_token_hash("hash1").unwrap().as_deref(),
        Some("web1")
    );
    assert!(
        s.host_by_token_hash("nope").unwrap().is_none(),
        "unknown hash matched"
    );
    s.put_host_token("web1", "hash2", t0()).unwrap();
    s.put_host_token("web2", "hash3", t0()).unwrap();
    assert_eq!(s.revoke_host_tokens("web1").unwrap(), 2);
    assert!(
        s.host_by_token_hash("hash1").unwrap().is_none()
            && s.host_by_token_hash("hash2").unwrap().is_none(),
        "revoked token still valid"
    );
    assert_eq!(
        s.host_by_token_hash("hash3").unwrap().as_deref(),
        Some("web2"),
        "revoking web1 touched web2"
    );
    assert_eq!(s.revoke_host_tokens("web1").unwrap(), 0);
}

/// A run ID reported by one host cannot be replaced by another.
fn run_owner(s: &dyn Store) {
    s.put_run(&run("r", "h1:j", t0(), RunStatus::Failed))
        .unwrap();
    let mut forged = run("r", "h2:x", t0(), RunStatus::Succeeded);
    forged.host = "h2".into();
    let err = s.put_run(&forged).unwrap_err();
    assert!(
        matches!(err, StoreError::Duplicate(_)),
        "foreign overwrite: {err:?}"
    );
    let got = s.last_run("h1:j").unwrap().expect("run");
    assert!(
        got.status == RunStatus::Failed && got.host == "h1",
        "replaced by another host: {got:?}"
    );
    assert!(s.last_run("h2:x").unwrap().is_none());
}

/// Ping tokens are unique across jobs; a push may move a host's own token between its jobs.
fn ping_token_unique(s: &dyn Store) {
    let with = |host: &str, id: &str, tok: &str| {
        let mut j = job(host, id, "@daily");
        j.annotations = ann("ping", tok);
        j
    };
    s.upsert_jobs_diff("h1", &[with("h1", "h1:a", "tok")], t0())
        .unwrap();
    let err = s
        .upsert_jobs_diff("h2", &[with("h2", "h2:b", "tok")], t0())
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Duplicate(_)),
        "another host took a ping token: {err:?}"
    );
    assert!(s.job("h2:b").unwrap().is_none(), "conflicting push applied");
    let err = s
        .upsert_jobs_diff(
            "h2",
            &[with("h2", "h2:b", "t2"), with("h2", "h2:c", "t2")],
            t0(),
        )
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Duplicate(_)),
        "one push, two jobs, one token: {err:?}"
    );
    // The owner may move its token to another of its jobs.
    s.upsert_jobs_diff("h1", &[with("h1", "h1:z", "tok")], t0())
        .unwrap();
    let got = s.job_by_ping_token("tok").unwrap();
    assert!(got.is_some_and(|j| j.id == "h1:z"), "moved token");
}

/// trim_runs keeps the newest N; delete_runs_before keeps each job's newest run.
fn run_retention(s: &dyn Store) {
    for i in 0..5u8 {
        let at = t0() + hours(i64::from(i));
        s.put_run(&run(&format!("j{i}"), "j", at, RunStatus::Succeeded))
            .unwrap();
        s.put_run(&run(&format!("k{i}"), "k", at, RunStatus::Succeeded))
            .unwrap();
    }
    assert_eq!(s.trim_runs("j", 10).unwrap(), 0);
    assert_eq!(s.trim_runs("j", 2).unwrap(), 3);
    let left: Vec<String> = s
        .runs("j", None, 0)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(left, ["j4", "j3"], "trim kept the wrong runs");
    assert_eq!(s.runs("k", None, 0).unwrap().len(), 5, "trim touched job k");
    // Everything is old: only each job's newest run survives.
    let n = s.delete_runs_before(t0() + hours(100)).unwrap();
    assert_eq!(n, 1 + 4, "deleted {n}");
    let ids = |j: &str| -> Vec<String> {
        s.runs(j, None, 0)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    };
    assert_eq!(ids("j"), ["j4"]);
    assert_eq!(ids("k"), ["k4"]);
    s.put_run(&run("k5", "k", t0() + hours(5), RunStatus::Succeeded))
        .unwrap();
    assert_eq!(s.delete_runs_before(t0() + hours(5)).unwrap(), 1);
    assert_eq!(ids("k"), ["k5"]);
    assert_eq!(s.delete_runs_before(t0()).unwrap(), 0);
}

/// Distinct job IDs of a host with runs but no inventory entry.
fn unregistered_run_jobs(s: &dyn Store) {
    s.upsert_jobs_diff("h1", &[job("h1", "h1:known", "@daily")], t0())
        .unwrap();
    for (id, j) in [
        ("1", "h1:known"),
        ("2", "h1:adhoc"),
        ("3", "h1:adhoc"),
        ("4", "h1:other"),
        ("5", "h10:x"),
        ("6", "h2:y"),
    ] {
        s.put_run(&run(id, j, t0(), RunStatus::Succeeded)).unwrap();
    }
    assert_eq!(s.unregistered_run_jobs("h1").unwrap(), 2);
    assert_eq!(s.unregistered_run_jobs("h10").unwrap(), 1);
    assert_eq!(s.unregistered_run_jobs("h3").unwrap(), 0);
}

/// host_run_count counts a host's namespace; trim_host_runs deletes its oldest runs first,
/// never a job's newest, and leaves other hosts (also `h10`, which shares a prefix) alone.
fn host_run_cap(s: &dyn Store) {
    let jobs = [
        job("h1", "h1:a", "@hourly"),
        job("h1", "h1:b", "@daily"),
        job("h1", "h1:c", "@hourly"),
    ];
    s.upsert_jobs_diff("h1", &jobs, t0()).unwrap();
    s.upsert_jobs_diff("h2", &[job("h2", "h2:y", "@hourly")], t0())
        .unwrap();
    for i in 0..5 {
        s.put_run(&run(
            &format!("a{i}"),
            "h1:a",
            t0() + hours(i),
            RunStatus::Succeeded,
        ))
        .unwrap();
    }
    // h1:b's only run is the host's oldest, and must survive.
    s.put_run(&run("b0", "h1:b", t0() - hours(1), RunStatus::Succeeded))
        .unwrap();
    s.put_run(&run("c0", "h1:c", t0() + hours(10), RunStatus::Succeeded))
        .unwrap();
    s.put_run(&run("c1", "h1:c", t0() + hours(11), RunStatus::Started))
        .unwrap();
    for i in 0..3 {
        let at = t0() - hours(50 + i);
        s.put_run(&run(&format!("x{i}"), "h10:x", at, RunStatus::Succeeded))
            .unwrap();
        s.put_run(&run(&format!("y{i}"), "h2:y", at, RunStatus::Succeeded))
            .unwrap();
    }
    let count = |h: &str| s.host_run_count(h).unwrap();
    assert_eq!(
        (count("h1"), count("h10"), count("h2"), count("h")),
        (8, 3, 3, 0),
        "host_run_count of h1, h10, h2, h"
    );
    let ids = |j: &str| -> Vec<String> {
        s.runs(j, None, 0)
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect()
    };
    assert_eq!(
        s.trim_host_runs("h1", 8).unwrap(),
        0,
        "trimmed under the cap"
    );
    assert_eq!(s.trim_host_runs("h1", 4).unwrap(), 4);
    assert_eq!(ids("h1:a"), ["a4"], "the oldest runs go first");
    assert_eq!(ids("h1:b"), ["b0"], "a job's newest run was deleted");
    assert_eq!(ids("h1:c"), ["c1", "c0"]);
    // Only c0 is not some job's newest run.
    assert_eq!(s.trim_host_runs("h1", 1).unwrap(), 1);
    assert_eq!(s.trim_host_runs("h1", 0).unwrap(), 0);
    assert_eq!(
        (ids("h1:a"), ids("h1:b"), ids("h1:c")),
        (vec!["a4".into()], vec!["b0".into()], vec!["c1".to_string()]),
        "each job keeps its newest run"
    );
    assert_eq!(count("h1"), 3);
    assert_eq!(ids("h10:x"), ["x0", "x1", "x2"], "h10 was trimmed with h1");
    assert_eq!(ids("h2:y"), ["y0", "y1", "y2"], "h2 was trimmed");
    assert_eq!(s.trim_host_runs("h2", 1).unwrap(), 2);
    assert_eq!(ids("h2:y"), ["y0"]);
    assert_eq!(count("h10"), 3);
}

#[cfg(test)]
mod mutants;
