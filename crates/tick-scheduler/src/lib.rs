//! Tick's tick loop: it computes which jobs are due, dispatches them to an executor, and decides
//! what happens to fire times that passed while the agent was down or the clock jumped (catch-up
//! policy, off by default; `# tick: catchup=true` per job). Port of `internal/scheduler`.
//!
//! Timing rules (deviations from cronie are marked):
//! - A fire time is dispatched at most once per scheduler lifetime, and never again across
//!   restarts if `history` reports it as already run (no double-fire).
//! - Fire times at most `jump_threshold` late (default 5m) are dispatched normally, each one,
//!   like cronie's "small jump" handling.
//! - Fire times more than `jump_threshold` late are "missed" (agent was down, host suspended,
//!   clock jumped forward). With catch-up on, the job runs once, scheduled at the latest missed
//!   time (anacron/systemd `Persistent=` style). With catch-up off, the misses are recorded as one
//!   skipped run with a reason; they are never silent. Deviation: cronie runs fixed-time jobs
//!   skipped by a forward jump of up to 3h; Tick leaves that to DST handling in the cron
//!   expression and to the catch-up policy.
//! - Backward clock jumps of up to `backward_reset` (default 3h) never re-run a fire time that
//!   already ran: jobs wait until the wall clock passes their last fire. Deviation: cronie keeps
//!   running wildcard (e.g. every-minute) jobs during the repeated interval. Larger backward
//!   jumps (a badly wrong clock being corrected) reset every job to the next fire after the new
//!   time.
//! - @reboot jobs run once when the scheduler starts, if `run_reboot` allows it.
#![forbid(unsafe_code)]

mod jobs;
mod planner;

pub use jobs::{
    Options, derive_name, linux_boot_id, linux_boot_id_from, parse_bool, parse_options, program,
    reboot_once,
};
pub use planner::{
    DEFAULT_BACKWARD_RESET, DEFAULT_JUMP_THRESHOLD, DEFAULT_MAX_BURST, Due, Missed, PlanJob,
    Planner, Schedule,
};

use crossbeam_channel::{Receiver, Sender, select};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tick_api::{Run, RunStatus};
use tick_assert::go;
use tick_executor::{Context, ContextError, Executor, Spec};

/// Abstracts time for tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
    /// A channel that receives once `d` has passed.
    fn after(&self, d: Duration) -> Receiver<Instant>;
    /// How long before a fire time to wake up first and then sleep the short remainder again.
    /// OS timers fire late on long sleeps (timer coalescing, VM clock drift), so a single
    /// sleep to the fire time starts jobs milliseconds late; the short second sleep is precise.
    /// Zero (the default) means one sleep.
    fn landing(&self) -> Duration {
        Duration::ZERO
    }
}

/// The wall clock.
pub struct RealClock;

impl Clock for RealClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    fn after(&self, d: Duration) -> Receiver<Instant> {
        crossbeam_channel::after(d)
    }

    fn landing(&self) -> Duration {
        Duration::from_millis(20)
    }
}

/// One schedulable job.
#[derive(Clone, Default)]
pub struct Job {
    pub id: String,
    /// `None` for @reboot-only jobs.
    pub schedule: Option<Arc<dyn Schedule>>,
    /// Run once at scheduler start (@reboot).
    pub reboot: bool,
    /// Run once after missed fire times (annotation `catchup=true`).
    pub catch_up: bool,
    pub spec: Spec,
}

