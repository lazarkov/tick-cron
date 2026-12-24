//! Accelerated soak test: a [`Scheduler`] with a fake clock runs a few hundred real cron
//! expressions (Europe/Berlin and America/New_York) through two simulated month-long
//! segments that contain all four DST transitions of 2026, with random small and large
//! forward clock jumps, small and large backward jumps, late timer wake-ups and reloads
//! that add, remove and change jobs.
//!
//! The expected runs are computed afterwards, independently of the planner, by replaying the
//! clock readings the scheduler saw against `tick_cronexpr::Expression::next` and the rules
//! documented at the top of lib.rs and planner.rs:
//!
//! - fire times at most 5 minutes late run, each once;
//! - later ones, or ones at or before the (re)start of the planner, are missed: with
//!   catch-up on, one run at the latest missed time (unless an on-time run in the same step
//!   covers them); with catch-up off, one skipped record;
//! - a backward jump of at most 3h runs nothing until the clock passes the last fire again;
//!   a larger one resets every job to the next fire after the new time;
//! - a reload resumes every surviving job after its last handled fire time, and @reboot
//!   jobs run once per scheduler start.
//!
//! Every dispatched run and every skipped record must match exactly (no duplicate, nothing
//! missing), and the planner must hold only the current jobs. Defaults keep it to a few
//! seconds; `TICK_SOAK_DAYS` (per segment, default 30), `TICK_SOAK_JOBS` (default 300) and
//! `TICK_SOAK_SEED` make it longer or different.

use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use tick_cronexpr::{Expression, Options, load_location};

const MIN: i64 = 60 * go::SECOND;
const HOUR: i64 = 60 * MIN;
const THRESHOLD: i64 = 5 * MIN;
const BACKWARD_RESET: i64 = 3 * HOUR;

fn env_num(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// xorshift64*: deterministic and dependency-free.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in [lo, hi).
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo) as u64) as i64
    }
    fn chance(&mut self, per_million: u64) -> bool {
        self.next() % 1_000_000 < per_million
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[(self.next() % v.len() as u64) as usize]
    }
}

struct Cron(Expression);

impl Schedule for Cron {
    fn next(&self, after: Timestamp) -> Option<Timestamp> {
        self.0.next(after)
    }
}

/// The test's own description of a job (the scheduler gets a [`Job`] built from it).
#[derive(Clone)]
struct JobDef {
    id: Arc<str>,
    expr: Option<Arc<Expression>>,
    catch_up: bool,
    reboot: bool,
}

impl JobDef {
    fn job(&self) -> Job {
        Job {
            id: self.id.clone(),
            schedule: self
                .expr
                .clone()
                .map(|e| Arc::new(Cron((*e).clone())) as Arc<dyn Schedule>),
            reboot: self.reboot,
            catch_up: self.catch_up,
            spec: Spec {
                job_id: self.id.clone(),
                ..Spec::default()
            },
        }
    }
}

/// Schedules by frequency class; the hours favour 0-3, where DST happens.
const FREQUENT: &[&str] = &["* * * * *", "*/5 * * * *", "*/7 * * * *", "1-59/10 * * * *"];
const HOURLY: &[&str] = &[
    "*/15 * * * *",
    "*/30 * * * *",
    "7,37 * * * *",
    "0 * * * *",
    "45 */2 * * *",
    "*/10 1-3 * * *",
    "* 2 * * *",
    "30 * * * 1-5",
];
const DAILY: &[&str] = &[
    "30 2 * * *",
    "0 2 * * *",
    "59 1 * * *",
    "30 1 * * *",
    "0 3 * * *",
    "15 2 * * 0",
    "0 0 * * *",
    "0 0 1 * *",
    "5 4 1-7 * 1",
    "0 12 * * 1-5",
    "0,30 1-3 * * *",
    "0 2 29 2 *",
    "23 23 * * *",
];

