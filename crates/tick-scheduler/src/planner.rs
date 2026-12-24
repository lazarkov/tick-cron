//! The pure scheduling state machine.
use jiff::Timestamp;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tick_assert::go;

/// Yields fire times. The cron expression type of `tick-cronexpr` implements it.
pub trait Schedule: Send + Sync {
    /// The first fire time strictly after `after`, or `None` if there is none.
    fn next(&self, after: Timestamp) -> Option<Timestamp>;
}

/// Fire times at most this late are dispatched normally.
pub const DEFAULT_JUMP_THRESHOLD: Duration = Duration::from_secs(5 * 60);
/// Backward clock jumps larger than this reset every job.
pub const DEFAULT_BACKWARD_RESET: Duration = Duration::from_secs(3 * 3600);
/// On-time fires dispatched per job per step; extra ones are reported missed.
pub const DEFAULT_MAX_BURST: usize = 60;
/// Fire times counted per job per step before giving up counting (the record then says "at
/// least"). Counting walks the schedule one fire at a time on the scheduler's thread, so it is
/// kept small: after a day's downtime an every-second job has 86,400 missed fires.
const MAX_COUNT: usize = 1000;
/// Fire times counted per step over all jobs: past it, the remaining jobs are not counted
/// (their records say "at least"), so a crontab of many dense jobs cannot stall the step.
const MAX_STEP_COUNT: usize = 200_000;

/// One fire to dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub job_id: String,
    /// Position of the job in the list the planner was made from.
    pub index: usize,
    pub scheduled: Timestamp,
    /// A catch-up run standing in for missed fire times.
    pub catch_up: bool,
}

/// Fire times that were not run on time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missed {
    pub job_id: String,
    /// Number of missed fire times (a lower bound if `truncated`).
    pub count: usize,
    /// Counting stopped at an internal cap.
    pub truncated: bool,
    pub first: Timestamp,
    pub last: Timestamp,
    /// A catch-up run (or an on-time run in the same step) covers them.
    pub caught_up: bool,
}

/// The planner's view of a job.
#[derive(Clone)]
pub struct PlanJob {
    pub id: Arc<str>,
    /// `None`: never fires periodically (e.g. @reboot only).
    pub schedule: Option<Arc<dyn Schedule>>,
    pub catch_up: bool,
}

struct JobState {
    job: PlanJob,
    /// Next fire time to consider; `None` = never.
    next: Option<Timestamp>,
    /// Latest fire time dispatched or accounted for.
    last_fired: Option<Timestamp>,
}

/// Feed it wall-clock times with [`Planner::step`] and it returns what to run. It does no I/O.
pub struct Planner {
    /// Zero = [`DEFAULT_JUMP_THRESHOLD`].
    pub jump_threshold: Duration,
    /// Zero = [`DEFAULT_BACKWARD_RESET`].
    pub backward_reset: Duration,
    /// Zero = [`DEFAULT_MAX_BURST`].
    pub max_burst: usize,
    jobs: Vec<JobState>,
    last: Timestamp,
    /// Fire times at or before this (the agent was not running then) are missed, never run on
    /// time, however recent: like cron, a restart does not replay the minutes it was down.
    started: Timestamp,
}

fn nanos(d: Duration) -> i64 {
    i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
}