/// Receives every finished run and every skipped/missed record. Called from job threads.
pub type RecordFn = Arc<dyn Fn(Run) + Send + Sync>;
/// The latest scheduled time already run for a job (e.g. from the journal).
pub type HistoryFn = Arc<dyn Fn(&str) -> Option<Timestamp> + Send + Sync>;
/// Whether @reboot jobs should run at this start (see [`reboot_once`]).
pub type RebootFn = Arc<dyn Fn() -> bool + Send + Sync>;
/// A log sink for formatted lines.
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Wires a [`Planner`] to an [`Executor`] and a run sink.
pub struct Scheduler {
    pub jobs: Vec<Job>,
    pub exec: Arc<dyn Executor>,
    /// Default [`RealClock`].
    pub clock: Option<Arc<dyn Clock>>,
    pub record: Option<RecordFn>,
    /// Used for catch-up and to avoid double-firing across restarts. Optional.
    pub history: Option<HistoryFn>,
    /// `None` means @reboot jobs always run.
    pub run_reboot: Option<RebootFn>,
    /// Default: the host name.
    pub host: String,
    pub logf: Option<LogFn>,
    /// See [`Planner`].
    pub jump_threshold: Duration,
    pub backward_reset: Duration,
    /// Wake at least this often to notice clock jumps (default 30s).
    pub max_sleep: Duration,
    /// How long running jobs get after the context ends before being canceled (default 30s).
    pub shutdown_grace: Duration,

    planner: Mutex<Option<Planner>>,
    reload_tx: Sender<Vec<Job>>,
    reload_rx: Receiver<Vec<Job>>,
}

/// A job run handed to a thread.
type Task = Box<dyn FnOnce() + Send>;

/// Counts running job threads (Go's `sync.WaitGroup`).
#[derive(Clone, Default)]
struct WaitGroup(Arc<(Mutex<usize>, Condvar)>);

impl WaitGroup {
    fn add(&self) {
        *self.0.0.lock().unwrap_or_else(|p| p.into_inner()) += 1;
    }

    fn done(&self) {
        let mut n = self.0.0.lock().unwrap_or_else(|p| p.into_inner());
        *n -= 1;
        if *n == 0 {
            self.0.1.notify_all();
        }
    }

    /// Waits until the count is zero or `limit` passes; true if it reached zero.
    fn wait(&self, limit: Option<Duration>) -> bool {
        let deadline = limit.map(|d| Instant::now() + d);
        let mut n = self.0.0.lock().unwrap_or_else(|p| p.into_inner());
        while *n > 0 {
            match deadline {
                None => n = self.0.1.wait(n).unwrap_or_else(|p| p.into_inner()),
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return false;
                    }
                    n = self
                        .0
                        .1
                        .wait_timeout(n, dl - now)
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
            }
        }
        true
    }
}

impl Scheduler {
    /// A scheduler for `jobs` with every other setting at its default.
    pub fn new(jobs: Vec<Job>, exec: Arc<dyn Executor>) -> Scheduler {
        let (reload_tx, reload_rx) = crossbeam_channel::bounded(0);
        Scheduler {
            jobs,
            exec,
            clock: None,
            record: None,
            history: None,
            run_reboot: None,
            host: String::new(),
            logf: None,
            jump_threshold: Duration::ZERO,
            backward_reset: Duration::ZERO,
            max_sleep: Duration::ZERO,
            shutdown_grace: Duration::ZERO,
            planner: Mutex::new(None),
            reload_tx,
            reload_rx,
        }
    }

    fn logf(&self, msg: &str) {
        if let Some(f) = &self.logf {
            f(msg);
        }
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone().unwrap_or_else(|| Arc::new(RealClock))
    }

    fn lock_planner(&self) -> std::sync::MutexGuard<'_, Option<Planner>> {
        self.planner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The next time job `id` will fire, once `run` has started (`None` otherwise).
    pub fn next_fire(&self, id: &str) -> Option<Timestamp> {
        self.lock_planner().as_ref().and_then(|p| p.next_fire(id))
    }

