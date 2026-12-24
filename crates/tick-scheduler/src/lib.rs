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
    /// Shared with `spec.job_id` and the planner (one copy per job).
    pub id: Arc<str>,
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
    /// Wake at least this often to notice clock jumps (default 60s, as often as cron does).
    pub max_sleep: Duration,
    /// Called when the scheduler goes idle: no job running and no fire for at least
    /// [`IDLE_SLEEP`], once after each burst of activity (e.g. to give memory back).
    pub on_idle: Option<Arc<dyn Fn() + Send + Sync>>,
    /// How long running jobs get after the context ends before being canceled (default 30s).
    pub shutdown_grace: Duration,
    /// Reload checks run on the scheduler thread (see [`Watch`]); `None`: only [`Scheduler::reload`].
    pub watch: Option<Watch>,
    /// Most runs in progress at once for one user other than root (0: no limit; default
    /// [`DEFAULT_MAX_PER_USER`]). A run past it is recorded as skipped, so one user's crontab
    /// cannot take every thread the daemon may create and stop everyone else's jobs.
    pub max_per_user: usize,

    planner: Mutex<Option<Planner>>,
    reload_tx: Sender<Vec<Job>>,
    reload_rx: Receiver<Vec<Job>>,
}

/// When to look for a new job set, checked on the scheduler's own thread (no reload thread).
pub struct Watch {
    /// Reload now, changed or not (SIGHUP): `check(true)`.
    pub hup: Receiver<()>,
    /// Something may have changed (file notifications): `check(false)`.
    pub changed: Receiver<()>,
    /// Also `check(false)` this often, for sources nothing notifies about; zero: never.
    pub every: Duration,
    /// The new job set, or `None` when there is nothing to reload. The flag forces a reload.
    pub check: Arc<dyn Fn(bool) -> Option<Vec<Job>> + Send + Sync>,
}

/// The shortest time to the next fire that counts as idle (see [`Scheduler::on_idle`]): a
/// crontab that fires every minute keeps its memory warm instead of paying to fault it back.
pub const IDLE_SLEEP: Duration = Duration::from_secs(5 * 60);

/// Default for [`Scheduler::max_per_user`].
pub const DEFAULT_MAX_PER_USER: usize = 512;

/// Most threads parked before a fire time (see `Clock::landing`).
const MAX_STANDBY: usize = 64;

/// A job run handed to a thread.
type Task = Box<dyn FnOnce() + Send>;

/// Runs in progress per user, for [`Scheduler::max_per_user`].
#[derive(Clone, Default)]
struct PerUser(Arc<Mutex<HashMap<Arc<str>, usize>>>);

impl PerUser {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Arc<str>, usize>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Counts a run for `user` unless it already has `max` (0: no limit).
    fn try_add(&self, user: &Arc<str>, max: usize) -> bool {
        let mut m = self.lock();
        let n = m.entry(user.clone()).or_default();
        if max != 0 && *n >= max {
            return false;
        }
        *n += 1;
        true
    }

    fn remove(&self, user: &str) {
        let mut m = self.lock();
        if let Some(n) = m.get_mut(user) {
            *n -= 1;
            if *n == 0 {
                m.remove(user);
            }
        }
    }
}

/// Ends a run's bookkeeping when dropped: after the run, when its thread panics, or when the
/// thread could not be created at all.
struct Running {
    wg: WaitGroup,
    users: PerUser,
    user: Option<Arc<str>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(u) = &self.user {
            self.users.remove(u);
        }
        self.wg.done();
    }
}

/// Counts running job threads (Go's `sync.WaitGroup`).
#[derive(Clone, Default)]
struct WaitGroup(Arc<(Mutex<usize>, Condvar)>);

impl WaitGroup {
    fn add(&self) {
        *self.0.0.lock().unwrap_or_else(|p| p.into_inner()) += 1;
    }

