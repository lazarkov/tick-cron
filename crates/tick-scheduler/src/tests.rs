//! Port of scheduler_test.go: test schedules, a fake clock, a fake executor.
use super::*;
use std::collections::BTreeMap;
use std::thread;

/// Fires at multiples of `d` since the Unix epoch.
struct Every(Duration);

impl Schedule for Every {
    fn next(&self, t: Timestamp) -> Option<Timestamp> {
        let d = self.0.as_nanos() as i64;
        Some(go::add_nanos(go::truncate(t, d), d))
    }
}

/// Fires once a day at hh:mm UTC.
struct Daily(i8, i8);

impl Schedule for Daily {
    fn next(&self, t: Timestamp) -> Option<Timestamp> {
        let z = t.to_zoned(TimeZone::UTC);
        let c = z
            .date()
            .at(self.0, self.1, 0, 0)
            .to_zoned(TimeZone::UTC)
            .ok()?;
        let c = if c.timestamp() > t {
            c
        } else {
            c.tomorrow().ok()?
        };
        Some(c.timestamp())
    }
}

/// Never fires.
struct Never;

impl Schedule for Never {
    fn next(&self, _: Timestamp) -> Option<Timestamp> {
        None
    }
}

fn every(d: Duration) -> Option<Arc<dyn Schedule>> {
    Some(Arc::new(Every(d)))
}

fn minute() -> Duration {
    Duration::from_secs(60)
}

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn base() -> Timestamp {
    ts("2026-12-03T10:00:30Z")
}

fn add(t: Timestamp, secs: i64) -> Timestamp {
    go::add_nanos(t, secs * go::SECOND)
}

fn hms(t: Timestamp) -> String {
    t.to_zoned(TimeZone::UTC).strftime("%H:%M:%S").to_string()
}

fn times(due: &[Due]) -> Vec<String> {
    due.iter()
        .map(|d| {
            format!(
                "{}@{}{}",
                d.job_id,
                hms(d.scheduled),
                if d.catch_up { "+catchup" } else { "" }
            )
        })
        .collect()
}

fn no_history(_: &str) -> Option<Timestamp> {
    None
}

fn pj(id: &str, schedule: Option<Arc<dyn Schedule>>, catch_up: bool) -> PlanJob {
    PlanJob {
        id: id.into(),
        schedule,
        catch_up,
    }
}

#[test]
fn test_planner_normal_ticks() {
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], base(), &no_history);
    assert_eq!(p.next_wake(), Some(add(base(), 30)));
    let (due, _) = p.step(add(base(), 29));
    assert!(due.is_empty(), "fired early: {:?}", times(&due));
    let (due, missed) = p.step(go::add_nanos(base(), 30 * go::SECOND + 2 * go::MILLISECOND));
    assert_eq!(times(&due), vec!["m@10:01:00"]);
    assert!(missed.is_empty());
    // Same instant again: no double-fire.
    let (due, _) = p.step(add(base(), 31));
    assert!(due.is_empty(), "double fire: {:?}", times(&due));
}

#[test]
fn test_planner_start_within_fire_second() {
    let start = ts("2026-12-03T10:00:00.3Z");
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], start, &no_history);
    let (due, _) = p.step(start);
    assert_eq!(times(&due), vec!["m@10:00:00"]);
}

#[test]
fn test_planner_small_jump_runs_each() {
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], base(), &no_history);
    let (due, missed) = p.step(add(base(), 3 * 60 + 1)); // host paused ~3 min
    assert_eq!(times(&due), vec!["m@10:01:00", "m@10:02:00", "m@10:03:00"]);
    assert!(missed.is_empty());
}

#[test]
fn test_planner_large_jump_catch_up_off() {
    let mut p = Planner::new(
        vec![pj("d", Some(Arc::new(Daily(2, 0))), false)],
        base(),
        &no_history,
    );
    // Jump three days ahead to 10:00:30 → missed 3 dailies at 02:00 on Dec 4, 5, 6.
    let (due, missed) = p.step(add(base(), 72 * 3600));
    assert!(due.is_empty(), "ran without catch-up: {:?}", times(&due));
    assert!(
        missed.len() == 1
            && missed[0].count == 3
            && !missed[0].caught_up
            && missed[0].first == ts("2026-12-04T02:00:00Z")
            && missed[0].last == ts("2026-12-06T02:00:00Z"),
        "missed = {missed:?}"
    );
    assert_eq!(p.next_fire("d"), Some(ts("2026-12-07T02:00:00Z")));
}