    /// Schedules jobs until `ctx` ends, then lets running jobs finish (up to `shutdown_grace`)
    /// before canceling them. It returns the context's error.
    pub fn run(&self, ctx: &Context) -> ContextError {
        let clk = self.clock();
        let start = clk.now();
        let host = if self.host.is_empty() {
            tick_executor::hostname()
        } else {
            self.host.clone()
        };
        // The job set: the scheduler's own until a reload replaces it (no copy per job).
        let mut reloaded: Option<Vec<Job>> = None;
        let (mut by_id, p) = self.build(&self.jobs, start, None);
        *self.lock_planner() = Some(p);

        let job_ctx = Context::new();
        let wg = WaitGroup::default();
        // Threads started just before a fire time and parked here, so the fire itself does not
        // wait for thread creation (see `Clock::landing`). Dropped after each dispatch round,
        // which ends any thread that got no job.
        let standby: std::cell::RefCell<Option<Sender<Task>>> = std::cell::RefCell::new(None);
        let dispatch = |j: &Job, scheduled: Timestamp, note: &'static str| {
            wg.add();
            let (wg, exec, record, spec, job_ctx) = (
                wg.clone(),
                self.exec.clone(),
                self.record.clone(),
                j.spec.clone(),
                job_ctx.clone(),
            );
            let task: Task = Box::new(move || {
                let mut r = exec.run(&job_ctx, &spec, scheduled);
                if !note.is_empty() {
                    r.reason = if r.reason.is_empty() {
                        note.to_string()
                    } else {
                        format!("{note}; {}", r.reason)
                    };
                }
                if let Some(rec) = &record {
                    rec(r);
                }
                wg.done();
            });
            let task = match standby.borrow().as_ref() {
                Some(tx) => match tx.try_send(task) {
                    Ok(()) => return,
                    Err(e) => e.into_inner(),
                },
                None => task,
            };
            std::thread::spawn(task);
        };

        if self.run_reboot.as_ref().is_none_or(|f| f()) {
            let mut seen = HashSet::new();
            for j in &self.jobs {
                if seen.insert(j.id.clone()) && j.reboot {
                    self.logf(&format!("scheduler: @reboot {}", j.id));
                    dispatch(j, start, "");
                }
            }
        }

