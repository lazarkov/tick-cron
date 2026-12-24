//! The control-plane persistence boundary (SQLite now, Postgres later).
use crate::duration::go_quote;
use jiff::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, HashSet};
use tick_api::{Alert, AlertKind, AuditEntry, JobSpec, Run, RunStatus};

/// Error from a [`Store`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// A host pushed a job ID that another host owns.
    #[error("controlplane: job id owned by another host: {0}")]
    Conflict(String),
    /// The caller passed something the store refuses (e.g. a run without an ID).
    #[error("{0}")]
    Invalid(String),
    /// A value that must be unique is taken: a ping token another job uses, or a run ID
    /// another host reported.
    #[error("{0}")]
    Duplicate(String),
    /// The backend failed (I/O, SQL, corrupt row, closed store).
    #[error("{0}")]
    Backend(String),
}

impl StoreError {
    /// Whether this is [`StoreError::Conflict`].
    pub fn is_conflict(&self) -> bool {
        matches!(self, StoreError::Conflict(_))
    }
}

/// Result alias for store operations.
pub type StoreResult<T> = Result<T, StoreError>;

/// A stored job plus bookkeeping the engine needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub spec: JobSpec,
    /// When the job was first pushed.
    pub first_seen: Timestamp,
    /// When schedule or timezone last changed (`first_seen` initially).
    pub schedule_changed: Timestamp,
}

/// The previous and new version of a changed job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobChange {
    pub old: JobSpec,
    pub new: JobSpec,
}

/// The result of an inventory push. Each list is sorted by job ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobDiff {
    pub added: Vec<JobSpec>,
    pub removed: Vec<JobSpec>,
    pub changed: Vec<JobChange>,
}

/// Control-plane persistence. Implementations must be safe for concurrent use.
///
/// Semantics every implementation must honour (see [`crate::storetest`]):
/// - `upsert_jobs_diff` replaces the full job set of one host and reports the diff.
///   A job ID owned by another host yields [`StoreError::Conflict`] and changes nothing.
/// - `put_run` upserts by run ID, but never regresses a finished run back to `started`
///   (agents may deliver events out of order after spooling). A run ID stored for another
///   host yields [`StoreError::Duplicate`] and changes nothing.
/// - A non-empty `ping` annotation is unique across jobs: `upsert_jobs_diff` refuses a token
///   another host's job (or another job of the same push) uses with [`StoreError::Duplicate`].
/// - At most one alert is open per job+kind; `open_alert` returns the existing one.
pub trait Store: Send + Sync {
    /// Legacy form of [`Store::upsert_jobs_diff`] stamped with the store's clock:
    /// returns (added, removed, changed-new-versions).
    fn upsert_jobs(
        &self,
        host: &str,
        jobs: &[JobSpec],
    ) -> StoreResult<(Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>)>;
    /// Every job, ordered by ID.
    fn jobs(&self) -> StoreResult<Vec<JobSpec>>;
    /// Upserts a run by ID (see [`merge_run`]). Runs need an ID and a job ID.
    fn put_run(&self, run: &Run) -> StoreResult<()>;
    /// Runs of a job, newest `started` first (ties by ID descending); `since` filters on
    /// `started >= since`; `limit == 0` means no limit.
    fn runs(&self, job_id: &str, since: Option<Timestamp>, limit: usize) -> StoreResult<Vec<Run>>;
    /// The job's newest run.
    fn last_run(&self, job_id: &str) -> StoreResult<Option<Run>>;
    /// Opens an alert; returns the existing open alert for job+kind and `true` if there is one.
    fn open_alert(&self, alert: &Alert) -> StoreResult<(Alert, bool)>;
    /// Resolves every open alert of a job.
    fn resolve_alerts(&self, job_id: &str, at: Timestamp) -> StoreResult<()>;
    /// All alerts, newest first.
    fn alerts(&self, open_only: bool) -> StoreResult<Vec<Alert>>;
    /// Appends a free-form audit entry.
    fn audit(&self, host: &str, at: Timestamp, msg: &str) -> StoreResult<()>;
    /// Releases resources; later calls fail.
    fn close(&self) -> StoreResult<()>;