#[test]
fn test_planner_large_jump_catch_up_on() {
    let mut p = Planner::new(
        vec![pj("d", Some(Arc::new(Daily(2, 0))), true)],
        base(),
        &no_history,
    );
    let (due, missed) = p.step(add(base(), 72 * 3600));
    assert_eq!(times(&due), vec!["d@02:00:00+catchup"]);
    assert!(missed.len() == 1 && missed[0].caught_up, "{missed:?}");
    assert_eq!(
        due[0].scheduled,
        ts("2026-12-06T02:00:00Z"),
        "catch-up should be the latest missed"
    );
    let (due, _) = p.step(add(base(), 72 * 3600 + 60));
    assert!(due.is_empty(), "caught up twice: {:?}", times(&due));
}

#[test]
fn test_planner_missed_and_on_time_coalesce() {
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], base(), &no_history);
    let (due, missed) = p.step(add(base(), 3600)); // 60 fires; only the last ~5 are on time
    assert!(
        due.len() == 5 && missed.len() == 1 && missed[0].count == 55 && missed[0].caught_up,
        "due {:?} missed {missed:?}",
        times(&due)
    );
}

#[test]
fn test_planner_max_burst() {
    let mut p = Planner::new(
        vec![pj("s", every(Duration::from_secs(1)), false)],
        base(),
        &no_history,
    );
    p.max_burst = 10;
    let (due, missed) = p.step(add(base(), 60));
    // 10:00:30 .. 10:01:30 inclusive
    assert!(
        due.len() == 10 && missed.len() == 1 && missed[0].count == 51,
        "due {} missed {missed:?}",
        due.len()
    );
    assert_eq!(
        due[9].scheduled,
        add(base(), 60),
        "burst should keep the newest fires"
    );
    assert!(missed[0].caught_up && missed[0].first == base() && missed[0].last == add(base(), 50));
}

#[test]
fn test_planner_backward_jump_no_double_fire() {
    let start = ts("2026-12-03T10:59:30Z");
    let mut p = Planner::new(
        vec![
            pj("h", every(Duration::from_secs(3600)), false),
            pj("m", every(minute()), false),
        ],
        start,
        &no_history,
    );
    let (due, _) = p.step(ts("2026-12-03T11:00:01Z"));
    assert_eq!(due.len(), 2, "{:?}", times(&due)); // h@11:00 and m@11:00
    // Clock steps back 30 minutes (NTP correction): nothing that already ran runs again.
    for at in [
        "2026-12-03T10:30:00Z",
        "2026-12-03T10:45:00Z",
        "2026-12-03T11:00:30Z",
    ] {
        let (due, missed) = p.step(ts(at));
        assert!(
            due.is_empty() && missed.is_empty(),
            "at {at}: due {:?} missed {missed:?}",
            times(&due)
        );
    }
    let (due, _) = p.step(ts("2026-12-03T11:01:00Z"));
    assert_eq!(
        times(&due),
        vec!["m@11:01:00"],
        "after catching up with the clock"
    );
}

#[test]
fn test_planner_large_backward_jump_resets() {
    let future = ts("2027-06-01T00:00:30Z"); // clock was wildly wrong
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], future, &no_history);
    p.step(add(future, 30));
    let (due, _) = p.step(base()); // corrected back to December
    assert!(due.is_empty(), "{:?}", times(&due));
    let (due, _) = p.step(add(base(), 30));
    assert_eq!(times(&due), vec!["m@10:01:00"], "job stalled after reset");
}