    fn busy(&self) -> bool {
        *self.0.0.lock().unwrap_or_else(|p| p.into_inner()) > 0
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
            on_idle: None,
            shutdown_grace: Duration::ZERO,
            watch: None,
            max_per_user: DEFAULT_MAX_PER_USER,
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
        // Planner position -> position in the job list.
        let (mut slots, p) = self.build(&self.jobs, start, None);
        *self.lock_planner() = Some(p);

        let job_ctx = Context::new();
        let wg = WaitGroup::default();
        let users = PerUser::default();
        // Users told about their limit since their count last dropped below it (one log line).
        let warned: std::cell::RefCell<HashSet<Arc<str>>> = Default::default();
        // Threads started just before a fire time and parked here, so the fire itself does not
        // wait for thread creation (see `Clock::landing`). Dropped after each dispatch round,
        // which ends any thread that got no job.
        let standby: std::cell::RefCell<Option<Sender<Task>>> = std::cell::RefCell::new(None);
        let dispatch = |j: &Job, scheduled: Timestamp, note: &'static str| {
            // Root's jobs are never limited: root can stop the daemon anyway.
            let user: Option<Arc<str>> =
                (&*j.spec.user != "root" && !j.spec.user.is_empty()).then(|| j.spec.user.clone());
            if let Some(u) = &user {
                if !users.try_add(u, self.max_per_user) {
                    if warned.borrow_mut().insert(u.clone()) {
                        self.logf(&format!(
                            "scheduler: user {u} has {} runs in progress (the limit): skipping \
                             its new runs until some finish",
                            self.max_per_user
                        ));
                    }
                    self.skip(
                        &j.spec.job_id,
                        scheduled,
                        &host,
                        format!(
                            "skipped: user {u} already has {} runs in progress (tick run \
                         --max-jobs-per-user)",
                            self.max_per_user
                        ),
                    );
                    return;
                }
                warned.borrow_mut().remove(u);
            }
            wg.add();
            let running = Running {
                wg: wg.clone(),
                users: users.clone(),
                user,
            };
            let (exec, record, spec, job_ctx) = (
                self.exec.clone(),
                self.record.clone(),
                j.spec.clone(),
                job_ctx.clone(),
            );
            let task: Task = Box::new(move || {
                let _running = running;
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
            });
            let task = match standby.borrow().as_ref() {
                Some(tx) => match tx.try_send(task) {
                    Ok(()) => return,
                    Err(e) => e.into_inner(),
                },
                None => task,
            };
            // Never `thread::spawn`, which panics on this thread when the system refuses one
            // more thread (a thread or pid limit) and so would end the daemon. The run fails
            // instead; dropping the task ends its bookkeeping.
            if let Err(e) = std::thread::Builder::new().spawn(task) {
                self.logf(&format!(
                    "scheduler: {}: cannot start a thread for the run: {e}",
                    j.id
                ));
                self.skip(
                    &j.spec.job_id,
                    scheduled,
                    &host,
                    format!("failed: tick could not start a thread for the run: {e}"),
                );
            }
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

        // Set by anything that allocates or runs (start, a dispatch, a reload); cleared by on_idle.
        let mut busy = true;
        let max_sleep = if self.max_sleep.is_zero() {
            Duration::from_secs(60)
        } else {
            self.max_sleep
        };
        let never = crossbeam_channel::never();
        let (hup, changed, poll) = match &self.watch {
            Some(w) => (
                &w.hup,
                &w.changed,
                if w.every.is_zero() {
                    crossbeam_channel::never()
                } else {
                    crossbeam_channel::tick(w.every)
                },
            ),
            None => (&never, &never, crossbeam_channel::never()),
        };
        let check = |force: bool| self.watch.as_ref().and_then(|w| (w.check)(force));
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
                if let Some(&i) = slots.get(d.index) {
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
            busy |= !due.is_empty() || !missed.is_empty();

            let mut sleep = max_sleep;
            if let Some(w) = wake {
                let mut d = Duration::from_nanos(go::nanos_between(now, w).max(0) as u64);
                let land = clk.landing();
                // Timers run late in proportion to the sleep (coalescing; a VM's clock), so a
                // long sleep ends early by 1/64 of itself, and the short rest is slept again.
                if d > land * 2 {
                    let early = land + d / 64;
                    d = if d > early * 2 { d - early } else { d - land };
                }
                sleep = sleep.min(d);
                // The last short sleep before a fire: park one thread per job due then.
                if !land.is_zero() && d <= land * 2 && standby.borrow().is_none() {
                    // Capped: a fire with hundreds of jobs creates the rest on demand.
                    let n = self
                        .lock_planner()
                        .as_ref()
                        .map_or(0, |p| p.due_at(w))
                        .min(MAX_STANDBY);
                    if n > 0 {
                        let (tx, rx) = crossbeam_channel::bounded::<Task>(0);
                        for _ in 0..n {
                            let rx = rx.clone();
                            // Best effort: without standby threads the fire creates its own.
                            let parked = std::thread::Builder::new().spawn(move || {
                                if let Ok(task) = rx.recv() {
                                    task();
                                }
                            });
                            if parked.is_err() {
                                break;
                            }
                        }
                        *standby.borrow_mut() = Some(tx);
                    }
                }
            }
            let until_fire = wake.map_or(Duration::MAX, |w| {
                Duration::from_nanos(go::nanos_between(now, w).max(0) as u64)
            });
            if let Some(idle) = &self.on_idle
                && busy
                && until_fire >= IDLE_SLEEP
                && !wg.busy()
            {
                idle();
                busy = false;
            }
            let timer = clk.after(sleep);
            let new_jobs = select! {
                recv(ctx.done()) -> _ => {
                    self.drain(&wg, &job_ctx);
                    return ctx.err().unwrap_or(ContextError::Canceled);
                }
                recv(timer) -> _ => None,
                recv(self.reload_rx) -> new_jobs => new_jobs.ok(),
                recv(hup) -> _ => check(true),
                recv(changed) -> _ => check(false),
                recv(poll) -> _ => check(false),
            };
            if let Some(new_jobs) = new_jobs {
                // Running jobs keep running; fire times already handled are not repeated.
                let now = clk.now();
                let mut guard = self.lock_planner();
                let (ids, p) = self.build(&new_jobs, now, guard.as_ref());
                reloaded = Some(new_jobs);
                slots = ids;
                *guard = Some(p);
                drop(guard);
                self.logf(&format!("scheduler: reloaded {} job(s)", slots.len()));
                busy = true;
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
    fn build(&self, jobs: &[Job], now: Timestamp, prev: Option<&Planner>) -> (Vec<usize>, Planner) {
        let mut seen: HashSet<&str> = HashSet::with_capacity(jobs.len());
        let mut slots = Vec::with_capacity(jobs.len());
        let mut plan = Vec::new();
        let mut last: HashMap<&str, Timestamp> = HashMap::new();
        let prev_last = prev.map(Planner::last_fired_all).unwrap_or_default();
        for (i, j) in jobs.iter().enumerate() {
            if !seen.insert(&j.id) {
                self.logf(&format!(
                    "scheduler: duplicate job ID {}: later entry ignored",
                    go::quote(&j.id)
                ));
                continue;
            }
            slots.push(i);
            plan.push(PlanJob {
                id: j.id.clone(),
                schedule: j.schedule.clone(),
                catch_up: j.catch_up,
            });
            if j.schedule.is_none() {
                continue;
            }
            let mut t = self.history.as_ref().and_then(|h| h(&j.id));
            if let Some(&lf) = prev_last.get(&*j.id)
                && t.is_none_or(|t| lf > t)
            {
                t = Some(lf);
            }
            if let Some(t) = t {
                last.insert(&j.id, t);
            }
        }
        let mut p = Planner::new(plan, now, &|id| last.get(id).copied());
        p.jump_threshold = self.jump_threshold;
        p.backward_reset = self.backward_reset;
        (slots, p)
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

    /// Records a run of `job_id` that did not start, with `reason`: skipped, or failed when
    /// `reason` starts with "failed:".
    fn skip(&self, job_id: &str, scheduled: Timestamp, host: &str, reason: String) {
        let Some(rec) = &self.record else { return };
        let now = Timestamp::now();
        let failed = reason.starts_with("failed:");
        rec(Run {
            id: tick_executor::new_run_id(now),
            job_id: job_id.to_string(),
            host: host.to_string(),
            scheduled: Some(scheduled),
            started: now,
            finished: Some(now),
            status: if failed {
                RunStatus::Failed
            } else {
                RunStatus::Skipped
            },
            exit_code: if failed { -1 } else { 0 },
            attempt: if failed { 1 } else { 0 },
            reason: reason.trim_start_matches("failed: ").to_string(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            assertions: vec![],
        });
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
mod soak_tests;
#[cfg(test)]
mod tests;
