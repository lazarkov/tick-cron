//! Matching observed runs to crontab entries, missed-fire detection, and conversion to runs.
use crate::parse::Observed;
use crate::truncate;
use jiff::Timestamp;
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tick_api::{Run, RunStatus};
use tick_assert::go;

const SECOND: i128 = 1_000_000_000;
const MINUTE: i128 = 60 * SECOND;

/// Yields fire times (the cron expression type satisfies it).
pub trait Schedule: Send + Sync {
    /// The first fire time strictly after `after`, or `None` if there is none.
    fn next(&self, after: Timestamp) -> Option<Timestamp>;
}

/// A crontab entry as shadow mode sees it.
#[derive(Clone, Default)]
pub struct Job {
    pub id: String,
    /// Owner (user crontab) or user column (system crontab); empty matches any.
    pub user: String,
    /// Command text before the first unescaped `%`.
    pub command: String,
    /// Text after it (with `%` turned into newlines), empty if none.
    pub stdin: String,
    /// Optional: disambiguates identical commands and enables missed-run detection.
    pub schedule: Option<Arc<dyn Schedule>>,
}

impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("id", &self.id)
            .field("user", &self.user)
            .field("command", &self.command)
            .field("stdin", &self.stdin)
            .field("schedule", &self.schedule.as_ref().map(|_| "<schedule>"))
            .finish()
    }
}

/// The shortest logged command treated as a truncated version of a longer one
/// (syslog daemons cut long lines).
const MIN_PREFIX: usize = 120;

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Job {
    /// The ways cron may log the job's command.
    fn command_forms(&self) -> Vec<String> {
        let mut forms = vec![normalize(&self.command)];
        if !self.stdin.is_empty() {
            let raw = format!("{}%{}", self.command, self.stdin.replace('\n', "%"));
            forms.push(normalize(&raw));
            forms.push(normalize(raw.strip_suffix('%').unwrap_or(&raw)));
            forms.push(normalize(&format!("{raw}%")));
        }
        forms
    }

    fn matches(&self, o: &Observed) -> bool {
        if !self.user.is_empty() && !o.user.is_empty() && self.user != o.user {
            return false;
        }
        let got = normalize(&o.command);
        self.command_forms().iter().any(|f| {
            got == *f
                || (got.len() >= MIN_PREFIX && f.starts_with(&got))
                // cron logs the raw line; the parser unescaped \% → %.
                || got == f.replace('%', "\\%")
                || got.replace("\\%", "%") == *f
        })
    }
}

/// Whether `s` fires within the minute (or second) containing `t`.
fn fires_at(s: &dyn Schedule, t: Timestamp) -> bool {
    [SECOND, MINUTE].into_iter().any(|unit| {
        let start = truncate(t, unit);
        s.next(go::add_nanos(start, -1))
            .is_some_and(|n| n >= start && n <= t)
    })
}

/// Assigns observed runs to jobs by command and user. When several jobs share a command, the
/// one whose schedule fires at the observed time wins. Returns runs per job ID and the runs
/// that match no job (e.g. a crontab tick was not shown).
pub fn match_runs(
    obs: &[Observed],
    jobs: &[Job],
) -> (BTreeMap<String, Vec<Observed>>, Vec<Observed>) {
    let mut by_job: BTreeMap<String, Vec<Observed>> = BTreeMap::new();
    let mut unmatched = Vec::new();
    for o in obs {
        let cands: Vec<&Job> = jobs.iter().filter(|j| j.matches(o)).collect();
        let Some(first) = cands.first() else {
            unmatched.push(o.clone());
            continue;
        };
        let pick = cands
            .iter()
            .find(|c| {
                c.schedule
                    .as_ref()
                    .is_some_and(|s| fires_at(s.as_ref(), o.time))
            })
            .unwrap_or(first);
        by_job.entry(pick.id.clone()).or_default().push(o.clone());
    }
    (by_job, unmatched)
}

fn nanos(d: Duration) -> i64 {
    i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)
}