#[test]
fn test_planner_history_across_restart() {
    // Last run at 10:00:00; agent restarts at 10:00:00.5: 10:00 must not run again.
    let last = |id: &str| (id == "m").then(|| ts("2026-12-03T10:00:00Z"));
    let start = ts("2026-12-03T10:00:00.5Z");
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], start, &last);
    let (due, _) = p.step(start);
    assert!(
        due.is_empty(),
        "double fire after restart: {:?}",
        times(&due)
    );
    // Daily job down for 2 days with catch-up: one catch-up run on start.
    let last = |id: &str| (id == "d").then(|| ts("2026-12-01T02:00:00Z"));
    let mut p = Planner::new(
        vec![pj("d", Some(Arc::new(Daily(2, 0))), true)],
        base(),
        &last,
    );
    let (due, missed) = p.step(base());
    assert_eq!(times(&due), vec!["d@02:00:00+catchup"]);
    assert_eq!(missed[0].count, 2);
    // Same without catch-up: the downtime is reported, not run.
    let mut p = Planner::new(
        vec![pj("d", Some(Arc::new(Daily(2, 0))), false)],
        base(),
        &last,
    );
    let (due, missed) = p.step(base());
    assert!(
        due.is_empty() && missed.len() == 1 && !missed[0].caught_up,
        "{:?} {missed:?}",
        times(&due)
    );
    assert_eq!(p.last_fired("d"), Some(ts("2026-12-03T02:00:00Z")));
    assert_eq!(p.last_fired("nope"), None);
}

#[test]
fn restart_does_not_replay_recent_minutes() {
    // Last run 10:00; the agent was down until 10:03:30. Cron would run nothing for
    // 10:01-10:03; neither does tick: they are reported missed (and run once with catch-up).
    let last = |id: &str| (id == "m").then(|| ts("2026-12-03T10:00:00Z"));
    let start = ts("2026-12-03T10:03:30Z");
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], start, &last);
    let (due, missed) = p.step(start);
    assert!(due.is_empty(), "replayed: {:?}", times(&due));
    assert!(
        missed.len() == 1
            && missed[0].count == 3
            && !missed[0].caught_up
            && missed[0].first == ts("2026-12-03T10:01:00Z")
            && missed[0].last == ts("2026-12-03T10:03:00Z"),
        "{missed:?}"
    );
    // The next minute runs normally.
    let (due, _) = p.step(ts("2026-12-03T10:04:00Z"));
    assert_eq!(times(&due), vec!["m@10:04:00"]);

    let mut p = Planner::new(vec![pj("m", every(minute()), true)], start, &last);
    let (due, _) = p.step(start);
    assert_eq!(times(&due), vec!["m@10:03:00+catchup"], "one catch-up run");

    // Started within the fire second: that minute still runs on time.
    let start = ts("2026-12-03T10:01:00.3Z");
    let mut p = Planner::new(vec![pj("m", every(minute()), false)], start, &last);
    let (due, _) = p.step(start);
    assert_eq!(times(&due), vec!["m@10:01:00"]);
}

#[test]
fn test_planner_never_and_nil() {
    let mut p = Planner::new(
        vec![pj("n", Some(Arc::new(Never)), false), pj("r", None, false)],
        base(),
        &no_history,
    );
    let (due, _) = p.step(add(base(), 24 * 3600));
    assert!(
        due.is_empty() && p.next_wake().is_none(),
        "never-firing jobs fired"
    );
    assert_eq!(p.next_fire("unknown"), None);
}

/// A schedule that returns the same time again: the planner must not spin.
struct Stuck(Timestamp);

impl Schedule for Stuck {
    fn next(&self, _: Timestamp) -> Option<Timestamp> {
        Some(self.0)
    }
}

#[test]
fn planner_survives_broken_and_dense_schedules() {
    let mut p = Planner::new(
        vec![pj("stuck", Some(Arc::new(Stuck(base()))), false)],
        base(),
        &no_history,
    );
    let (due, _) = p.step(add(base(), 1));
    assert_eq!(due.len(), 1);
    assert_eq!(p.next_fire("stuck"), None);
    // A nanosecond schedule over a long jump stops counting at the cap.
    let mut p = Planner::new(
        vec![pj("ns", every(Duration::from_nanos(1)), false)],
        base(),
        &no_history,
    );
    let (_, missed) = p.step(add(base(), 3600));
    assert!(missed[0].truncated && missed[0].count >= 1, "{missed:?}");
}

// ---- the loop, with a fake clock ----

struct Waiter {
    at: Timestamp,
    tx: Sender<Instant>,
}

/// After channels fire when `set` passes their deadline.
struct FakeClock {
    state: Mutex<(Timestamp, Vec<Waiter>)>,
    new_wait_tx: Sender<()>,
    new_wait: Receiver<()>,
}

impl FakeClock {
    fn new(t: Timestamp) -> Arc<FakeClock> {
        let (new_wait_tx, new_wait) = crossbeam_channel::bounded(100);
        Arc::new(FakeClock {
            state: Mutex::new((t, Vec::new())),
            new_wait_tx,
            new_wait,
        })
    }