fn make_job(rng: &mut Rng, n: usize, zones: &[(&str, TimeZone)]) -> JobDef {
    let class = rng.range(0, 100);
    let text = if class < 2 {
        *rng.pick(FREQUENT)
    } else if class < 25 {
        *rng.pick(HOURLY)
    } else {
        *rng.pick(DAILY)
    };
    let text = if text.starts_with('0') && class >= 25 && rng.chance(500_000) {
        // Vary fixed times so jobs do not all share one minute.
        let m = rng.range(0, 60);
        let rest: Vec<&str> = text.split(' ').skip(1).collect();
        format!("{m} {}", rest.join(" "))
    } else {
        text.to_string()
    };
    let (zname, tz) = rng.pick(zones);
    let e = tick_cronexpr::parse(&text, &Options::in_zone(tz.clone()))
        .unwrap_or_else(|err| panic!("{text}: {err}"));
    JobDef {
        id: format!("j{n}-{zname}-{text}").into(),
        expr: Some(Arc::new(e)),
        catch_up: rng.chance(400_000),
        reboot: false,
    }
}

// ---- a clock the test steps by hand ----

/// The loop's pending timer: the sleep it asked for and the channel to fire.
struct Pending(Sender<Instant>);

struct SoakClock {
    now: Mutex<Timestamp>,
    pending: Mutex<Option<Pending>>,
    asleep_tx: Sender<Duration>,
    asleep: Receiver<Duration>,
}

impl SoakClock {
    fn new(t: Timestamp) -> Arc<SoakClock> {
        let (asleep_tx, asleep) = crossbeam_channel::unbounded();
        Arc::new(SoakClock {
            now: Mutex::new(t),
            pending: Mutex::new(None),
            asleep_tx,
            asleep,
        })
    }

    /// Waits until the loop sleeps; returns how long it asked to sleep.
    fn wait_asleep(&self) -> Duration {
        self.asleep
            .recv_timeout(Duration::from_secs(30))
            .expect("scheduler loop did not sleep")
    }

    /// Sets the wall clock and ends the loop's sleep (whatever it asked for: a wake-up at
    /// any reading of the clock is legitimate, e.g. after a suspend or a clock step).
    fn wake_at(&self, t: Timestamp) {
        *self.now.lock().unwrap() = t;
        if let Some(Pending(tx)) = self.pending.lock().unwrap().take() {
            let _ = tx.try_send(Instant::now());
        }
    }
}

impl Clock for SoakClock {
    fn now(&self) -> Timestamp {
        *self.now.lock().unwrap()
    }

    fn after(&self, d: Duration) -> Receiver<Instant> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        *self.pending.lock().unwrap() = Some(Pending(tx));
        let _ = self.asleep_tx.send(d);
        rx
    }
}

#[derive(Default)]
struct CountingExec {
    running: AtomicUsize,
    peak: AtomicUsize,
}

impl Executor for CountingExec {
    fn run(&self, _: &Context, s: &Spec, scheduled: Timestamp) -> Run {
        let n = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(n, Ordering::SeqCst);
        let mut r = tick_executor::blank_run(&s.job_id, "h");
        r.scheduled = Some(scheduled);
        r.status = RunStatus::Succeeded;
        r.attempt = 1;
        self.running.fetch_sub(1, Ordering::SeqCst);
        r
    }
}

// ---- the replay model ----

#[derive(Clone)]
enum Event {
    /// The scheduler started at this time with these jobs.
    Start(Timestamp, Vec<JobDef>),
    /// The loop stepped at this clock reading.
    Step(Timestamp),
    /// A reload with this job set at this clock reading (a step at the same reading follows).
    Reload(Timestamp, Vec<JobDef>),
}

/// (job, scheduled, catch-up) for runs; (job, scheduled = latest missed, count) for skips.
type RunKey = (String, Timestamp, bool);
type SkipKey = (String, Timestamp, usize);

#[derive(Default)]
struct Expect {
    runs: Vec<RunKey>,
    skips: Vec<SkipKey>,
    /// Fire times dispatched more than once on purpose (large backward jumps).
    repeats_allowed: bool,
}

