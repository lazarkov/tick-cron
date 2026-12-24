//! The suite tests the stores; this tests the suite. Each mutant is the in-memory store with
//! one deliberate bug, and the named check must catch it. Port of storetest/mutants_test.go.
use super::{CASES, check};
use crate::memstore::MemStore;
use crate::store::{JobChange, JobDiff, JobRecord, Store, StoreError, StoreResult};
use jiff::{SignedDuration, Timestamp};
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use tick_api::{Alert, AlertKind, AuditEntry, JobSpec, Run};

type F<A, R> = Option<Box<dyn Fn(&MemStore, A) -> R + Send + Sync>>;
type Triple = (Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>);

/// Overrides single methods of a MemStore.
#[derive(Default)]
struct Mutant {
    m: MemStore,
    upsert: F<(String, Vec<JobSpec>, Timestamp), StoreResult<JobDiff>>,
    upsert_legacy: F<(String, Vec<JobSpec>), StoreResult<Triple>>,
    records: F<(), StoreResult<Vec<JobRecord>>>,
    put_run: F<Run, StoreResult<()>>,
    runs: F<(String, Option<Timestamp>, usize), StoreResult<Vec<Run>>>,
    by_ping: F<String, StoreResult<Option<JobSpec>>>,
    durations: F<(String, usize), StoreResult<Vec<SignedDuration>>>,
    open_alert: F<Alert, StoreResult<(Alert, bool)>>,
    audit_log: F<(String, usize), StoreResult<Vec<AuditEntry>>>,
    by_token: F<String, StoreResult<Option<String>>>,
    resolve_kind: F<(String, AlertKind, Timestamp), StoreResult<()>>,
    last_run: F<String, StoreResult<Option<Run>>>,
    revoke: F<String, StoreResult<usize>>,
    trim: F<(String, usize), StoreResult<usize>>,
    unregistered: F<String, StoreResult<usize>>,
    host_count: F<String, StoreResult<usize>>,
    trim_host: F<(String, usize), StoreResult<usize>>,
}