    /// Waits until the loop is sleeping on the clock.
    fn wait_blocked(&self) {
        self.new_wait
            .recv_timeout(Duration::from_secs(5))
            .expect("scheduler loop did not sleep");
    }

    fn set(&self, now: Timestamp) {
        let mut st = self.state.lock().unwrap();
        st.0 = now;
        st.1.retain(|w| {
            if w.at <= now {
                let _ = w.tx.try_send(Instant::now());
                false
            } else {
                true
            }
        });
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        self.state.lock().unwrap().0
    }

    fn after(&self, d: Duration) -> Receiver<Instant> {
        let mut st = self.state.lock().unwrap();
        let (tx, rx) = crossbeam_channel::bounded(1);
        if d.is_zero() {
            let _ = tx.try_send(Instant::now());
        } else {
            let at = go::add_nanos(st.0, d.as_nanos() as i64);
            st.1.push(Waiter { at, tx });
        }
        let _ = self.new_wait_tx.try_send(());
        rx
    }
}

#[derive(Default)]
struct FakeExec {
    calls: Mutex<Vec<String>>,
}

impl Executor for FakeExec {
    fn run(&self, _: &Context, s: &Spec, scheduled: Timestamp) -> Run {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{}@{}", s.job_id, hms(scheduled)));
        let mut r = tick_executor::blank_run(&s.job_id, "");
        r.id = format!("{}{scheduled}", s.job_id);
        r.scheduled = Some(scheduled);
        r.status = RunStatus::Succeeded;
        r.attempt = 1;
        r
    }
}

impl FakeExec {
    fn snapshot(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

fn job(id: &str, schedule: Option<Arc<dyn Schedule>>, reboot: bool) -> Job {
    Job {
        id: id.into(),
        schedule,
        reboot,
        spec: Spec {
            job_id: id.into(),
            ..Spec::default()
        },
        ..Job::default()
    }
}

#[test]
fn test_scheduler_loop() {
    let clk = FakeClock::new(base());
    let fx = Arc::new(FakeExec::default());
    let records = Arc::new(Mutex::new(Vec::<Run>::new()));
    let dir = tempfile::tempdir().unwrap();
    let reboot_state = dir.path().join("boot");
    let rec = records.clone();
    let mut s = Scheduler::new(
        vec![
            job("m", every(minute()), false),
            job("boot", None, true),
            job("d", Some(Arc::new(Daily(2, 0))), false),
        ],
        fx.clone(),
    );
    s.clock = Some(clk.clone());
    s.host = "h".into();
    s.record = Some(Arc::new(move |r| rec.lock().unwrap().push(r)));
    s.run_reboot = Some(reboot_once(&reboot_state, || Ok("boot-1".to_string())));
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        thread::spawn(move || s.run(&ctx))
    };

    clk.wait_blocked();
    clk.set(add(base(), 30)); // 10:01:00
    clk.wait_blocked();
    clk.set(add(base(), 90)); // 10:02:00
    clk.wait_blocked();
    clk.set(add(base(), 25 * 3600)); // suspended a day: d@02:00 missed, m mostly missed
    clk.wait_blocked();
    ctx.cancel();
    assert_eq!(handle.join().unwrap(), ContextError::Canceled);
    let calls = fx.snapshot().join(",");
    for want in ["boot@10:00:30", "m@10:01:00", "m@10:02:00", "m@11:00:00"] {
        assert!(calls.contains(want), "calls {calls} missing {want}");
    }
    assert!(
        !calls.contains("d@"),
        "missed daily ran without catch-up: {calls}"
    );
    let skipped: Vec<Run> = records
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.status == RunStatus::Skipped)
        .cloned()
        .collect();
    assert!(
        skipped.len() == 1
            && skipped[0].job_id == "d"
            && skipped[0].reason.contains("catchup=true")
            && skipped[0].host == "h",
        "skipped records = {skipped:?}"
    );
    assert!(s.next_fire("d").is_some());

    // Second start in the same boot: @reboot does not run again.
    let fx2 = Arc::new(FakeExec::default());
    let mut s2 = Scheduler::new(vec![job("boot", None, true)], fx2.clone());
    s2.clock = Some(FakeClock::new(base()));
    s2.run_reboot = s.run_reboot.clone();
    s2.run(&Context::canceled());
    assert!(
        fx2.snapshot().is_empty(),
        "@reboot ran twice in one boot: {:?}",
        fx2.snapshot()
    );
}