        let max_sleep = if self.max_sleep.is_zero() {
            Duration::from_secs(30)
        } else {
            self.max_sleep
        };
        loop {
            let now = clk.now();
            let (due, missed, wake) = {
                let mut guard = self.lock_planner();
                let p = guard.as_mut().expect("planner set above");
                let (due, missed) = p.step(now);
                (due, missed, p.next_wake())
            };
            for m in &missed {
                self.handle_missed(m, now, &host);
            }
            let jobs = reloaded.as_deref().unwrap_or(&self.jobs);
            for d in &due {
                if let Some(&i) = by_id.get(&d.job_id) {
                    dispatch(
                        &jobs[i],
                        d.scheduled,
                        if d.catch_up {
                            "catch-up run for missed fire time(s)"
                        } else {
                            ""
                        },
                    );
                }
            }

            standby.borrow_mut().take();

            let mut sleep = max_sleep;
            if let Some(w) = wake {
                let mut d = Duration::from_nanos(go::nanos_between(now, w).max(0) as u64);
                let land = clk.landing();
                if d > land {
                    d -= land;
                }
                sleep = sleep.min(d);
                // The last short sleep before a fire: park one thread per job due then.
                if !land.is_zero() && d < land && standby.borrow().is_none() {
                    let n = self.lock_planner().as_ref().map_or(0, |p| p.due_at(w));
                    if n > 0 {
                        let (tx, rx) = crossbeam_channel::bounded::<Task>(0);
                        for _ in 0..n {
                            let rx = rx.clone();
                            std::thread::spawn(move || {
                                if let Ok(task) = rx.recv() {
                                    task();
                                }
                            });
                        }
                        *standby.borrow_mut() = Some(tx);
                    }
                }
            }
            let timer = clk.after(sleep);
            select! {
                recv(ctx.done()) -> _ => {
                    self.drain(&wg, &job_ctx);
                    return ctx.err().unwrap_or(ContextError::Canceled);
                }
                recv(timer) -> _ => {}
                recv(self.reload_rx) -> new_jobs => {
                    // Running jobs keep running; fire times already handled are not repeated.
                    let Ok(new_jobs) = new_jobs else { continue };
                    let now = clk.now();
                    let mut guard = self.lock_planner();
                    let (ids, p) = self.build(&new_jobs, now, guard.as_ref());
                    reloaded = Some(new_jobs);
                    by_id = ids;
                    *guard = Some(p);
                    drop(guard);
                    self.logf(&format!("scheduler: reloaded {} job(s)", by_id.len()));
                }
            }
        }
    }

    /// Replaces the job set of a running scheduler (e.g. after a crontab edit) without
    /// interrupting running jobs. @reboot jobs are not run again. It blocks until `run` picks it up.
    pub fn reload(&self, ctx: &Context, jobs: Vec<Job>) -> Result<(), ContextError> {
        select! {
            send(self.reload_tx, jobs) -> _ => Ok(()),
            recv(ctx.done()) -> _ => Err(ctx.err().unwrap_or(ContextError::Canceled)),
        }
    }

    /// Indexes jobs and makes a planner. Fire times already handled by `prev` (if any) or
    /// recorded in `history` are not repeated.
    fn build(
        &self,
        jobs: &[Job],
        now: Timestamp,
        prev: Option<&Planner>,
    ) -> (HashMap<String, usize>, Planner) {
        let mut by_id = HashMap::with_capacity(jobs.len());
        let mut plan = Vec::new();
        let mut last: HashMap<String, Timestamp> = HashMap::new();
        for (i, j) in jobs.iter().enumerate() {
            if by_id.contains_key(&j.id) {
                self.logf(&format!(
                    "scheduler: duplicate job ID {}: later entry ignored",
                    go::quote(&j.id)
                ));
                continue;
            }
            by_id.insert(j.id.clone(), i);
            plan.push(PlanJob {
                id: j.id.clone(),
                schedule: j.schedule.clone(),
                catch_up: j.catch_up,
            });
            if j.schedule.is_none() {
                continue;
            }
            let mut t = self.history.as_ref().and_then(|h| h(&j.id));
            if let Some(lf) = prev.and_then(|p| p.last_fired(&j.id))
                && t.is_none_or(|t| lf > t)
            {
                t = Some(lf);
            }
            if let Some(t) = t {
                last.insert(j.id.clone(), t);
            }
        }
        let mut p = Planner::new(plan, now, &|id| last.get(id).copied());
        p.jump_threshold = self.jump_threshold;
        p.backward_reset = self.backward_reset;
        (by_id, p)
    }

    fn drain(&self, wg: &WaitGroup, job_ctx: &Context) {
        let grace = if self.shutdown_grace.is_zero() {
            Duration::from_secs(30)
        } else {
            self.shutdown_grace
        };
        if !wg.wait(Some(grace)) {
            self.logf(&format!(
                "scheduler: shutdown grace {} over; canceling running jobs",
                go::format_duration(grace)
            ));
            job_ctx.cancel();
            wg.wait(None);
        }
    }

    fn handle_missed(&self, m: &Missed, now: Timestamp, host: &str) {
        let count = if m.truncated {
            format!("at least {}", m.count)
        } else {
            m.count.to_string()
        };
        let tz = TimeZone::system();
        let span = format!(
            "{count} fire time(s) from {} to {}",
            go::rfc3339(m.first, &tz),
            go::rfc3339(m.last, &tz)
        );
        if m.caught_up {
            self.logf(&format!(
                "scheduler: {}: missed {span}; one run covers them",
                m.job_id
            ));
            return;
        }
        self.logf(&format!(
            "scheduler: {}: missed {span} (catch-up off)",
            m.job_id
        ));
        if let Some(rec) = &self.record {
            rec(Run {
                id: tick_executor::new_run_id(now),
                job_id: m.job_id.clone(),
                host: host.to_string(),
                scheduled: Some(m.last),
                started: now,
                finished: Some(now),
                status: RunStatus::Skipped,
                exit_code: 0,
                attempt: 0,
                reason: format!(
                    "missed {span}: the agent was not running or the clock jumped; catch-up is off \
                     (add catchup=true to the job's # tick: comment to run once after downtime)"
                ),
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                assertions: vec![],
            });
        }
    }
}

#[cfg(test)]
mod tests;