impl Store for Mutant {
    fn upsert_jobs(&self, h: &str, js: &[JobSpec]) -> StoreResult<Triple> {
        match &self.upsert_legacy {
            Some(f) => f(&self.m, (h.into(), js.to_vec())),
            None => self.m.upsert_jobs(h, js),
        }
    }
    fn jobs(&self) -> StoreResult<Vec<JobSpec>> {
        self.m.jobs()
    }
    fn put_run(&self, r: &Run) -> StoreResult<()> {
        match &self.put_run {
            Some(f) => f(&self.m, r.clone()),
            None => self.m.put_run(r),
        }
    }
    fn runs(&self, j: &str, since: Option<Timestamp>, limit: usize) -> StoreResult<Vec<Run>> {
        match &self.runs {
            Some(f) => f(&self.m, (j.into(), since, limit)),
            None => self.m.runs(j, since, limit),
        }
    }
    fn last_run(&self, j: &str) -> StoreResult<Option<Run>> {
        match &self.last_run {
            Some(f) => f(&self.m, j.into()),
            None => self.m.last_run(j),
        }
    }
    fn open_alert(&self, a: &Alert) -> StoreResult<(Alert, bool)> {
        match &self.open_alert {
            Some(f) => f(&self.m, a.clone()),
            None => self.m.open_alert(a),
        }
    }
    fn resolve_alerts(&self, j: &str, at: Timestamp) -> StoreResult<()> {
        self.m.resolve_alerts(j, at)
    }
    fn alerts(&self, open_only: bool) -> StoreResult<Vec<Alert>> {
        self.m.alerts(open_only)
    }
    fn audit(&self, h: &str, at: Timestamp, msg: &str) -> StoreResult<()> {
        self.m.audit(h, at, msg)
    }
    fn close(&self) -> StoreResult<()> {
        self.m.close()
    }
    fn upsert_jobs_diff(&self, h: &str, js: &[JobSpec], at: Timestamp) -> StoreResult<JobDiff> {
        match &self.upsert {
            Some(f) => f(&self.m, (h.into(), js.to_vec(), at)),
            None => self.m.upsert_jobs_diff(h, js, at),
        }
    }
    fn job_records(&self) -> StoreResult<Vec<JobRecord>> {
        match &self.records {
            Some(f) => f(&self.m, ()),
            None => self.m.job_records(),
        }
    }
    fn job(&self, id: &str) -> StoreResult<Option<JobRecord>> {
        self.m.job(id)
    }
    fn job_by_ping_token(&self, t: &str) -> StoreResult<Option<JobSpec>> {
        match &self.by_ping {
            Some(f) => f(&self.m, t.into()),
            None => self.m.job_by_ping_token(t),
        }
    }
    fn last_started_run(&self, j: &str) -> StoreResult<Option<Run>> {
        self.m.last_started_run(j)
    }
    fn recent_durations(&self, j: &str, n: usize) -> StoreResult<Vec<SignedDuration>> {
        match &self.durations {
            Some(f) => f(&self.m, (j.into(), n)),
            None => self.m.recent_durations(j, n),
        }
    }
    fn job_alerts(&self, j: &str, open_only: bool) -> StoreResult<Vec<Alert>> {
        self.m.job_alerts(j, open_only)
    }
    fn resolve_alert_kind(&self, j: &str, k: AlertKind, at: Timestamp) -> StoreResult<()> {
        match &self.resolve_kind {
            Some(f) => f(&self.m, (j.into(), k, at)),
            None => self.m.resolve_alert_kind(j, k, at),
        }
    }
    fn add_audit(&self, e: &AuditEntry) -> StoreResult<()> {
        self.m.add_audit(e)
    }
    fn audit_log(&self, h: &str, n: usize) -> StoreResult<Vec<AuditEntry>> {
        match &self.audit_log {
            Some(f) => f(&self.m, (h.into(), n)),
            None => self.m.audit_log(h, n),
        }
    }
    fn put_host_token(&self, h: &str, hash: &str, at: Timestamp) -> StoreResult<()> {
        self.m.put_host_token(h, hash, at)
    }
    fn host_by_token_hash(&self, hash: &str) -> StoreResult<Option<String>> {
        match &self.by_token {
            Some(f) => f(&self.m, hash.into()),
            None => self.m.host_by_token_hash(hash),
        }
    }
    fn revoke_host_tokens(&self, h: &str) -> StoreResult<usize> {
        match &self.revoke {
            Some(f) => f(&self.m, h.into()),
            None => self.m.revoke_host_tokens(h),
        }
    }
    fn trim_runs(&self, j: &str, keep: usize) -> StoreResult<usize> {
        match &self.trim {
            Some(f) => f(&self.m, (j.into(), keep)),
            None => self.m.trim_runs(j, keep),
        }
    }
    fn delete_runs_before(&self, before: Timestamp) -> StoreResult<usize> {
        self.m.delete_runs_before(before)
    }
    fn unregistered_run_jobs(&self, h: &str) -> StoreResult<usize> {
        match &self.unregistered {
            Some(f) => f(&self.m, h.into()),
            None => self.m.unregistered_run_jobs(h),
        }
    }
    fn host_run_count(&self, h: &str) -> StoreResult<usize> {
        match &self.host_count {
            Some(f) => f(&self.m, h.into()),
            None => self.m.host_run_count(h),
        }
    }
    fn trim_host_runs(&self, h: &str, keep: usize) -> StoreResult<usize> {
        match &self.trim_host {
            Some(f) => f(&self.m, (h.into(), keep)),
            None => self.m.trim_host_runs(h, keep),
        }
    }
}

/// Deletes the host's oldest runs one at a time until `keep` are left, newest runs included
/// (the jobs must be in the inventory).
fn trim_host_ignoring_newest(m: &MemStore, h: &str, keep: usize) -> StoreResult<usize> {
    let prefix = format!("{h}:");
    let jobs: Vec<String> = m
        .jobs()?
        .into_iter()
        .map(|j| j.id)
        .filter(|id| id.starts_with(&prefix))
        .collect();
    let mut deleted = 0;
    while m.host_run_count(h)? > keep {
        let mut oldest: Option<(Run, usize)> = None;
        for j in &jobs {
            let runs = m.runs(j, None, 0)?;
            if let Some(last) = runs.last()
                && oldest
                    .as_ref()
                    .is_none_or(|(o, _)| (last.started, &last.id) < (o.started, &o.id))
            {
                oldest = Some((last.clone(), runs.len()));
            }
        }
        let Some((r, n)) = oldest else { break };
        deleted += m.trim_runs(&r.job_id, n - 1)?;
    }
    Ok(deleted)
}