struct SlowExec {
    started: Mutex<Option<Sender<()>>>,
}

impl Executor for SlowExec {
    fn run(&self, ctx: &Context, s: &Spec, _: Timestamp) -> Run {
        self.started.lock().unwrap().take();
        let _ = ctx.done().recv();
        let mut r = tick_executor::blank_run(&s.job_id, "");
        r.id = "x".into();
        r.status = RunStatus::Failed;
        r.reason = "canceled".into();
        r
    }
}

#[test]
fn test_scheduler_shutdown_cancels_after_grace() {
    let (tx, started) = crossbeam_channel::bounded::<()>(0);
    let ex = Arc::new(SlowExec {
        started: Mutex::new(Some(tx)),
    });
    let got = Arc::new(Mutex::new(None::<Run>));
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let (g, l) = (got.clone(), logs.clone());
    let mut s = Scheduler::new(vec![job("b", None, true)], ex);
    s.clock = Some(FakeClock::new(base()));
    s.shutdown_grace = Duration::from_millis(50);
    s.record = Some(Arc::new(move |r| *g.lock().unwrap() = Some(r)));
    s.logf = Some(Arc::new(move |m: &str| {
        l.lock().unwrap().push(m.to_string())
    }));
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        thread::spawn(move || s.run(&ctx))
    };
    let _ = started.recv(); // disconnected once the job runs
    ctx.cancel();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_finished() {
        assert!(Instant::now() < deadline, "shutdown hung");
        thread::sleep(Duration::from_millis(5));
    }
    handle.join().unwrap();
    let r = got
        .lock()
        .unwrap()
        .clone()
        .expect("running job not recorded");
    assert_eq!(r.status, RunStatus::Failed);
    let logs = logs.lock().unwrap().join("\n");
    assert!(logs.contains("shutdown grace 50ms over"), "{logs}");
}

fn m(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn test_parse_options() {
    let (o, w) = parse_options(&m(&[
        ("name", "nightly-db"),
        ("retries", "3"),
        ("backoff", "30s"),
        ("timeout", "2h"),
        ("lock", "false"),
        ("catchup", "true"),
        ("expect.file", "/backups/db-*.sql.gz"),
        ("expect.minsize", "1MB"),
        ("alert", "slack:#ops"),
        ("late", "15m"),
        ("colour", "x"),
    ]));
    assert!(
        o.name == "nightly-db"
            && o.retries == 3
            && o.backoff == Duration::from_secs(30)
            && o.timeout == Duration::from_secs(7200)
            && !o.lock
            && o.catch_up
            && o.expect.len() == 2,
        "{o:?}"
    );
    assert!(w.len() == 1 && w[0].contains("colour"), "warnings {w:?}");
    let (o, w) = parse_options(&m(&[
        ("retries", "lots"),
        ("timeout", "soon"),
        ("lock", "maybe"),
    ]));
    assert!(
        o.retries == 0 && o.timeout.is_zero() && o.lock && w.len() == 3,
        "{o:?} {w:?}"
    );
    let s = o.apply(Spec {
        command: "x".into(),
        ..Spec::default()
    });
    assert!(s.lock && s.command == "x", "{s:?}");
}

#[test]
fn test_program_and_derive_name() {
    for (input, want) in [
        ("/usr/local/bin/backup.sh", "backup.sh"),
        (
            "cd /srv/app && php artisan schedule:run >> /dev/null 2>&1",
            "php",
        ),
        ("FOO=1 timeout 60 /opt/x/run --flag", "run"),
        ("sudo -u www-data /usr/bin/python3 /opt/job.py", "python3"),
        ("bash -c 'echo hi'", "echo"),
        ("", "job"),
    ] {
        assert_eq!(program(input), want, "program({input:?})");
    }
    let a = derive_name("", "0 2 * * *", "/usr/local/bin/backup.sh");
    let b = derive_name("", "0 3 * * *", "/usr/local/bin/backup.sh");
    assert!(
        a != b
            && a.starts_with("backup.sh-")
            && a == derive_name("", "0 2 * * *", "/usr/local/bin/backup.sh"),
        "{a} {b}"
    );
}

#[test]
fn test_reboot_once_without_boot_id() {
    let dir = tempfile::tempdir().unwrap();
    let f = reboot_once(dir.path().join("b"), || Err("no boot id".to_string()));
    assert!(
        f() && f(),
        "without a boot ID @reboot should run on every start"
    );
}

#[test]
fn test_scheduler_reload() {
    let clk = FakeClock::new(base());
    let fx = Arc::new(FakeExec::default());
    let mut s = Scheduler::new(vec![job("m", every(minute()), false)], fx.clone());
    s.clock = Some(clk.clone());
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        thread::spawn(move || s.run(&ctx))
    };
    clk.wait_blocked();
    clk.set(add(base(), 30)); // m@10:01:00
    clk.wait_blocked();
    // Reload within the same minute, adding a job: m@10:01 must not fire again.
    s.reload(
        &ctx,
        vec![
            job("m", every(minute()), false),
            job("n", every(minute()), false),
        ],
    )
    .unwrap();
    clk.wait_blocked();
    clk.set(add(base(), 90)); // 10:02:00
    clk.wait_blocked();
    ctx.cancel();
    handle.join().unwrap();
    let mut calls = fx.snapshot();
    calls.sort();
    // n is new and the clock sits exactly on 10:01:00, so it fires then too; m does not repeat.
    assert_eq!(
        calls.join(","),
        "m@10:01:00,m@10:02:00,n@10:01:00,n@10:02:00"
    );
    assert_eq!(
        s.reload(&Context::canceled(), vec![]),
        Err(ContextError::Canceled)
    );
}

