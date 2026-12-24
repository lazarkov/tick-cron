//! The expected-schedule engine: it opens, dedupes and resolves alerts.
//!
//! [`Engine::evaluate`] handles time-driven alerts (missed, too_long); [`Engine::observe_run`]
//! handles event-driven ones (failed) and resolutions. It holds no timers; the caller drives it.
use crate::duration::{format_go_duration, parse_duration, round_go_duration};
use crate::notify::{Event, NopNotifier, Notification, Notifier};
use crate::schedule::{NextFire, ScheduleError};
use crate::store::{JobRecord, Store, StoreError};
use crate::{Clock, rfc3339, status_str, system_clock};
use jiff::{SignedDuration, Timestamp};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tick_api::{Alert, AlertKind, JobSpec, Run, RunStatus, annotations};
use tokio_util::sync::CancellationToken;

/// Default missed-run grace period.
pub const DEFAULT_GRACE: SignedDuration = SignedDuration::from_secs(5 * 60);
/// Succeeded runs considered for the p95 duration.
pub const DEFAULT_P95_WINDOW: usize = 20;
/// Fewer succeeded runs than this: no p95-based too_long alerts.
pub const DEFAULT_MIN_SAMPLES: usize = 5;
/// too_long when running beyond `LONG_RUN_FACTOR` × p95.
pub const LONG_RUN_FACTOR: i32 = 3;

/// An engine failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Schedule(#[from] ScheduleError),
    /// Evaluation was cancelled.
    #[error("context canceled")]
    Cancelled,
    /// Per-job failures of one evaluation, joined.
    #[error("{}", .0.join("\n"))]
    Jobs(Vec<String>),
}

/// Configures an [`Engine`]. `store` and `scheduler` are required; zero values take defaults.
#[derive(Clone)]
pub struct EngineConfig {
    pub store: Arc<dyn Store>,
    pub scheduler: Arc<dyn NextFire>,
    /// None: alerts are stored but not sent.
    pub notifier: Option<Arc<dyn Notifier>>,
    /// None: wall clock (used for ingest-time decisions only).
    pub clock: Option<Clock>,
    /// Zero: [`DEFAULT_GRACE`].
    pub grace: SignedDuration,
    /// Zero: [`DEFAULT_P95_WINDOW`].
    pub p95_window: usize,
    /// Minimum succeeded runs before p95-based too_long alerts apply. Zero: [`DEFAULT_MIN_SAMPLES`].
    pub min_samples: usize,
}

impl EngineConfig {
    /// A config with defaults for everything but the store and scheduler.
    pub fn new(store: Arc<dyn Store>, scheduler: Arc<dyn NextFire>) -> Self {
        EngineConfig {
            store,
            scheduler,
            notifier: None,
            clock: None,
            grace: SignedDuration::ZERO,
            p95_window: 0,
            min_samples: 0,
        }
    }
}

/// The expected-schedule engine.
pub struct Engine {
    store: Arc<dyn Store>,
    scheduler: Arc<dyn NextFire>,
    notifier: Arc<dyn Notifier>,
    clock: Clock,
    grace: SignedDuration,
    p95_window: usize,
    min_samples: usize,
    bad_sched: Mutex<HashMap<String, String>>, // job ID -> schedule already logged as bad
}

/// The instant a run "answers" a fire time: its scheduled time if known, else its start.
pub fn run_anchor(r: &Run) -> Timestamp {
    r.scheduled.unwrap_or(r.started)
}

impl Engine {
    /// An engine with defaults applied.
    pub fn new(cfg: EngineConfig) -> Self {
        let pos = |d: SignedDuration, def| if d.is_positive() { d } else { def };
        let nz = |n: usize, def| if n == 0 { def } else { n };
        Engine {
            store: cfg.store,
            scheduler: cfg.scheduler,
            notifier: cfg.notifier.unwrap_or_else(|| Arc::new(NopNotifier)),
            clock: cfg.clock.unwrap_or_else(system_clock),
            grace: pos(cfg.grace, DEFAULT_GRACE),
            p95_window: nz(cfg.p95_window, DEFAULT_P95_WINDOW),
            min_samples: nz(cfg.min_samples, DEFAULT_MIN_SAMPLES),
            bad_sched: Mutex::new(HashMap::new()),
        }
    }

    /// The engine clock's time.
    pub fn now(&self) -> Timestamp {
        (self.clock)()
    }

    /// The next fire time the engine is waiting for: the first fire after the later of the
    /// job's last run and its last schedule change. It may be in the past. `None`: no
    /// periodic fire time.
    pub fn next_expected(&self, rec: &JobRecord) -> Result<Option<Timestamp>, EngineError> {
        let mut baseline = rec.schedule_changed;
        if let Some(last) = self.store.last_run(&rec.spec.id)? {
            baseline = baseline.max(run_anchor(&last));
        }
        Ok(self
            .scheduler
            .next(&rec.spec.schedule, &rec.spec.timezone, baseline)?)
    }