struct MState {
    def: JobDef,
    last: Option<Timestamp>,
    next: Option<Timestamp>,
}

fn start_of(now: Timestamp) -> Timestamp {
    go::add_nanos(go::truncate(now, go::SECOND), -1)
}

fn replay(events: &[Event]) -> Expect {
    let mut out = Expect::default();
    let mut jobs: Vec<MState> = Vec::new();
    let mut started = Timestamp::UNIX_EPOCH;
    let mut prev_now = Timestamp::UNIX_EPOCH;
    let fresh = |defs: &[JobDef], now: Timestamp, old: &[MState], started: Timestamp| {
        defs.iter()
            .map(|d| {
                let lf = old
                    .iter()
                    .find(|o| o.def.id == d.id)
                    .and_then(|o| o.last)
                    .filter(|lf| go::nanos_between(now, *lf) <= BACKWARD_RESET);
                let e = d.expr.as_ref();
                MState {
                    def: d.clone(),
                    last: lf,
                    next: e.and_then(|e| e.next(lf.unwrap_or(started))),
                }
            })
            .collect::<Vec<_>>()
    };
    for ev in events {
        match ev {
            Event::Start(t, defs) => {
                started = start_of(*t);
                prev_now = *t;
                jobs = fresh(defs, *t, &[], started);
                for d in defs.iter().filter(|d| d.reboot) {
                    out.runs.push((d.id.to_string(), *t, false));
                }
            }
            Event::Reload(t, defs) => {
                started = start_of(*t);
                prev_now = *t;
                jobs = fresh(defs, *t, &jobs, started);
            }
            Event::Step(now) => {
                let now = *now;
                if go::nanos_between(now, prev_now) > BACKWARD_RESET {
                    out.repeats_allowed = true;
                    started = started.min(now);
                    for j in &mut jobs {
                        j.last = None;
                        j.next = j.def.expr.as_ref().and_then(|e| e.next(now));
                    }
                }
                prev_now = now;
                for j in &mut jobs {
                    let Some(e) = j.def.expr.clone() else {
                        continue;
                    };
                    let (mut on_time, mut missed) = (Vec::new(), Vec::new());
                    while let Some(f) = j.next.filter(|f| *f <= now) {
                        if f > started && go::nanos_between(f, now) <= THRESHOLD {
                            on_time.push(f);
                        } else {
                            missed.push(f);
                        }
                        j.last = Some(f);
                        j.next = e.next(f);
                    }
                    let id = j.def.id.to_string();
                    for f in &on_time {
                        out.runs.push((id.clone(), *f, false));
                    }
                    if let Some(&latest) = missed.last() {
                        if !on_time.is_empty() {
                            // covered by the on-time run
                        } else if j.def.catch_up {
                            out.runs.push((id.clone(), latest, true));
                        } else {
                            out.skips.push((id.clone(), latest, missed.len()));
                        }
                    }
                }
            }
        }
    }
    out
}

/// Panics with the first differences if `got` and `want` are not the same multiset.
fn diff<T: Ord + Clone + std::fmt::Debug>(name: &str, mut got: Vec<T>, mut want: Vec<T>) {
    got.sort();
    want.sort();
    if got != want {
        let extra: Vec<_> = got
            .iter()
            .filter(|g| want.binary_search(g).is_err())
            .take(10)
            .collect();
        let missing: Vec<_> = want
            .iter()
            .filter(|w| got.binary_search(w).is_err())
            .take(10)
            .collect();
        panic!(
            "{name}: got {} want {}\n unexpected: {extra:?}\n missing: {missing:?}",
            got.len(),
            want.len()
        );
    }
}

// ---- the driver ----

#[derive(Clone, Copy, Debug)]
enum Jump {
    SmallForward,
    LargeForward,
    SmallBackward,
    LargeBackward,
}