/// The fire times of `s` in `(from, to-grace]` with no observed start within
/// `[fire, fire+grace]`. `seen` need not be sorted.
pub fn missed_fires(
    s: &dyn Schedule,
    seen: &[Timestamp],
    from: Timestamp,
    to: Timestamp,
    grace: Duration,
) -> Vec<Timestamp> {
    let mut sorted = seen.to_vec();
    sorted.sort();
    let limit = go::add_nanos(to, -nanos(grace));
    let mut missed = Vec::new();
    let mut i = 0;
    let mut f = s.next(from);
    let mut n = 0;
    while let Some(fire) = f {
        if fire > limit || n >= 100_000 {
            break;
        }
        while i < sorted.len() && sorted[i] < fire {
            i += 1;
        }
        if i < sorted.len() && sorted[i] <= go::add_nanos(fire, nanos(grace)) {
            i += 1;
        } else {
            missed.push(fire);
        }
        f = s.next(fire);
        n += 1;
    }
    missed
}

/// One job's observed history over a window.
#[derive(Debug, Clone)]
pub struct JobReport {
    pub job: Job,
    pub runs: Vec<Observed>,
    /// Latest observed start, `None` if never seen.
    pub last: Option<Timestamp>,
    /// Runs with a logged non-zero exit.
    pub failures: usize,
    /// Expected fire times with no observed start (empty without a schedule).
    pub missed: Vec<Timestamp>,
}

/// Matches observed runs to jobs and, for jobs with a schedule, finds missed fire times in
/// `(from, to]`. `grace` is how late a start may be and still count (cron logs within seconds;
/// 2 minutes is generous).
pub fn analyze(
    jobs: &[Job],
    obs: &[Observed],
    from: Timestamp,
    to: Timestamp,
    grace: Duration,
) -> (Vec<JobReport>, Vec<Observed>) {
    let (mut by_job, unmatched) = match_runs(obs, jobs);
    let reports = jobs
        .iter()
        .map(|j| {
            let runs = by_job.remove(&j.id).unwrap_or_default();
            let seen: Vec<Timestamp> = runs.iter().map(|o| o.time).collect();
            let last = seen.iter().max().copied();
            let failures = runs.iter().filter(|o| o.failed()).count();
            let missed = j
                .schedule
                .as_ref()
                .map(|s| missed_fires(s.as_ref(), &seen, from, to, grace))
                .unwrap_or_default();
            JobReport {
                job: j.clone(),
                runs,
                last,
                failures,
                missed,
            }
        })
        .collect();
    (reports, unmatched)
}

fn obs_id(key: &str) -> String {
    let sum = Sha1::digest(key.as_bytes());
    format!(
        "obs-{}",
        sum[..10]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

fn unix_nano(t: Timestamp) -> i64 {
    t.as_nanosecond() as i64
}

fn run(id: String, job_id: &str, host: &str) -> Run {
    Run {
        id,
        job_id: job_id.to_string(),
        host: host.to_string(),
        scheduled: None,
        started: Timestamp::UNIX_EPOCH,
        finished: None,
        status: RunStatus::Observed,
        exit_code: 0,
        attempt: 0,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    }
}

/// Converts an observation into a journal/uplink run. The ID is derived from host, PID, time
/// and command, so re-reading the same log never duplicates runs.
pub fn to_run(o: &Observed, job_id: &str) -> Run {
    let id = obs_id(&format!(
        "{}|{}|{}|{}",
        o.host,
        o.pid,
        unix_nano(o.time),
        o.command
    ));
    let mut r = run(id, job_id, &o.host);
    r.scheduled = Some(truncate(o.time, MINUTE));
    r.started = o.time;
    r.finished = o.ended;
    r.attempt = 1;
    r.reason = "observed in the cron log; exit status unknown".to_string();
    if o.exit_known {
        r.exit_code = o.exit_code;
        if o.exit_code != 0 {
            r.status = RunStatus::Failed;
            r.reason = format!("exit status {} (from the cron log)", o.exit_code);
        } else {
            r.reason = "observed in the cron log".to_string();
        }
    }
    if !o.notes.is_empty() {
        r.reason = format!("{}; {}", r.reason, o.notes.join("; "));
    }
    r
}

/// A skipped-run record for a fire time that cron never started.
pub fn missed_run(job_id: &str, host: &str, fire: Timestamp, now: Timestamp) -> Run {
    let id = obs_id(&format!("missed|{host}|{job_id}|{}", unix_nano(fire)));
    let mut r = run(id, job_id, host);
    r.scheduled = Some(fire);
    r.started = now;
    r.finished = Some(now);
    r.status = RunStatus::Skipped;
    r.reason =
        "missed: no CRON line in the log for this fire time (cron down, wrong crontab, or log rotated)".to_string();
    r
}
