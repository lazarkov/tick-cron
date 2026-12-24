//! In-memory [`Store`] for tests and ephemeral use.
use crate::duration::go_quote;
use crate::store::{
    JobDiff, JobRecord, Store, StoreError, StoreResult, check_ping_tokens, check_run_owner,
    diff_jobs, legacy_triple, schedule_changed, validate_run,
};
use crate::{Clock, system_clock};
use jiff::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, MutexGuard};
use tick_api::{Alert, AlertKind, AuditEntry, JobSpec, Run, RunStatus};

#[derive(Default)]
struct Inner {
    jobs: BTreeMap<String, JobRecord>,
    runs: HashMap<String, Run>,
    alerts: Vec<Alert>,
    audit: Vec<AuditEntry>,
    tokens: HashMap<String, String>, // hash -> host
    alert_seq: u64,
}

/// An in-memory [`Store`]. It is safe for concurrent use.
pub struct MemStore {
    now: Clock,
    inner: Mutex<Inner>,
}

impl Default for MemStore {
    fn default() -> Self {
        Self::new(None)
    }
}

impl MemStore {
    /// An empty store; `now` stamps [`Store::upsert_jobs`] (None = wall clock).
    pub fn new(now: Option<Clock>) -> Self {
        MemStore {
            now: now.unwrap_or_else(system_clock),
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Runs of `job_id`, newest `started` first (ties broken by ID descending).
fn sorted_runs<'a>(inner: &'a Inner, job_id: &str) -> Vec<&'a Run> {
    let mut out: Vec<&Run> = inner.runs.values().filter(|r| r.job_id == job_id).collect();
    out.sort_by(|a, b| b.started.cmp(&a.started).then_with(|| b.id.cmp(&a.id)));
    out
}

fn filter_alerts(inner: &Inner, job_id: &str, open_only: bool) -> Vec<Alert> {
    inner
        .alerts
        .iter()
        .rev()
        .filter(|a| job_id.is_empty() || a.job_id == job_id)
        .filter(|a| !open_only || a.resolved.is_none())
        .cloned()
        .collect()
}

impl Store for MemStore {
    fn upsert_jobs(
        &self,
        host: &str,
        jobs: &[JobSpec],
    ) -> StoreResult<(Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>)> {
        let at = (self.now)();
        self.upsert_jobs_diff(host, jobs, at).map(legacy_triple)
    }

    fn upsert_jobs_diff(
        &self,
        host: &str,
        jobs: &[JobSpec],
        at: Timestamp,
    ) -> StoreResult<JobDiff> {
        let mut inner = self.lock();
        let old: BTreeMap<String, JobSpec> = inner
            .jobs
            .iter()
            .filter(|(_, r)| r.spec.host == host)
            .map(|(id, r)| (id.clone(), r.spec.clone()))
            .collect();
        for j in jobs {
            if let Some(r) = inner.jobs.get(&j.id)
                && r.spec.host != host
            {
                return Err(StoreError::Conflict(format!(
                    "{} belongs to {}",
                    go_quote(&j.id),
                    go_quote(&r.spec.host)
                )));
            }
        }
        check_ping_tokens(jobs, |tok| {
            Ok(inner.jobs.values().any(|r| {
                r.spec.host != host
                    && r.spec.annotations.get("ping").map(String::as_str) == Some(tok)
            }))
        })?;
        let d = diff_jobs(&old, jobs);
        for j in &d.removed {
            inner.jobs.remove(&j.id);
        }
        for j in jobs {
            match inner.jobs.get_mut(&j.id) {
                Some(r) => {
                    if schedule_changed(&r.spec, j) {
                        r.schedule_changed = at;
                    }
                    r.spec = j.clone();
                }
                None => {
                    inner.jobs.insert(
                        j.id.clone(),
                        JobRecord {
                            spec: j.clone(),
                            first_seen: at,
                            schedule_changed: at,
                        },
                    );
                }
            }
        }
        Ok(d)
    }

    fn jobs(&self) -> StoreResult<Vec<JobSpec>> {
        Ok(self.job_records()?.into_iter().map(|r| r.spec).collect())
    }

    fn job_records(&self) -> StoreResult<Vec<JobRecord>> {
        Ok(self.lock().jobs.values().cloned().collect())
    }

    fn job(&self, id: &str) -> StoreResult<Option<JobRecord>> {
        Ok(self.lock().jobs.get(id).cloned())
    }