#[test]
fn watch_checks_run_on_the_scheduler_thread() {
    let clk = FakeClock::new(base());
    let fx = Arc::new(FakeExec::default());
    let mut s = Scheduler::new(vec![job("m", every(minute()), false)], fx.clone());
    s.clock = Some(clk.clone());
    let (hup_tx, hup) = crossbeam_channel::bounded(1);
    let (changed_tx, changed) = crossbeam_channel::bounded(1);
    let checks: Arc<Mutex<Vec<bool>>> = Arc::default();
    let c = checks.clone();
    s.watch = Some(Watch {
        hup,
        changed,
        every: Duration::ZERO,
        check: Arc::new(move |force| {
            c.lock().unwrap().push(force);
            force.then(|| {
                vec![
                    job("m", every(minute()), false),
                    job("n", every(minute()), false),
                ]
            })
        }),
    });
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        thread::spawn(move || s.run(&ctx))
    };
    clk.wait_blocked();
    changed_tx.send(()).unwrap(); // nothing changed: no reload
    let deadline = Instant::now() + Duration::from_secs(5);
    while checks.lock().unwrap().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(s.next_fire("n").is_none());
    hup_tx.send(()).unwrap();
    while s.next_fire("n").is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(s.next_fire("n").is_some(), "SIGHUP reloads unconditionally");
    clk.wait_blocked();
    clk.set(add(base(), 30)); // 10:01:00
    clk.wait_blocked();
    ctx.cancel();
    handle.join().unwrap();
    let mut calls = fx.snapshot();
    calls.sort();
    assert_eq!(calls.join(","), "m@10:01:00,n@10:01:00");
    assert_eq!(*checks.lock().unwrap(), vec![false, true]);
}

#[test]
fn watch_polls_sources_nothing_notifies_about() {
    let fx = Arc::new(FakeExec::default());
    let mut s = Scheduler::new(vec![], fx);
    s.clock = Some(FakeClock::new(base()));
    let n = Arc::new(Mutex::new(0));
    let c = n.clone();
    s.watch = Some(Watch {
        hup: crossbeam_channel::never(),
        changed: crossbeam_channel::never(),
        every: Duration::from_millis(5),
        check: Arc::new(move |force| {
            assert!(!force);
            *c.lock().unwrap() += 1;
            None
        }),
    });
    let ctx = Context::new();
    let (s, c2) = (Arc::new(s), ctx.clone());
    let handle = thread::spawn(move || s.run(&c2));
    let deadline = Instant::now() + Duration::from_secs(5);
    while *n.lock().unwrap() < 3 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    ctx.cancel();
    handle.join().unwrap();
    assert!(*n.lock().unwrap() >= 3);
}

// ---- Rust-only checks ----