/// The latest fire time at or before `now`, given a fire time `fire <= now`: a binary search
/// on "is there a fire time in (x, now]", which needs only `next` (about 64 calls).
fn latest_fire(s: &dyn Schedule, fire: Timestamp, now: Timestamp) -> Timestamp {
    let fires_after = |x: Timestamp| s.next(x).is_some_and(|t| t <= now);
    // Invariant: fires_after(lo) and !fires_after(hi).
    let (mut lo, mut hi) = (go::add_nanos(fire, -1), now);
    while go::nanos_between(lo, hi) > 1 {
        let mid = go::add_nanos(lo, go::nanos_between(lo, hi) / 2);
        if fires_after(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    s.next(lo).filter(|t| *t <= now).unwrap_or(fire)
}

impl Planner {
    /// Prepares `jobs` at time `now`. `last` gives the latest fire time already run per job (from
    /// the journal). A job with a last time resumes right after it, so a restart neither
    /// double-fires nor silently forgets what ran while the agent was down: the fire times it
    /// missed are reported, and run once only with catch-up on.
    pub fn new(
        jobs: Vec<PlanJob>,
        now: Timestamp,
        last: &dyn Fn(&str) -> Option<Timestamp>,
    ) -> Planner {
        let mut p = Planner {
            jump_threshold: Duration::ZERO,
            backward_reset: Duration::ZERO,
            max_burst: 0,
            jobs: Vec::with_capacity(jobs.len()),
            last: now,
            // Include a fire time within the current second (agent started at hh:mm:00.3).
            started: go::add_nanos(go::truncate(now, go::SECOND), -1),
        };
        for job in jobs {
            let mut st = JobState {
                job,
                next: None,
                last_fired: None,
            };
            if let Some(s) = st.job.schedule.clone() {
                // A last fire slightly in the future (clock stepped back since) still counts, so
                // it is not run twice; one far in the future is a clock that was wrong.
                match last(&st.job.id) {
                    Some(lf) if go::nanos_between(now, lf) <= nanos(DEFAULT_BACKWARD_RESET) => {
                        st.last_fired = Some(lf);
                        st.next = s.next(lf);
                    }
                    _ => st.next = s.next(p.started),
                }
            }
            p.jobs.push(st);
        }
        p
    }

    fn jump_threshold(&self) -> i64 {
        nanos(if self.jump_threshold.is_zero() {
            DEFAULT_JUMP_THRESHOLD
        } else {
            self.jump_threshold
        })
    }

    fn backward_reset(&self) -> i64 {
        nanos(if self.backward_reset.is_zero() {
            DEFAULT_BACKWARD_RESET
        } else {
            self.backward_reset
        })
    }

    fn max_burst(&self) -> usize {
        if self.max_burst == 0 {
            DEFAULT_MAX_BURST
        } else {
            self.max_burst
        }
    }

    /// Advances to `now` and returns the fires to dispatch and the misses to record.
    pub fn step(&mut self, now: Timestamp) -> (Vec<Due>, Vec<Missed>) {
        if go::nanos_between(now, self.last) > self.backward_reset() {
            // The clock was wrong when the agent started: its start time means nothing now.
            self.started = self.started.min(now);
            for j in &mut self.jobs {
                j.last_fired = None;
                if let Some(s) = &j.job.schedule {
                    j.next = s.next(now);
                }
            }
        }
        self.last = now;

        let mut due = Vec::new();
        let mut missed = Vec::new();
        let threshold = self.jump_threshold();
        let burst = self.max_burst();
        let mut budget = MAX_STEP_COUNT;
        for (index, j) in self.jobs.iter_mut().enumerate() {
            let Some(s) = j.job.schedule.clone() else {
                continue;
            };
            match j.next {
                Some(n) if n <= now => {}
                _ => continue,
            }
            let mut on_time: Vec<Timestamp> = Vec::new();
            let mut m = Missed {
                job_id: String::new(),
                count: 0,
                truncated: false,
                first: now,
                last: now,
                caught_up: false,
            };
            let mut f = j.next;
            let mut n = 0;
            let limit = MAX_COUNT.min(budget).max(1);
            let mut limited = false;
            while let Some(fire) = f.filter(|t| *t <= now) {
                n += 1;
                if limited && n > 2 * limit {
                    // Even the recent window is too dense to walk: stop for good.
                    m.last = latest_fire(&*s, fire, now);
                    f = s.next(now);
                    break;
                }
                if !limited && n > limit {
                    limited = true;
                    m.truncated = true;
                    // The rest are not counted, up to the fires recent enough to run on time:
                    // the record and a catch-up run must still name the latest missed time
                    // (and a restart must resume after it), and the fire due now still runs.
                    let cut = go::add_nanos(now, -threshold);
                    if fire <= cut {
                        if m.count == 0 {
                            m.first = fire;
                        }
                        m.last = latest_fire(&*s, fire, cut);
                        f = s.next(cut);
                        continue;
                    }
                }
                if fire > self.started && go::nanos_between(fire, now) <= threshold {
                    on_time.push(fire);
                } else {
                    if m.count == 0 {
                        m.first = fire;
                    }
                    m.count += 1;
                    m.last = fire;
                }
                let mut nf = s.next(fire);
                if nf.is_none_or(|t| t <= fire) {
                    // Defensive: a broken schedule must not spin.
                    nf = s.next(now).filter(|t| *t > now);
                }
                f = nf;
            }
            budget = budget.saturating_sub(n);
            j.next = f;
            if on_time.len() > burst {
                let extra: Vec<Timestamp> = on_time.drain(..on_time.len() - burst).collect();
                if m.count == 0 {
                    m.first = extra[0];
                    m.last = extra[extra.len() - 1];
                } else if m.last < extra[extra.len() - 1] {
                    m.last = extra[extra.len() - 1];
                }
                m.count += extra.len();
            }
            for t in &on_time {
                due.push(Due {
                    index,
                    job_id: j.job.id.to_string(),
                    scheduled: *t,
                    catch_up: false,
                });
                j.last_fired = Some(*t);
            }
            if m.count > 0 {
                m.job_id = j.job.id.to_string();
                if !on_time.is_empty() {
                    m.caught_up = true; // the on-time run already covers the misses
                } else if j.job.catch_up {
                    m.caught_up = true;
                    due.push(Due {
                        index,
                        job_id: j.job.id.to_string(),
                        scheduled: m.last,
                        catch_up: true,
                    });
                    j.last_fired = Some(m.last);
                } else if j.last_fired.is_none_or(|lf| m.last > lf) {
                    j.last_fired = Some(m.last);
                }
                missed.push(m);
            }
        }
        (due, missed)
    }

    /// The earliest upcoming fire time across jobs, or `None` if none will fire.
    pub fn next_wake(&self) -> Option<Timestamp> {
        self.jobs.iter().filter_map(|j| j.next).min()
    }

    /// How many jobs fire next at exactly `t`.
    pub fn due_at(&self, t: Timestamp) -> usize {
        self.jobs.iter().filter(|j| j.next == Some(t)).count()
    }

    /// The next fire time the planner will consider for job `id` (`None` if none or unknown).
    pub fn next_fire(&self, id: &str) -> Option<Timestamp> {
        self.jobs
            .iter()
            .find(|j| &*j.job.id == id)
            .and_then(|j| j.next)
    }

    /// Every job's latest fire time dispatched or accounted for, by ID.
    pub fn last_fired_all(&self) -> HashMap<&str, Timestamp> {
        self.jobs
            .iter()
            .filter_map(|j| j.last_fired.map(|t| (&*j.job.id, t)))
            .collect()
    }

    /// The latest fire time job `id` dispatched or accounted for (`None` if none).
    pub fn last_fired(&self, id: &str) -> Option<Timestamp> {
        self.jobs
            .iter()
            .find(|j| &*j.job.id == id)
            .and_then(|j| j.last_fired)
    }
}