    fn job_by_ping_token(&self, token: &str) -> StoreResult<Option<JobSpec>> {
        if token.is_empty() {
            return Ok(None);
        }
        let inner = self.lock();
        let mut found = inner
            .jobs
            .values()
            .filter(|r| r.spec.annotations.get("ping").map(String::as_str) == Some(token));
        match (found.next(), found.next()) {
            (Some(_), Some(_)) => Err(ambiguous_ping()),
            (one, _) => Ok(one.map(|r| r.spec.clone())),
        }
    }

    fn put_run(&self, run: &Run) -> StoreResult<()> {
        validate_run(run, "controlplane")?;
        let mut inner = self.lock();
        let merged = match inner.runs.get(&run.id) {
            Some(ex) => {
                check_run_owner(ex, run)?;
                crate::store::merge_run(ex, run)
            }
            None => run.clone(),
        };
        inner.runs.insert(run.id.clone(), merged);
        Ok(())
    }

    fn runs(&self, job_id: &str, since: Option<Timestamp>, limit: usize) -> StoreResult<Vec<Run>> {
        let inner = self.lock();
        let it = sorted_runs(&inner, job_id)
            .into_iter()
            .filter(|r| since.is_none_or(|s| r.started >= s))
            .cloned();
        Ok(if limit > 0 {
            it.take(limit).collect()
        } else {
            it.collect()
        })
    }

    fn last_run(&self, job_id: &str) -> StoreResult<Option<Run>> {
        let inner = self.lock();
        Ok(sorted_runs(&inner, job_id).first().map(|r| (*r).clone()))
    }

    fn last_started_run(&self, job_id: &str) -> StoreResult<Option<Run>> {
        let inner = self.lock();
        Ok(sorted_runs(&inner, job_id)
            .into_iter()
            .find(|r| r.status == RunStatus::Started)
            .cloned())
    }

    fn recent_durations(&self, job_id: &str, limit: usize) -> StoreResult<Vec<SignedDuration>> {
        let inner = self.lock();
        Ok(sorted_runs(&inner, job_id)
            .into_iter()
            .filter(|r| r.status == RunStatus::Succeeded && r.started != Timestamp::UNIX_EPOCH)
            .filter_map(|r| r.finished.map(|f| f.duration_since(r.started)))
            .take(limit)
            .collect())
    }

    fn open_alert(&self, alert: &Alert) -> StoreResult<(Alert, bool)> {
        let mut inner = self.lock();
        if let Some(ex) = inner
            .alerts
            .iter()
            .find(|ex| ex.job_id == alert.job_id && ex.kind == alert.kind && ex.resolved.is_none())
        {
            return Ok((ex.clone(), true));
        }
        let mut a = alert.clone();
        if a.id.is_empty() {
            inner.alert_seq += 1;
            a.id = format!("al_{}", inner.alert_seq);
        }
        a.resolved = None;
        inner.alerts.push(a.clone());
        Ok((a, false))
    }

    fn resolve_alerts(&self, job_id: &str, at: Timestamp) -> StoreResult<()> {
        for a in self.lock().alerts.iter_mut() {
            if a.job_id == job_id && a.resolved.is_none() {
                a.resolved = Some(at);
            }
        }
        Ok(())
    }

    fn resolve_alert_kind(&self, job_id: &str, kind: AlertKind, at: Timestamp) -> StoreResult<()> {
        for a in self.lock().alerts.iter_mut() {
            if a.job_id == job_id && a.kind == kind && a.resolved.is_none() {
                a.resolved = Some(at);
            }
        }
        Ok(())
    }

    fn alerts(&self, open_only: bool) -> StoreResult<Vec<Alert>> {
        Ok(filter_alerts(&self.lock(), "", open_only))
    }

    fn job_alerts(&self, job_id: &str, open_only: bool) -> StoreResult<Vec<Alert>> {
        Ok(filter_alerts(&self.lock(), job_id, open_only))
    }

    fn audit(&self, host: &str, at: Timestamp, msg: &str) -> StoreResult<()> {
        self.add_audit(&AuditEntry {
            id: 0,
            host: host.into(),
            at,
            actor: String::new(),
            job_id: String::new(),
            action: String::new(),
            message: msg.into(),
        })
    }

    fn add_audit(&self, entry: &AuditEntry) -> StoreResult<()> {
        let mut inner = self.lock();
        let mut e = entry.clone();
        e.id = inner.audit.len() as i64 + 1;
        inner.audit.push(e);
        Ok(())
    }