#[test]
fn duplicate_ids_history_and_catch_up_notes() {
    let clk = FakeClock::new(base());
    let fx = Arc::new(FakeExec::default());
    let records = Arc::new(Mutex::new(Vec::<Run>::new()));
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let (rec, lg) = (records.clone(), logs.clone());
    let mut catch = job("d", Some(Arc::new(Daily(2, 0))), false);
    catch.catch_up = true;
    let mut s = Scheduler::new(
        vec![catch, job("d", every(minute()), true), job("r", None, true)],
        fx.clone(),
    );
    s.clock = Some(clk.clone());
    s.record = Some(Arc::new(move |r| rec.lock().unwrap().push(r)));
    s.logf = Some(Arc::new(move |m: &str| {
        lg.lock().unwrap().push(m.to_string())
    }));
    // History says d last ran two days ago: one catch-up run on start.
    s.history = Some(Arc::new(|id: &str| {
        (id == "d").then(|| ts("2026-12-01T02:00:00Z"))
    }));
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        thread::spawn(move || s.run(&ctx))
    };
    clk.wait_blocked();
    ctx.cancel();
    handle.join().unwrap();
    let mut calls = fx.snapshot();
    calls.sort();
    assert_eq!(
        calls,
        vec!["d@02:00:00", "r@10:00:30"],
        "only the first d counts; r is @reboot"
    );
    let recs = records.lock().unwrap();
    let d = recs.iter().find(|r| r.job_id == "d").unwrap();
    assert_eq!(d.reason, "catch-up run for missed fire time(s)");
    let logs = logs.lock().unwrap().join("\n");
    assert!(logs.contains("duplicate job ID \"d\""), "{logs}");
    assert!(logs.contains("one run covers them"), "{logs}");
}

#[test]
fn real_clock_and_boot_id() {
    let rx = RealClock.after(Duration::from_millis(1));
    assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    assert!(RealClock.now() > base());
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("boot_id");
    std::fs::write(&p, "abc\n").unwrap();
    assert_eq!(linux_boot_id_from(&p), Ok("abc".to_string()));
    assert!(linux_boot_id_from(&dir.path().join("missing")).is_err());
    let _ = linux_boot_id();
    let state = dir.path().join("state").join("reboot.id");
    let f = reboot_once(&state, || Ok("b1".to_string()));
    assert!(f(), "first start in a boot runs @reboot");
    assert!(!f(), "second start in the same boot does not");
    assert_eq!(parse_bool("T"), Some(true));
    assert_eq!(parse_bool("0"), Some(false));
    assert_eq!(parse_bool("yes"), None);
    assert_eq!(program("./"), "job");
    assert_eq!(program("/"), "job");
    assert_eq!(program("\"/opt/x y\""), "x");
}

#[test]
fn missed_truncated_wording() {
    let fx = Arc::new(FakeExec::default());
    let got = Arc::new(Mutex::new(Vec::<Run>::new()));
    let g = got.clone();
    let mut s = Scheduler::new(vec![], fx);
    s.record = Some(Arc::new(move |r| g.lock().unwrap().push(r)));
    let m = Missed {
        job_id: "x".into(),
        count: 100000,
        truncated: true,
        first: base(),
        last: add(base(), 60),
        caught_up: false,
    };
    s.handle_missed(&m, add(base(), 120), "h");
    let r = &got.lock().unwrap()[0];
    assert!(
        r.reason
            .starts_with("missed at least 100000 fire time(s) from "),
        "{}",
        r.reason
    );
    assert_eq!(r.scheduled, Some(add(base(), 60)));
}

/// A fake clock with a landing margin, to drive the two-stage sleep and the parked threads.
struct LandingClock(Arc<FakeClock>);

impl Clock for LandingClock {
    fn now(&self) -> Timestamp {
        self.0.now()
    }
    fn after(&self, d: Duration) -> Receiver<Instant> {
        self.0.after(d)
    }
    fn landing(&self) -> Duration {
        Duration::from_millis(20)
    }
}