/// Whether check `name` fails (panics) against `s`.
fn fails(name: &str, s: &dyn Store) -> bool {
    catch_unwind(AssertUnwindSafe(|| check(name, s))).is_err()
}

#[test]
fn suite_catches_broken_stores() {
    let broken = || StoreError::Backend("broken".into());
    let mutants: Vec<(&str, &str, Mutant)> = vec![
        (
            "UpsertDiff",
            "reports no diff",
            Mutant {
                upsert: Some(Box::new(|m, (h, js, at)| {
                    m.upsert_jobs_diff(&h, &js, at).map(|_| JobDiff::default())
                })),
                ..Default::default()
            },
        ),
        (
            "UpsertDiff",
            "fails",
            Mutant {
                upsert: Some(Box::new(move |_, _| Err(broken()))),
                ..Default::default()
            },
        ),
        (
            "UpsertConflict",
            "lets a host take over another's job",
            Mutant {
                upsert: Some(Box::new(|m, (h, js, at)| {
                    match m.upsert_jobs_diff(&h, &js, at) {
                        Err(StoreError::Conflict(_)) => Ok(JobDiff::default()),
                        other => other,
                    }
                })),
                ..Default::default()
            },
        ),
        (
            "ScheduleChangedTimestamp",
            "never updates ScheduleChanged",
            Mutant {
                records: Some(Box::new(|m, ()| {
                    m.job_records().map(|rs| {
                        rs.into_iter()
                            .map(|mut r| {
                                r.schedule_changed = Timestamp::UNIX_EPOCH;
                                r
                            })
                            .collect()
                    })
                })),
                ..Default::default()
            },
        ),
        (
            "LegacyUpsertJobs",
            "reports nothing added",
            Mutant {
                upsert_legacy: Some(Box::new(|m, (h, js)| {
                    m.upsert_jobs(&h, &js).map(|_| Default::default())
                })),
                ..Default::default()
            },
        ),
        (
            "PingToken",
            "never finds a ping token",
            Mutant {
                by_ping: Some(Box::new(|_, _| Ok(None))),
                ..Default::default()
            },
        ),
        (
            "RunsOrderingAndLimits",
            "ignores the limit",
            Mutant {
                runs: Some(Box::new(|m, (j, since, _)| m.runs(&j, since, 0))),
                ..Default::default()
            },
        ),
        ("RunNoRegression", "ignores updates to a known run ID", {
            let seen = Mutex::new(HashSet::new());
            Mutant {
                put_run: Some(Box::new(move |m, r| {
                    if !seen.lock().unwrap().insert(r.id.clone()) {
                        return Ok(());
                    }
                    m.put_run(&r)
                })),
                ..Default::default()
            }
        }),
        (
            "RunValidation",
            "accepts runs without IDs",
            Mutant {
                put_run: Some(Box::new(|_, _| Ok(()))),
                ..Default::default()
            },
        ),
        (
            "Durations",
            "returns no durations",
            Mutant {
                durations: Some(Box::new(|_, _| Ok(vec![]))),
                ..Default::default()
            },
        ),
        ("AlertDedupeResolve", "never dedupes", {
            let n = Mutex::new(0);
            Mutant {
                open_alert: Some(Box::new(move |_, mut a| {
                    let mut n = n.lock().unwrap();
                    *n += 1;
                    a.id = format!("a{n}");
                    Ok((a, false))
                })),
                ..Default::default()
            }
        }),
        (
            "AlertDedupeResolve",
            "cannot resolve one kind",
            Mutant {
                resolve_kind: Some(Box::new(|_, _| Ok(()))),
                ..Default::default()
            },
        ),
        (
            "RunsOrderingAndLimits",
            "ignores since",
            Mutant {
                runs: Some(Box::new(|m, (j, _, limit)| m.runs(&j, None, limit))),
                ..Default::default()
            },
        ),
        (
            "RunsOrderingAndLimits",
            "LastRun returns the oldest run",
            Mutant {
                last_run: Some(Box::new(|m, j| Ok(m.runs(&j, None, 0)?.pop()))),
                ..Default::default()
            },
        ),
        (
            "PingToken",
            "matches the empty token",
            Mutant {
                by_ping: Some(Box::new(|m, tok| {
                    if tok.is_empty() {
                        return Ok(Some(JobSpec {
                            id: "x".into(),
                            ..Default::default()
                        }));
                    }
                    m.job_by_ping_token(&tok)
                })),
                ..Default::default()
            },
        ),
        (
            "UpsertDiff",
            "reports unchanged jobs as changed",
            Mutant {
                upsert: Some(Box::new(|m, (h, js, at)| {
                    let mut d = m.upsert_jobs_diff(&h, &js, at)?;
                    if d.added.is_empty() && !js.is_empty() {
                        d.changed.push(JobChange {
                            old: js[0].clone(),
                            new: js[0].clone(),
                        });
                    }
                    Ok(d)
                })),
                ..Default::default()
            },
        ),
        (
            "Audit",
            "loses the audit log",
            Mutant {
                audit_log: Some(Box::new(|_, _| Ok(vec![]))),
                ..Default::default()
            },
        ),
        (
            "HostTokens",
            "rejects every token",
            Mutant {
                by_token: Some(Box::new(|_, _| Ok(None))),
                ..Default::default()
            },
        ),
        (
            "HostTokens",
            "never revokes",
            Mutant {
                revoke: Some(Box::new(|_, _| Ok(0))),
                ..Default::default()
            },
        ),
        (
            "RunOwner",
            "lets another host's run through silently",
            Mutant {
                put_run: Some(Box::new(|m, r| match m.put_run(&r) {
                    Err(StoreError::Duplicate(_)) => Ok(()),
                    other => other,
                })),
                ..Default::default()
            },
        ),
        (
            "PingTokenUnique",
            "accepts a taken ping token",
            Mutant {
                upsert: Some(Box::new(|m, (h, js, at)| {
                    match m.upsert_jobs_diff(&h, &js, at) {
                        Err(StoreError::Duplicate(_)) => Ok(JobDiff::default()),
                        other => other,
                    }
                })),
                ..Default::default()
            },
        ),
        (
            "RunRetention",
            "never trims",
            Mutant {
                trim: Some(Box::new(|_, _| Ok(0))),
                ..Default::default()
            },
        ),
        (
            "UnregisteredRunJobs",
            "counts nothing",
            Mutant {
                unregistered: Some(Box::new(|_, _| Ok(0))),
                ..Default::default()
            },
        ),
        (
            "HostRunCap",
            "never trims a host",
            Mutant {
                trim_host: Some(Box::new(|_, _| Ok(0))),
                ..Default::default()
            },
        ),
        (
            "HostRunCap",
            "deletes a job's newest run",
            Mutant {
                trim_host: Some(Box::new(|m, (h, keep)| {
                    trim_host_ignoring_newest(m, &h, keep)
                })),
                ..Default::default()
            },
        ),
        (
            "HostRunCap",
            "trims the other hosts too",
            Mutant {
                trim_host: Some(Box::new(|m, (h, keep)| {
                    let mut n = m.trim_host_runs(&h, keep)?;
                    for other in ["h1", "h10", "h2"] {
                        if other != h {
                            n += m.trim_host_runs(other, keep)?;
                        }
                    }
                    Ok(n)
                })),
                ..Default::default()
            },
        ),
        (
            "HostRunCap",
            "counts a host by a prefix without ':'",
            Mutant {
                host_count: Some(Box::new(|m, h| {
                    Ok(m.host_run_count(&h)? + m.host_run_count(&format!("{h}0"))?)
                })),
                ..Default::default()
            },
        ),
    ];
    let mut escaped = Vec::new();
    for (name, bug, m) in &mutants {
        if !fails(name, m) {
            escaped.push(format!("check {name} passed a store that {bug}"));
        }
    }
    // And the unmodified store passes every check.
    for (name, _) in CASES {
        if fails(name, &MemStore::default()) {
            escaped.push(format!("check {name} fails on MemStore"));
        }
    }
    assert!(escaped.is_empty(), "{}", escaped.join("\n"));
}

#[test]
#[should_panic(expected = "no check Nope")]
fn unknown_check_panics() {
    check("Nope", &MemStore::default());
}

#[test]
fn run_all_on_memstore() {
    super::run_all(&|| Box::new(MemStore::default()));
}