struct Stats {
    steps: usize,
    reloads: usize,
    jumps: BTreeMap<&'static str, usize>,
    runs: usize,
    skips: usize,
}

fn segment(seed: u64, from: &str, days: i64, njobs: usize, forced: &[(&str, Jump, i64)]) -> Stats {
    let zones: Vec<(&str, TimeZone)> = ["Europe/Berlin", "America/New_York"]
        .iter()
        .map(|z| (*z, load_location(z).unwrap()))
        .collect();
    let mut rng = Rng(seed | 1);
    let mut serial = 0;
    let mut defs: Vec<JobDef> = (0..njobs)
        .map(|_| {
            serial += 1;
            make_job(&mut rng, serial, &zones)
        })
        .collect();
    for i in 0..3 {
        defs.push(JobDef {
            id: format!("boot{i}").into(),
            expr: None,
            catch_up: false,
            reboot: true,
        });
    }
    let start: Timestamp = from.parse().unwrap();
    let end = go::add_nanos(start, days * 24 * HOUR);
    let mut forced: Vec<(Timestamp, Jump, i64)> = forced
        .iter()
        .map(|(at, j, by)| (at.parse().unwrap(), *j, *by))
        .collect();
    forced.sort_by_key(|f| f.0);
    forced.reverse();

    let clk = SoakClock::new(start);
    let exec = Arc::new(CountingExec::default());
    let records: Arc<Mutex<Vec<Run>>> = Arc::default();
    let rec = records.clone();
    let mut s = Scheduler::new(defs.iter().map(JobDef::job).collect(), exec.clone());
    s.clock = Some(clk.clone());
    s.host = "h".into();
    s.record = Some(Arc::new(move |r| rec.lock().unwrap().push(r)));
    let s = Arc::new(s);
    let ctx = Context::new();
    let handle = {
        let (s, ctx) = (s.clone(), ctx.clone());
        std::thread::spawn(move || s.run(&ctx))
    };

    let mut events = vec![Event::Start(start, defs.clone()), Event::Step(start)];
    let mut stats = Stats {
        steps: 1,
        reloads: 0,
        jumps: BTreeMap::new(),
        runs: 0,
        skips: 0,
    };
    let mut now = start;
    loop {
        let asked = clk.wait_asleep();
        assert!(asked <= Duration::from_secs(60), "slept {asked:?}");
        if now >= end {
            break;
        }
        if rng.chance(300) {
            // Reload: drop ~5%, change ~3% (same ID, new schedule), add ~5%.
            let mut next_defs = Vec::with_capacity(defs.len() + 20);
            for d in &defs {
                if d.reboot || !rng.chance(50_000) {
                    if !d.reboot && rng.chance(30_000) {
                        let mut changed = make_job(&mut rng, 0, &zones);
                        changed.id = d.id.clone();
                        next_defs.push(changed);
                    } else {
                        next_defs.push(d.clone());
                    }
                }
            }
            let adds = (defs.len() / 20).max(1);
            for _ in 0..adds {
                serial += 1;
                next_defs.push(make_job(&mut rng, serial, &zones));
            }
            let removed: Vec<Arc<str>> = defs
                .iter()
                .filter(|d| !next_defs.iter().any(|n| n.id == d.id))
                .map(|d| d.id.clone())
                .collect();
            defs = next_defs;
            events.push(Event::Reload(now, defs.clone()));
            events.push(Event::Step(now));
            s.reload(&ctx, defs.iter().map(JobDef::job).collect())
                .unwrap();
            stats.reloads += 1;
            // The reload's own step must finish before the planner is inspected.
            clk.wait_asleep();
            // The planner holds only the current jobs (removed ones do not linger).
            {
                let guard = s.lock_planner();
                let p = guard.as_ref().unwrap();
                assert!(p.last_fired_all().len() <= defs.len());
            }
            for id in &removed {
                assert_eq!(s.next_fire(id), None, "removed job {id} lingers");
            }
            for d in defs.iter().filter(|d| d.expr.is_some()) {
                assert!(
                    s.next_fire(&d.id).is_some(),
                    "job {} has no next fire",
                    d.id
                );
            }
            // Wake the loop where it would have woken anyway.
            let t = go::add_nanos(now, MIN);
            clk.wake_at(t);
            events.push(Event::Step(t));
            now = t;
            stats.steps += 1;
            continue;
        }
        // Timers wake a little late.
        let mut t = go::add_nanos(now, asked.as_nanos() as i64 + rng.range(0, 900_000_000));
        let mut jump = None;
        if forced.last().is_some_and(|f| t >= f.0) {
            let (_, j, by) = forced.pop().unwrap();
            jump = Some((j, by));
        } else if rng.chance(3000) {
            jump = Some((
                Jump::SmallForward,
                rng.range(go::SECOND, THRESHOLD - go::SECOND),
            ));
        } else if rng.chance(500) {
            jump = Some((Jump::LargeForward, rng.range(6 * MIN, 48 * HOUR)));
        } else if rng.chance(500) {
            jump = Some((Jump::SmallBackward, rng.range(go::SECOND, BACKWARD_RESET)));
        } else if rng.chance(100) {
            jump = Some((
                Jump::LargeBackward,
                rng.range(BACKWARD_RESET + go::SECOND, 24 * HOUR),
            ));
        }
        if let Some((j, by)) = jump {
            t = match j {
                Jump::SmallForward | Jump::LargeForward => go::add_nanos(t, by),
                Jump::SmallBackward | Jump::LargeBackward => go::add_nanos(now, -by),
            };
            *stats
                .jumps
                .entry(match j {
                    Jump::SmallForward => "small forward",
                    Jump::LargeForward => "large forward",
                    Jump::SmallBackward => "small backward",
                    Jump::LargeBackward => "large backward",
                })
                .or_default() += 1;
        }
        clk.wake_at(t);
        events.push(Event::Step(t));
        now = t;
        stats.steps += 1;
    }
    ctx.cancel();
    handle.join().unwrap();
    assert_eq!(exec.running.load(Ordering::SeqCst), 0);

    let want = replay(&events);
    let records = records.lock().unwrap();
    let mut runs: Vec<RunKey> = Vec::new();
    let mut skips: Vec<SkipKey> = Vec::new();
    for r in records.iter() {
        let sched = r.scheduled.expect("scheduled");
        if r.status == RunStatus::Skipped {
            let rest = r.reason.strip_prefix("missed ");
            let at_least = rest.and_then(|s| s.strip_prefix("at least "));
            let mut count: usize = at_least
                .or(rest)
                .and_then(|s| s.split(' ').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("reason {:?}", r.reason));
            // A truncated count ("at least N") matches the model's exact count if that is N
            // or more.
            if at_least.is_some()
                && let Some(w) = want
                    .skips
                    .iter()
                    .find(|w| *w.0 == *r.job_id && w.1 == sched && w.2 >= count)
            {
                count = w.2;
            }
            skips.push((r.job_id.to_string(), sched, count));
        } else {
            runs.push((
                r.job_id.to_string(),
                sched,
                r.reason.starts_with("catch-up"),
            ));
        }
    }
    stats.runs = runs.len();
    stats.skips = skips.len();
    if !want.repeats_allowed {
        let mut seen = std::collections::HashSet::new();
        for r in &runs {
            assert!(seen.insert((&r.0, r.1)), "fired twice: {r:?}");
        }
    }
    diff("runs", runs, want.runs);
    diff("skips", skips, want.skips);
    stats
}