#[test]
fn landing_wakes_early_and_fires_every_due_job_once() {
    let clk = FakeClock::new(base()); // 10:00:30
    let fx = Arc::new(FakeExec::default());
    let records = Arc::new(Mutex::new(Vec::<Run>::new()));
    let rec = records.clone();
    let mut s = Scheduler::new(
        vec![
            job("a", every(minute()), false),
            job("b", every(minute()), false),
            job("c", every(minute()), false),
        ],
        fx.clone(),
    );
    s.clock = Some(Arc::new(LandingClock(clk.clone())));
    s.record = Some(Arc::new(move |r| rec.lock().unwrap().push(r)));
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        thread::spawn(move || s.run(&ctx))
    };
    clk.wait_blocked();
    // The first sleep ends 20ms before 10:01:00: nothing fires yet, threads are parked.
    clk.set(go::add_nanos(add(base(), 30), -20_000_000));
    clk.wait_blocked();
    assert!(fx.snapshot().is_empty(), "fired early: {:?}", fx.snapshot());
    assert_eq!(
        s.lock_planner().as_ref().unwrap().due_at(add(base(), 30)),
        3
    );
    clk.set(add(base(), 30)); // 10:01:00
    clk.wait_blocked();
    // A fire with more jobs than parked threads (none parked: jumped straight past it).
    clk.set(add(base(), 90)); // 10:02:00
    clk.wait_blocked();
    ctx.cancel();
    assert_eq!(handle.join().unwrap(), ContextError::Canceled);
    let mut calls = fx.snapshot();
    calls.sort();
    assert_eq!(
        calls,
        [
            "a@10:01:00",
            "a@10:02:00",
            "b@10:01:00",
            "b@10:02:00",
            "c@10:01:00",
            "c@10:02:00"
        ]
    );
    assert_eq!(records.lock().unwrap().len(), 6);
}

/// Runs until the context ends, counting how many are in progress at once.
#[derive(Default)]
struct HoldExec {
    running: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

impl Executor for HoldExec {
    fn run(&self, ctx: &Context, s: &Spec, _: Timestamp) -> Run {
        use std::sync::atomic::Ordering::SeqCst;
        let n = self.running.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(n, SeqCst);
        let _ = ctx.done().recv();
        self.running.fetch_sub(1, SeqCst);
        let mut r = tick_executor::blank_run(&s.job_id, "");
        r.status = RunStatus::Failed;
        r
    }
}

/// One user's crontab cannot hold more than `max_per_user` runs at once (the rest are
/// recorded as skipped, with one log line); root and other users are not limited by it.
#[test]
fn one_user_cannot_take_every_run_slot() {
    let mut jobs = Vec::new();
    for i in 0..6 {
        let mut j = job(&format!("mallory-{i}"), None, true);
        j.spec.user = "mallory".into();
        jobs.push(j);
    }
    for (id, user) in [("alice-1", "alice"), ("root-1", "root"), ("root-2", "root")] {
        let mut j = job(id, None, true);
        j.spec.user = user.into();
        jobs.push(j);
    }
    let ex = Arc::new(HoldExec::default());
    let got = Arc::new(Mutex::new(Vec::<Run>::new()));
    let logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let (g, l) = (got.clone(), logs.clone());
    let mut s = Scheduler::new(jobs, ex.clone());
    s.clock = Some(FakeClock::new(base()));
    s.max_per_user = 2;
    s.record = Some(Arc::new(move |r| g.lock().unwrap().push(r)));
    s.logf = Some(Arc::new(move |m: &str| {
        l.lock().unwrap().push(m.to_string())
    }));
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        thread::spawn(move || s.run(&ctx))
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while ex.running.load(std::sync::atomic::Ordering::SeqCst) < 5 {
        assert!(Instant::now() < deadline, "jobs did not start");
        thread::sleep(Duration::from_millis(5));
    }
    ctx.cancel();
    handle.join().unwrap();
    // 2 of mallory's, alice's and both of root's.
    assert_eq!(ex.peak.load(std::sync::atomic::Ordering::SeqCst), 5);
    let got = got.lock().unwrap();
    let skipped: Vec<_> = got
        .iter()
        .filter(|r| r.status == RunStatus::Skipped)
        .collect();
    assert_eq!(skipped.len(), 4, "{got:?}");
    assert!(skipped.iter().all(|r| {
        r.job_id.starts_with("mallory-")
            && r.reason
                .contains("user mallory already has 2 runs in progress")
    }));
    let logs = logs.lock().unwrap();
    assert_eq!(
        logs.iter().filter(|m| m.contains("(the limit)")).count(),
        1,
        "{logs:?}"
    );
}