    fn audit_log(&self, host: &str, limit: usize) -> StoreResult<Vec<AuditEntry>> {
        let inner = self.lock();
        let it = inner
            .audit
            .iter()
            .rev()
            .filter(|e| host.is_empty() || e.host == host)
            .cloned();
        Ok(if limit > 0 {
            it.take(limit).collect()
        } else {
            it.collect()
        })
    }

    fn put_host_token(&self, host: &str, token_hash: &str, _at: Timestamp) -> StoreResult<()> {
        self.lock().tokens.insert(token_hash.into(), host.into());
        Ok(())
    }

    fn host_by_token_hash(&self, token_hash: &str) -> StoreResult<Option<String>> {
        Ok(self.lock().tokens.get(token_hash).cloned())
    }

    fn revoke_host_tokens(&self, host: &str) -> StoreResult<usize> {
        let mut inner = self.lock();
        let before = inner.tokens.len();
        inner.tokens.retain(|_, h| h != host);
        Ok(before - inner.tokens.len())
    }

    fn trim_runs(&self, job_id: &str, keep: usize) -> StoreResult<usize> {
        let mut inner = self.lock();
        let drop: Vec<String> = sorted_runs(&inner, job_id)
            .into_iter()
            .skip(keep)
            .map(|r| r.id.clone())
            .collect();
        for id in &drop {
            inner.runs.remove(id);
        }
        Ok(drop.len())
    }

    fn delete_runs_before(&self, before: Timestamp) -> StoreResult<usize> {
        let mut inner = self.lock();
        let mut newest: HashMap<&str, &Run> = HashMap::new();
        for r in inner.runs.values() {
            let e = newest.entry(r.job_id.as_str()).or_insert(r);
            if (r.started, &r.id) > (e.started, &e.id) {
                *e = r;
            }
        }
        let drop: Vec<String> = inner
            .runs
            .values()
            .filter(|r| {
                r.started < before && newest.get(r.job_id.as_str()).map(|n| &n.id) != Some(&r.id)
            })
            .map(|r| r.id.clone())
            .collect();
        for id in &drop {
            inner.runs.remove(id);
        }
        Ok(drop.len())
    }

    fn unregistered_run_jobs(&self, host: &str) -> StoreResult<usize> {
        let inner = self.lock();
        let prefix = format!("{host}:");
        let ids: std::collections::HashSet<&str> = inner
            .runs
            .values()
            .map(|r| r.job_id.as_str())
            .filter(|id| id.starts_with(&prefix) && !inner.jobs.contains_key(*id))
            .collect();
        Ok(ids.len())
    }

    fn host_run_count(&self, host: &str) -> StoreResult<usize> {
        let prefix = format!("{host}:");
        let inner = self.lock();
        Ok(inner
            .runs
            .values()
            .filter(|r| r.job_id.starts_with(&prefix))
            .count())
    }

    fn trim_host_runs(&self, host: &str, keep: usize) -> StoreResult<usize> {
        let prefix = format!("{host}:");
        let mut inner = self.lock();
        let mine: Vec<&Run> = inner
            .runs
            .values()
            .filter(|r| r.job_id.starts_with(&prefix))
            .collect();
        let Some(excess) = mine.len().checked_sub(keep).filter(|n| *n > 0) else {
            return Ok(0);
        };
        let mut newest: HashMap<&str, &Run> = HashMap::new();
        for r in &mine {
            let e = newest.entry(r.job_id.as_str()).or_insert(r);
            if (r.started, &r.id) > (e.started, &e.id) {
                *e = r;
            }
        }
        let mut old: Vec<&Run> = mine
            .iter()
            .copied()
            .filter(|r| newest.get(r.job_id.as_str()).map(|n| &n.id) != Some(&r.id))
            .collect();
        old.sort_by(|a, b| (a.started, &a.id).cmp(&(b.started, &b.id)));
        let drop: Vec<String> = old.into_iter().take(excess).map(|r| r.id.clone()).collect();
        for id in &drop {
            inner.runs.remove(id);
        }
        Ok(drop.len())
    }

    fn close(&self) -> StoreResult<()> {
        Ok(())
    }
}

/// Several jobs share a ping token (stored before tokens had to be unique).
pub(crate) fn ambiguous_ping() -> StoreError {
    StoreError::Duplicate(
        "ping token is shared by several jobs; give each job its own token and push the inventory again".into(),
    )
}

#[cfg(test)]
mod tests {
    // Port of TestMemStoreConformance: the 12 conformance checks against the memory store.
    fn new_store() -> (Box<dyn crate::Store>, Box<dyn std::any::Any>) {
        (Box::new(super::MemStore::default()), Box::new(()))
    }
    crate::store_conformance!(new_store);
}