    /// Replaces the job set of `host`, returning the diff with old versions of changed jobs.
    /// `at` is recorded as the jobs' first-seen / schedule-changed time.
    fn upsert_jobs_diff(&self, host: &str, jobs: &[JobSpec], at: Timestamp)
    -> StoreResult<JobDiff>;
    /// Every job with its bookkeeping timestamps, ordered by ID.
    fn job_records(&self) -> StoreResult<Vec<JobRecord>>;
    /// One job by ID.
    fn job(&self, id: &str) -> StoreResult<Option<JobRecord>>;
    /// The job whose `ping` annotation equals `token` (never matches ""). Several matches
    /// (a database from before tokens were unique) are [`StoreError::Duplicate`], never a guess.
    fn job_by_ping_token(&self, token: &str) -> StoreResult<Option<JobSpec>>;
    /// The most recent run of `job_id` still in status `started`.
    fn last_started_run(&self, job_id: &str) -> StoreResult<Option<Run>>;
    /// Up to `limit` durations of the latest succeeded runs, newest first.
    fn recent_durations(&self, job_id: &str, limit: usize) -> StoreResult<Vec<SignedDuration>>;
    /// Alerts of one job, newest first.
    fn job_alerts(&self, job_id: &str, open_only: bool) -> StoreResult<Vec<Alert>>;
    /// Resolves the open alert for job+kind, if any.
    fn resolve_alert_kind(&self, job_id: &str, kind: AlertKind, at: Timestamp) -> StoreResult<()>;
    /// Appends a structured audit entry (the store assigns the ID).
    fn add_audit(&self, entry: &AuditEntry) -> StoreResult<()>;
    /// Audit entries, newest first; `host == ""` means all hosts; `limit == 0` means no limit.
    fn audit_log(&self, host: &str, limit: usize) -> StoreResult<Vec<AuditEntry>>;
    /// Stores the SHA-256 hash of a host's bearer token.
    fn put_host_token(&self, host: &str, token_hash: &str, at: Timestamp) -> StoreResult<()>;
    /// Resolves a token hash to its host.
    fn host_by_token_hash(&self, token_hash: &str) -> StoreResult<Option<String>>;
    /// Deletes every token of `host`; returns how many there were.
    fn revoke_host_tokens(&self, host: &str) -> StoreResult<usize>;
    /// Deletes all but the newest `keep` runs of `job_id` (order of [`Store::runs`]);
    /// returns how many were deleted.
    fn trim_runs(&self, job_id: &str, keep: usize) -> StoreResult<usize>;
    /// Deletes runs that started before `before`, except the newest run of each job (the
    /// engine anchors the next expected fire time on it); returns how many were deleted.
    fn delete_runs_before(&self, before: Timestamp) -> StoreResult<usize>;
    /// How many distinct job IDs starting with `{host}:` have stored runs but are not in the
    /// inventory (runs reported by `tick exec`, or for jobs since removed).
    fn unregistered_run_jobs(&self, host: &str) -> StoreResult<usize>;
    /// How many runs are stored for job IDs starting with `{host}:` (a host's namespace;
    /// host names contain no `:`).
    fn host_run_count(&self, host: &str) -> StoreResult<usize>;
    /// Deletes the oldest runs (by `started`, ties by ID) of job IDs starting with `{host}:`
    /// until at most `keep` are left, but never a job's newest run (the engine anchors the
    /// next expected fire time on it), so more than `keep` may remain; returns how many were
    /// deleted. Other hosts' runs are untouched.
    fn trim_host_runs(&self, host: &str, keep: usize) -> StoreResult<usize>;
}

/// Whether a run already stored as `existing` may be replaced by `incoming`: only by the
/// same host.
pub fn check_run_owner(existing: &Run, incoming: &Run) -> StoreResult<()> {
    if existing.host != incoming.host {
        return Err(StoreError::Duplicate(format!(
            "run id {} was reported by another host",
            go_quote(&incoming.id)
        )));
    }
    Ok(())
}

/// The ping tokens of `jobs` must differ from each other; `taken(token, job_id)` says
/// whether a job of another host already uses one.
pub(crate) fn check_ping_tokens(
    jobs: &[JobSpec],
    mut taken: impl FnMut(&str) -> StoreResult<bool>,
) -> StoreResult<()> {
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for j in jobs {
        let Some(tok) = j
            .annotations
            .get(tick_api::annotations::PING)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        if let Some(other) = seen.insert(tok, &j.id) {
            return Err(StoreError::Duplicate(format!(
                "jobs {} and {} have the same ping token; each job needs its own",
                go_quote(other),
                go_quote(&j.id)
            )));
        }
        if taken(tok)? {
            return Err(StoreError::Duplicate(format!(
                "job {}: its ping token is already used by another job; generate a new one",
                go_quote(&j.id)
            )));
        }
    }
    Ok(())
}

/// Whether two specs differ in anything an operator cares about.
pub fn job_changed(a: &JobSpec, b: &JobSpec) -> bool {
    a.name != b.name
        || a.schedule != b.schedule
        || a.timezone != b.timezone
        || a.command != b.command
        || a.user != b.user
        || a.source != b.source
        || a.annotations != b.annotations
}

/// Whether the timing of a job changed.
pub fn schedule_changed(a: &JobSpec, b: &JobSpec) -> bool {
    a.schedule != b.schedule || a.timezone != b.timezone
}

/// The no-regression rule: a `started` event never overwrites a finished run.
pub fn merge_run(existing: &Run, incoming: &Run) -> Run {
    if incoming.status == RunStatus::Started && existing.status != RunStatus::Started {
        return existing.clone();
    }
    incoming.clone()
}

/// The inventory diff between `old` (the host's stored jobs) and the pushed set.
pub fn diff_jobs(old: &BTreeMap<String, JobSpec>, pushed: &[JobSpec]) -> JobDiff {
    let mut d = JobDiff::default();
    let mut seen = HashSet::with_capacity(pushed.len());
    for j in pushed {
        seen.insert(j.id.as_str());
        match old.get(&j.id) {
            None => d.added.push(j.clone()),
            Some(prev) if job_changed(prev, j) => d.changed.push(JobChange {
                old: prev.clone(),
                new: j.clone(),
            }),
            Some(_) => {}
        }
    }
    d.removed = old
        .iter()
        .filter(|(id, _)| !seen.contains(id.as_str()))
        .map(|(_, j)| j.clone())
        .collect();
    sort_specs(&mut d.added);
    sort_specs(&mut d.removed);
    d.changed.sort_by(|a, b| a.new.id.cmp(&b.new.id));
    d
}

/// Sorts job specs by ID.
pub fn sort_specs(s: &mut [JobSpec]) {
    s.sort_by(|a, b| a.id.cmp(&b.id));
}

/// Splits a diff into the legacy (added, removed, changed-new) triple.
pub(crate) fn legacy_triple(d: JobDiff) -> (Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>) {
    let changed = d.changed.into_iter().map(|c| c.new).collect();
    (d.added, d.removed, changed)
}

pub(crate) fn validate_run(r: &Run, who: &str) -> StoreResult<()> {
    if r.id.is_empty() || r.job_id.is_empty() {
        return Err(StoreError::Invalid(format!(
            "{who}: run needs id and job_id"
        )));
    }
    Ok(())
}