#[test]
fn soak_two_dst_seasons_with_jumps_and_reloads() {
    // At least 30 days, so that each segment contains both of its DST transitions.
    let days = env_num("TICK_SOAK_DAYS", 30).max(30) as i64;
    let njobs = env_num("TICK_SOAK_JOBS", 300) as usize;
    let seed = env_num("TICK_SOAK_SEED", 0x5eed_71c4);
    let t = Instant::now();
    // Both segments at once (they are independent): spring, where New York springs forward
    // on Mar 8 and Berlin on Mar 29; autumn, where Berlin falls back on Oct 25 and New York
    // on Nov 1.
    let (spring, autumn) = std::thread::scope(|sc| {
        let spring = sc.spawn(|| {
            segment(
                seed,
                "2026-03-01T00:00:00Z",
                days,
                njobs,
                &[
                    // Across New York's gap (07:00Z) with a jump, and back over Berlin's (01:00Z).
                    ("2026-03-08T06:50:00Z", Jump::LargeForward, 20 * MIN),
                    ("2026-03-29T00:58:00Z", Jump::SmallForward, 4 * MIN),
                    ("2026-03-29T01:01:00Z", Jump::SmallBackward, 30 * MIN),
                ],
            )
        });
        let autumn = sc.spawn(|| {
            segment(
                seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1),
                "2026-10-10T00:00:00Z",
                days,
                njobs,
                &[
                    ("2026-10-25T00:30:00Z", Jump::LargeForward, 4 * HOUR),
                    ("2026-11-01T05:59:00Z", Jump::SmallForward, 2 * MIN),
                    ("2026-11-01T06:30:00Z", Jump::SmallBackward, 90 * MIN),
                ],
            )
        });
        (spring.join().unwrap(), autumn.join().unwrap())
    });
    for (name, st) in [("spring", &spring), ("autumn", &autumn)] {
        eprintln!(
            "soak {name}: {} steps, {} reloads, jumps {:?}, {} runs, {} skipped records",
            st.steps, st.reloads, st.jumps, st.runs, st.skips
        );
        assert!(
            st.reloads > 0 && st.jumps.len() == 4,
            "too few events: {:?}",
            st.jumps
        );
    }
    eprintln!("soak took {:?}", t.elapsed());
}