    /// The missed-run grace period for a job (annotation `late=`, else the default).
    pub fn grace(&self, j: &JobSpec) -> SignedDuration {
        annotation_duration(j, annotations::LATE).unwrap_or(self.grace)
    }

    /// Checks every job at `now` and opens missed / too_long alerts. Safe to call repeatedly;
    /// alerts are deduped per job+kind.
    pub async fn evaluate(
        &self,
        now: Timestamp,
        cancel: &CancellationToken,
    ) -> Result<(), EngineError> {
        let recs = self.store.job_records()?;
        let mut errs = Vec::new();
        for rec in &recs {
            if cancel.is_cancelled() {
                return Err(EngineError::Cancelled);
            }
            if let Err(e) = self.check_missed(rec, now).await {
                errs.push(format!(
                    "job {}: missed: {e}",
                    crate::log_safe(&rec.spec.id)
                ));
            }
            if let Err(e) = self.check_too_long(rec, now).await {
                errs.push(format!(
                    "job {}: too_long: {e}",
                    crate::log_safe(&rec.spec.id)
                ));
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(EngineError::Jobs(errs))
        }
    }

    async fn check_missed(&self, rec: &JobRecord, now: Timestamp) -> Result<(), EngineError> {
        let j = &rec.spec;
        if j.schedule.is_empty() {
            return Ok(());
        }
        let expected = match self.next_expected(rec) {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(()),
            Err(EngineError::Schedule(e)) => {
                // A bad schedule is the agent's diagnostic to report, not an engine failure.
                self.log_bad_schedule(j, &e);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let grace = self.grace(j);
        if now <= expected.saturating_add(grace).unwrap_or(Timestamp::MAX) {
            return Ok(());
        }
        let mut msg = format!(
            "no run started for the fire time {} (grace {})",
            rfc3339(expected),
            format_go_duration(grace)
        );
        match self.store.last_run(&j.id) {
            Ok(Some(last)) => msg.push_str(&format!(
                "; last run {} at {}",
                status_str(last.status),
                rfc3339(run_anchor(&last))
            )),
            _ => msg.push_str("; never seen running"),
        }
        self.open(j, AlertKind::Missed, now, msg).await
    }

    fn log_bad_schedule(&self, j: &JobSpec, err: &ScheduleError) {
        let mut bad = self.bad_sched.lock().unwrap_or_else(|e| e.into_inner());
        if bad.get(&j.id) == Some(&j.schedule) {
            return;
        }
        bad.insert(j.id.clone(), j.schedule.clone());
        tracing::warn!(job = %crate::log_safe(&j.id), schedule = %crate::log_safe(&j.schedule), tz = %crate::log_safe(&j.timezone), err = %err,
            "cannot compute next fire time; missed-run detection disabled for job");
    }

    /// How long a run of `j` may take before it is too_long, with a description, if a
    /// threshold applies (`timeout=` annotation, else `LONG_RUN_FACTOR` × p95 of recent successes).
    pub fn long_run_threshold(
        &self,
        j: &JobSpec,
    ) -> Result<Option<(SignedDuration, String)>, EngineError> {
        if let Some(d) = annotation_duration(j, annotations::TIMEOUT) {
            return Ok(Some((d, format!("timeout={}", format_go_duration(d)))));
        }
        let ds = self.store.recent_durations(&j.id, self.p95_window)?;
        if ds.len() < self.min_samples {
            return Ok(None);
        }
        let p = p95(&ds);
        Ok(Some((
            p * LONG_RUN_FACTOR,
            format!("{LONG_RUN_FACTOR}× p95 {}", format_go_duration(p)),
        )))
    }

    async fn check_too_long(&self, rec: &JobRecord, now: Timestamp) -> Result<(), EngineError> {
        let j = &rec.spec;
        let Some(last) = self.store.last_run(&j.id)? else {
            return Ok(());
        };
        if last.status != RunStatus::Started || last.started == Timestamp::UNIX_EPOCH {
            return Ok(());
        }
        let Some((limit, why)) = self.long_run_threshold(j)? else {
            return Ok(());
        };
        let elapsed = now.duration_since(last.started);
        if elapsed <= limit {
            return Ok(());
        }
        let msg = format!(
            "run {} still running after {} (limit {why})",
            last.id,
            format_go_duration(round_go_duration(elapsed, SignedDuration::from_secs(1)))
        );
        self.open(j, AlertKind::TooLong, now, msg).await
    }

    /// Reacts to an ingested run (call after `Store::put_run`): failures open a failed alert,
    /// success resolves all open alerts of the job, and a shadow-mode observation resolves a
    /// missed alert. Events older than the job's latest run only update history.
    pub async fn observe_run(&self, r: &Run) -> Result<(), EngineError> {
        if let Some(last) = self.store.last_run(&r.job_id)?
            && last.id != r.id
            && last.started > r.started
        {
            return Ok(()); // stale (e.g. drained from an agent spool): a newer run already decided state
        }
        let job = self.job_or_stub(r);
        let at = r.finished.unwrap_or_else(|| self.now());
        if matches!(r.status, RunStatus::Failed | RunStatus::TimedOut)
            || !failed_assertions(r).is_empty()
        {
            return self
                .open(&job, AlertKind::Failed, at, failure_message(r))
                .await;
        }
        match r.status {
            RunStatus::Succeeded => self.resolve(&job, None, at).await,
            RunStatus::Observed => self.resolve(&job, Some(AlertKind::Missed), at).await,
            _ => Ok(()),
        }
    }

    /// Resolves the open alerts of a job that left the inventory.
    pub async fn job_removed(&self, j: &JobSpec, at: Timestamp) -> Result<(), EngineError> {
        self.resolve(j, None, at).await
    }

    /// Resolves a missed alert computed from a schedule that no longer applies.
    pub async fn schedule_changed(&self, j: &JobSpec, at: Timestamp) -> Result<(), EngineError> {
        self.resolve(j, Some(AlertKind::Missed), at).await
    }

    fn job_or_stub(&self, r: &Run) -> JobSpec {
        match self.store.job(&r.job_id) {
            Ok(Some(rec)) => rec.spec,
            _ => JobSpec {
                id: r.job_id.clone(),
                host: r.host.clone(),
                name: r.job_id.clone(),
                ..Default::default()
            },
        }
    }

    async fn open(
        &self,
        j: &JobSpec,
        kind: AlertKind,
        at: Timestamp,
        msg: String,
    ) -> Result<(), EngineError> {
        let want = Alert {
            id: String::new(),
            job_id: j.id.clone(),
            kind,
            opened: at,
            resolved: None,
            message: msg,
        };
        let (alert, existed) = self.store.open_alert(&want)?;
        if existed {
            return Ok(());
        }
        tracing::info!(job = %crate::log_safe(&j.id), kind = crate::kind_str(kind), msg = %crate::log_safe(&alert.message), "alert opened");
        self.notify(Notification {
            event: Event::Opened,
            alert,
            job: j.clone(),
        })
        .await;
        Ok(())
    }

    /// Resolves open alerts of `j` (all kinds if `kind` is None) and notifies each resolution.
    async fn resolve(
        &self,
        j: &JobSpec,
        kind: Option<AlertKind>,
        at: Timestamp,
    ) -> Result<(), EngineError> {
        let hit: Vec<Alert> = self
            .store
            .job_alerts(&j.id, true)?
            .into_iter()
            .filter(|a| kind.is_none_or(|k| a.kind == k))
            .collect();
        if hit.is_empty() {
            return Ok(());
        }
        match kind {
            None => self.store.resolve_alerts(&j.id, at)?,
            Some(k) => self.store.resolve_alert_kind(&j.id, k, at)?,
        }
        for mut a in hit {
            a.resolved = Some(at);
            tracing::info!(job = %crate::log_safe(&j.id), kind = crate::kind_str(a.kind), "alert resolved");
            self.notify(Notification {
                event: Event::Resolved,
                alert: a,
                job: j.clone(),
            })
            .await;
        }
        Ok(())
    }

    async fn notify(&self, n: Notification) {
        if let Err(e) = self.notifier.notify(&n).await {
            tracing::error!(job = %crate::log_safe(&n.job.id), kind = crate::kind_str(n.alert.kind), event = ?n.event, err = %e,
                "alert notification failed");
        }
    }
}

fn failed_assertions(r: &Run) -> String {
    r.assertions
        .iter()
        .filter(|a| !a.ok)
        .map(|a| {
            if a.detail.is_empty() {
                a.key.clone()
            } else {
                format!("{}: {}", a.key, a.detail)
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn failure_message(r: &Run) -> String {
    let mut parts = Vec::new();
    match r.status {
        RunStatus::TimedOut => parts.push("timed out".to_string()),
        RunStatus::Failed => parts.push(format!("failed with exit code {}", r.exit_code)),
        _ => {}
    }
    if !r.reason.is_empty() {
        parts.push(r.reason.clone());
    }
    let fa = failed_assertions(r);
    if !fa.is_empty() {
        parts.push(format!("assertions failed: {fa}"));
    }
    if r.attempt > 1 {
        parts.push(format!("attempt {}", r.attempt));
    }
    format!("run {} {}", r.id, parts.join("; "))
}

/// The 95th percentile (nearest-rank) of `ds`. `ds` must be non-empty.
pub fn p95(ds: &[SignedDuration]) -> SignedDuration {
    let mut s = ds.to_vec();
    s.sort();
    let rank = ((0.95 * s.len() as f64).ceil() as usize).saturating_sub(1);
    s[rank]
}

/// A positive duration annotation (Go syntax plus a `d` day suffix), if present and valid.
fn annotation_duration(j: &JobSpec, key: &str) -> Option<SignedDuration> {
    parse_duration(j.annotations.get(key)?)
        .ok()
        .filter(|d| d.is_positive())
}

#[cfg(test)]
#[path = "engine_tests.rs"]
pub(crate) mod tests;