/// More missed fire times in one step than the planner counts: the record says "at least",
/// names the latest fire that is too old to run on time, and the fires recent enough to run on
/// time still run (the newest `DEFAULT_MAX_BURST`, as after any shorter gap), so a suspended
/// weekend does not cost the run that is due now. A restart must not report the same downtime
/// again: the last handled fire is the latest one.
#[test]
fn huge_gap_catch_up_names_the_latest_missed_fire() {
    let utc = Options::in_zone(TimeZone::UTC);
    let every_second = tick_cronexpr::parse("* * * * * *", &utc).unwrap();
    let start: Timestamp = "2026-12-04T10:00:00.5Z".parse().unwrap();
    for catch_up in [true, false] {
        let mut p = Planner::new(
            vec![PlanJob {
                id: "s".into(),
                schedule: Some(Arc::new(Cron(every_second.clone()))),
                catch_up,
            }],
            start,
            &|_| None,
        );
        // A suspended weekend: 48h of every-second fire times.
        let now = go::add_nanos(start, 48 * HOUR);
        let (due, missed) = p.step(now);
        let latest = go::truncate(now, go::SECOND);
        let burst = crate::planner::DEFAULT_MAX_BURST as i64;
        assert_eq!(missed.len(), 1);
        assert!(missed[0].truncated, "{:?}", missed[0]);
        assert_eq!(
            missed[0].last,
            go::add_nanos(latest, -burst * go::SECOND),
            "missed record names the latest fire too old to run"
        );
        let on_time: Vec<_> = due.iter().filter(|d| !d.catch_up).collect();
        assert_eq!(on_time.len(), burst as usize, "{due:?}");
        assert_eq!(on_time.last().map(|d| d.scheduled), Some(latest));
        // The job runs on time anyway, so catch-up adds no extra run.
        assert_eq!(due.iter().filter(|d| d.catch_up).count(), 0);
        assert_eq!(p.last_fired("s"), Some(latest));
        assert_eq!(p.next_fire("s"), every_second.next(now));
    }
}
