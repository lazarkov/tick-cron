//! The SQLite implementation of [`Store`] (rusqlite, bundled SQLite). The schema is the Go
//! implementation's, so a database written by the Go tickd opens unchanged.
use crate::duration::go_quote;
use crate::store::{
    JobDiff, JobRecord, Store, StoreError, StoreResult, check_ping_tokens, check_run_owner,
    diff_jobs, legacy_triple, merge_run, schedule_changed, validate_run,
};
use crate::{Clock, system_clock};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tick_api::{Alert, AlertKind, AuditEntry, JobSpec, Run, RunStatus};

/// Migrations, applied in order; index+1 is the schema version. Never edit a shipped entry.
pub const MIGRATIONS: &[&str] = &[
    // 1: initial schema
    "CREATE TABLE jobs (
        id                  TEXT PRIMARY KEY,
        host                TEXT NOT NULL,
        name                TEXT NOT NULL DEFAULT '',
        schedule            TEXT NOT NULL DEFAULT '',
        timezone            TEXT NOT NULL DEFAULT '',
        command             TEXT NOT NULL DEFAULT '',
        user                TEXT NOT NULL DEFAULT '',
        source              TEXT NOT NULL DEFAULT '',
        annotations         TEXT NOT NULL DEFAULT '{}',
        ping_token          TEXT NOT NULL DEFAULT '',
        first_seen          INTEGER NOT NULL,
        schedule_changed_at INTEGER NOT NULL
    );
    CREATE INDEX jobs_host ON jobs(host);
    CREATE INDEX jobs_ping ON jobs(ping_token) WHERE ping_token <> '';

    CREATE TABLE runs (
        id          TEXT PRIMARY KEY,
        job_id      TEXT NOT NULL,
        host        TEXT NOT NULL DEFAULT '',
        scheduled   INTEGER NOT NULL DEFAULT 0,
        started     INTEGER NOT NULL DEFAULT 0,
        finished    INTEGER NOT NULL DEFAULT 0,
        status      TEXT NOT NULL,
        exit_code   INTEGER NOT NULL DEFAULT 0,
        attempt     INTEGER NOT NULL DEFAULT 0,
        reason      TEXT NOT NULL DEFAULT '',
        stdout_tail TEXT NOT NULL DEFAULT '',
        stderr_tail TEXT NOT NULL DEFAULT '',
        assertions  TEXT NOT NULL DEFAULT '[]'
    );
    CREATE INDEX runs_job_started ON runs(job_id, started DESC, id DESC);

    CREATE TABLE alerts (
        seq      INTEGER PRIMARY KEY AUTOINCREMENT,
        id       TEXT NOT NULL UNIQUE,
        job_id   TEXT NOT NULL,
        kind     TEXT NOT NULL,
        opened   INTEGER NOT NULL,
        resolved INTEGER NOT NULL DEFAULT 0,
        message  TEXT NOT NULL DEFAULT ''
    );
    CREATE UNIQUE INDEX alerts_open_dedupe ON alerts(job_id, kind) WHERE resolved = 0;

    CREATE TABLE audit (
        id      INTEGER PRIMARY KEY AUTOINCREMENT,
        host    TEXT NOT NULL,
        at      INTEGER NOT NULL,
        actor   TEXT NOT NULL DEFAULT '',
        job_id  TEXT NOT NULL DEFAULT '',
        action  TEXT NOT NULL DEFAULT '',
        message TEXT NOT NULL
    );
    CREATE INDEX audit_host ON audit(host, id DESC);

    CREATE TABLE host_tokens (
        token_hash TEXT PRIMARY KEY,
        host       TEXT NOT NULL,
        created    INTEGER NOT NULL
    );",
];

/// A [`Store`] backed by one SQLite database file. One connection behind a mutex: SQLite
/// serialises writers anyway, and this avoids SQLITE_BUSY between our own connections.
pub struct SqliteStore {
    conn: Mutex<Option<Connection>>,
    now: Clock,
}

fn be(e: rusqlite::Error) -> StoreError {
    StoreError::Backend(format!("sqlite: {e}"))
}

/// Runs of one host namespace (see [`host_range`]): an index-only range count over
/// `runs_job_started`.
const HOST_RUN_COUNT_SQL: &str = "SELECT COUNT(*) FROM runs WHERE job_id >= ?1 AND job_id < ?2";

/// Deletes the `?3` oldest runs of one host namespace that are not their job's newest.
/// `runs_job_started (job_id, started, id)` covers the range scan, the sort and the "is there
/// a newer run of this job" probe; the delete goes by primary key. No new index is needed,
/// so a database stays openable by the Go tickd.
const TRIM_HOST_RUNS_SQL: &str = "DELETE FROM runs WHERE id IN (
    SELECT r.id FROM runs r WHERE r.job_id >= ?1 AND r.job_id < ?2
      AND EXISTS (SELECT 1 FROM runs n WHERE n.job_id = r.job_id
        AND (n.started > r.started OR (n.started = r.started AND n.id > r.id)))
    ORDER BY r.started, r.id LIMIT ?3)";

/// The job IDs of `host`'s namespace are exactly `lo <= job_id < hi`: they start with
/// `{host}:`, host names contain no `:`, and `;` sorts right after `:`.
fn host_range(host: &str) -> (String, String) {
    (format!("{host}:"), format!("{host};"))
}

fn ts(t: Timestamp) -> i64 {
    i64::try_from(t.as_nanosecond()).unwrap_or(if t > Timestamp::UNIX_EPOCH {
        i64::MAX
    } else {
        i64::MIN
    })
}

fn ots(t: Option<Timestamp>) -> i64 {
    t.map_or(0, ts)
}

fn from_ts(n: i64) -> Option<Timestamp> {
    if n == 0 {
        None
    } else {
        Timestamp::from_nanosecond(i128::from(n)).ok()
    }
}

const JOB_COLS: &str = "id, host, name, schedule, timezone, command, user, source, annotations, first_seen, schedule_changed_at";
const RUN_COLS: &str = "id, job_id, host, scheduled, started, finished, status, exit_code, attempt, reason, stdout_tail, stderr_tail, assertions";
const ALERT_COLS: &str = "id, job_id, kind, opened, resolved, message";

/// A row decoded from SQL, before JSON columns are parsed.
type Scanned<T> = rusqlite::Result<StoreResult<T>>;

fn scan_job(row: &Row<'_>) -> Scanned<JobRecord> {
    let id: String = row.get(0)?;
    let ann: String = row.get(8)?;
    let mut spec = JobSpec {
        id,
        host: row.get(1)?,
        name: row.get(2)?,
        schedule: row.get(3)?,
        timezone: row.get(4)?,
        command: row.get(5)?,
        user: row.get(6)?,
        source: row.get(7)?,
        annotations: BTreeMap::new(),
    };
    if !matches!(ann.as_str(), "" | "{}" | "null") {
        match serde_json::from_str(&ann) {
            Ok(a) => spec.annotations = a,
            Err(e) => {
                return Ok(Err(StoreError::Backend(format!(
                    "sqlite: job {} annotations: {e}",
                    spec.id
                ))));
            }
        }
    }
    let (first, changed): (i64, i64) = (row.get(9)?, row.get(10)?);
    Ok(Ok(JobRecord {
        spec,
        first_seen: from_ts(first).unwrap_or(Timestamp::UNIX_EPOCH),
        schedule_changed: from_ts(changed).unwrap_or(Timestamp::UNIX_EPOCH),
    }))
}

fn parse_status(s: &str) -> RunStatus {
    serde_json::from_value(serde_json::Value::String(s.into())).unwrap_or(RunStatus::Observed)
}

fn parse_kind(s: &str) -> AlertKind {
    serde_json::from_value(serde_json::Value::String(s.into())).unwrap_or(AlertKind::Failed)
}

fn scan_run(row: &Row<'_>) -> Scanned<Run> {
    let status: String = row.get(6)?;
    let asr: String = row.get(12)?;
    let mut r = Run {
        id: row.get(0)?,
        job_id: row.get(1)?,
        host: row.get(2)?,
        scheduled: from_ts(row.get(3)?),
        started: from_ts(row.get(4)?).unwrap_or(Timestamp::UNIX_EPOCH),
        finished: from_ts(row.get(5)?),
        status: parse_status(&status),
        exit_code: row.get(7)?,
        attempt: row.get(8)?,
        reason: row.get(9)?,
        stdout_tail: row.get(10)?,
        stderr_tail: row.get(11)?,
        assertions: vec![],
    };
    if !matches!(asr.as_str(), "" | "[]" | "null") {
        match serde_json::from_str(&asr) {
            Ok(a) => r.assertions = a,
            Err(e) => {
                return Ok(Err(StoreError::Backend(format!(
                    "sqlite: run {} assertions: {e}",
                    r.id
                ))));
            }
        }
    }
    Ok(Ok(r))
}

fn scan_alert(row: &Row<'_>) -> Scanned<Alert> {
    let kind: String = row.get(2)?;
    Ok(Ok(Alert {
        id: row.get(0)?,
        job_id: row.get(1)?,
        kind: parse_kind(&kind),
        opened: from_ts(row.get(3)?).unwrap_or(Timestamp::UNIX_EPOCH),
        resolved: from_ts(row.get(4)?),
        message: row.get(5)?,
    }))
}

/// Runs a query and collects its decoded rows.
fn collect<T>(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
    scan: fn(&Row<'_>) -> Scanned<T>,
) -> StoreResult<Vec<T>> {
    let mut stmt = conn.prepare(sql).map_err(be)?;
    let rows = stmt.query_map(params, scan).map_err(be)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(be)??);
    }
    Ok(out)
}

/// Runs a single-row query; `None` if there is no row.
fn one<T>(
    conn: &Connection,
    sql: &str,
    params: &[&dyn rusqlite::ToSql],
    scan: fn(&Row<'_>) -> Scanned<T>,
) -> StoreResult<Option<T>> {
    conn.query_row(sql, params, scan)
        .optional()
        .map_err(be)?
        .transpose()
}

/// `limit == 0` means no limit (SQLite's `LIMIT -1`).
fn sql_limit(limit: usize) -> i64 {
    if limit == 0 {
        -1
    } else {
        i64::try_from(limit).unwrap_or(i64::MAX)
    }
}

/// Resolution times are never 0, which would mean "open".
fn resolved_ts(at: Timestamp) -> i64 {
    match ts(at) {
        0 => 1,
        n => n,
    }
}

impl SqliteStore {
    /// Opens (creating if needed) the database at `path` and applies pending migrations.
    /// `now` stamps [`Store::upsert_jobs`] (None = wall clock). `":memory:"` is an in-memory database.
    pub fn open(path: impl AsRef<Path>, now: Option<Clock>) -> StoreResult<Self> {
        let path = path.as_ref();
        let conn = Connection::open(path).map_err(be)?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(be)?;
        conn.pragma_update(None, "foreign_keys", 1).map_err(be)?;
        if path != Path::new(":memory:") {
            conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
                .map_err(be)?;
        }
        let s = SqliteStore {
            conn: Mutex::new(Some(conn)),
            now: now.unwrap_or_else(system_clock),
        };
        s.migrate()?;
        Ok(s)
    }

    fn lock(&self) -> StoreResult<MutexGuard<'_, Option<Connection>>> {
        let g = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            return Err(StoreError::Backend("sqlite: database is closed".into()));
        }
        Ok(g)
    }

    fn with<T>(&self, f: impl FnOnce(&mut Connection) -> StoreResult<T>) -> StoreResult<T> {
        let mut g = self.lock()?;
        match g.as_mut() {
            Some(c) => f(c),
            None => Err(StoreError::Backend("sqlite: database is closed".into())),
        }
    }

    /// The applied migration version.
    pub fn schema_version(&self) -> StoreResult<i64> {
        self.with(|c| version(c))
    }

    fn migrate(&self) -> StoreResult<()> {
        self.with(|c| {
            c.execute(
                "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied INTEGER NOT NULL)",
                [],
            )
            .map_err(|e| StoreError::Backend(format!("sqlite: migrations table: {e}")))?;
            let cur = version(c)?;
            let n = MIGRATIONS.len() as i64;
            if cur > n {
                return Err(StoreError::Backend(format!(
                    "sqlite: database schema v{cur} is newer than this binary (v{n})"
                )));
            }
            for v in cur + 1..=n {
                let tx = c.transaction().map_err(be)?;
                tx.execute_batch(MIGRATIONS[(v - 1) as usize])
                    .map_err(|e| StoreError::Backend(format!("sqlite: migration {v}: {e}")))?;
                tx.execute(
                    "INSERT INTO schema_migrations(version, applied) VALUES(?, ?)",
                    params![v, Timestamp::now().as_second()],
                )
                .map_err(be)?;
                tx.commit().map_err(be)?;
            }
            Ok(())
        })
    }

    #[cfg(test)]
    pub(crate) fn exec_raw(&self, sql: &str) -> StoreResult<usize> {
        self.with(|c| c.execute(sql, []).map_err(be))
    }

    fn alerts_where(&self, job_id: &str, open_only: bool) -> StoreResult<Vec<Alert>> {
        let mut clauses = Vec::new();
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::new();
        if !job_id.is_empty() {
            clauses.push("job_id = ?");
            args.push(&job_id);
        }
        if open_only {
            clauses.push("resolved = 0");
        }
        let mut q = format!("SELECT {ALERT_COLS} FROM alerts");
        if !clauses.is_empty() {
            q += &format!(" WHERE {}", clauses.join(" AND "));
        }
        q += " ORDER BY seq DESC";
        self.with(|c| collect(c, &q, &args, scan_alert))
    }
}

fn version(c: &Connection) -> StoreResult<i64> {
    c.query_row(
        "SELECT COALESCE(MAX(version),0) FROM schema_migrations",
        [],
        |r| r.get(0),
    )
    .map_err(be)
}

impl Store for SqliteStore {
    fn upsert_jobs(
        &self,
        host: &str,
        jobs: &[JobSpec],
    ) -> StoreResult<(Vec<JobSpec>, Vec<JobSpec>, Vec<JobSpec>)> {
        self.upsert_jobs_diff(host, jobs, (self.now)())
            .map(legacy_triple)
    }

    fn upsert_jobs_diff(
        &self,
        host: &str,
        jobs: &[JobSpec],
        at: Timestamp,
    ) -> StoreResult<JobDiff> {
        self.with(|c| {
            let tx = c.transaction().map_err(be)?;
            let old: BTreeMap<String, JobRecord> =
                collect(&tx, &format!("SELECT {JOB_COLS} FROM jobs WHERE host = ?"), &[&host], scan_job)?
                    .into_iter()
                    .map(|r| (r.spec.id.clone(), r))
                    .collect();
            for j in jobs {
                if old.contains_key(&j.id) {
                    continue;
                }
                let owner: Option<String> = tx
                    .query_row("SELECT host FROM jobs WHERE id = ?", [&j.id], |r| r.get(0))
                    .optional()
                    .map_err(be)?;
                if let Some(owner) = owner {
                    return Err(StoreError::Conflict(format!(
                        "{} belongs to {}",
                        go_quote(&j.id),
                        go_quote(&owner)
                    )));
                }
            }
            check_ping_tokens(jobs, |tok| {
                tx.query_row(
                    "SELECT 1 FROM jobs WHERE ping_token = ? AND host <> ? LIMIT 1",
                    params![tok, host],
                    |_| Ok(()),
                )
                .optional()
                .map(|r| r.is_some())
                .map_err(be)
            })?;
            let old_specs: BTreeMap<String, JobSpec> =
                old.iter().map(|(id, r)| (id.clone(), r.spec.clone())).collect();
            let d = diff_jobs(&old_specs, jobs);
            for j in &d.removed {
                tx.execute("DELETE FROM jobs WHERE id = ?", [&j.id]).map_err(be)?;
            }
            for j in jobs {
                let ann = serde_json::to_string(&j.annotations).map_err(|e| StoreError::Backend(e.to_string()))?;
                let (mut first, mut changed_at) = (ts(at), ts(at));
                if let Some(prev) = old.get(&j.id) {
                    first = ts(prev.first_seen);
                    if !schedule_changed(&prev.spec, j) {
                        changed_at = ts(prev.schedule_changed);
                    }
                }
                let ping = j.annotations.get(tick_api::annotations::PING).map_or("", String::as_str);
                tx.execute(
                    &format!(
                        "INSERT INTO jobs ({JOB_COLS}, ping_token) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
                        ON CONFLICT(id) DO UPDATE SET host=excluded.host, name=excluded.name,
                            schedule=excluded.schedule, timezone=excluded.timezone, command=excluded.command,
                            user=excluded.user, source=excluded.source, annotations=excluded.annotations,
                            ping_token=excluded.ping_token, first_seen=excluded.first_seen,
                            schedule_changed_at=excluded.schedule_changed_at"
                    ),
                    params![
                        j.id, host, j.name, j.schedule, j.timezone, j.command, j.user, j.source, ann, first,
                        changed_at, ping
                    ],
                )
                .map_err(be)?;
            }
            tx.commit().map_err(be)?;
            Ok(d)
        })
    }

    fn jobs(&self) -> StoreResult<Vec<JobSpec>> {
        Ok(self.job_records()?.into_iter().map(|r| r.spec).collect())
    }

    fn job_records(&self) -> StoreResult<Vec<JobRecord>> {
        self.with(|c| {
            collect(
                c,
                &format!("SELECT {JOB_COLS} FROM jobs ORDER BY id"),
                &[],
                scan_job,
            )
        })
    }

    fn job(&self, id: &str) -> StoreResult<Option<JobRecord>> {
        self.with(|c| {
            one(
                c,
                &format!("SELECT {JOB_COLS} FROM jobs WHERE id = ?"),
                &[&id],
                scan_job,
            )
        })
    }

    fn job_by_ping_token(&self, token: &str) -> StoreResult<Option<JobSpec>> {
        if token.is_empty() {
            return self.with(|_| Ok(None));
        }
        let q = format!("SELECT {JOB_COLS} FROM jobs WHERE ping_token = ? LIMIT 2");
        let mut found = self.with(|c| collect(c, &q, &[&token], scan_job))?;
        if found.len() > 1 {
            return Err(crate::memstore::ambiguous_ping());
        }
        Ok(found.pop().map(|r| r.spec))
    }

    fn put_run(&self, run: &Run) -> StoreResult<()> {
        validate_run(run, "sqlite")?;
        self.with(|c| {
            let tx = c.transaction().map_err(be)?;
            let r = match one(
                &tx,
                &format!("SELECT {RUN_COLS} FROM runs WHERE id = ?"),
                &[&run.id],
                scan_run,
            )? {
                Some(ex) => {
                    check_run_owner(&ex, run)?;
                    merge_run(&ex, run)
                }
                None => run.clone(),
            };
            let asr = if r.assertions.is_empty() {
                "[]".to_string()
            } else {
                serde_json::to_string(&r.assertions)
                    .map_err(|e| StoreError::Backend(e.to_string()))?
            };
            let status = crate::status_str(r.status);
            tx.execute(
                &format!(
                    "INSERT OR REPLACE INTO runs ({RUN_COLS}) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)"
                ),
                params![
                    r.id,
                    r.job_id,
                    r.host,
                    ots(r.scheduled),
                    ts(r.started),
                    ots(r.finished),
                    status,
                    r.exit_code,
                    r.attempt,
                    r.reason,
                    r.stdout_tail,
                    r.stderr_tail,
                    asr
                ],
            )
            .map_err(be)?;
            tx.commit().map_err(be)
        })
    }

    fn runs(&self, job_id: &str, since: Option<Timestamp>, limit: usize) -> StoreResult<Vec<Run>> {
        let lim = sql_limit(limit);
        self.with(|c| match since {
            None => collect(
                c,
                &format!("SELECT {RUN_COLS} FROM runs WHERE job_id = ? ORDER BY started DESC, id DESC LIMIT ?"),
                &[&job_id, &lim],
                scan_run,
            ),
            Some(s) => collect(
                c,
                &format!(
                    "SELECT {RUN_COLS} FROM runs WHERE job_id = ? AND started >= ? ORDER BY started DESC, id DESC LIMIT ?"
                ),
                &[&job_id, &ts(s), &lim],
                scan_run,
            ),
        })
    }

    fn last_run(&self, job_id: &str) -> StoreResult<Option<Run>> {
        let q = format!(
            "SELECT {RUN_COLS} FROM runs WHERE job_id = ? ORDER BY started DESC, id DESC LIMIT 1"
        );
        self.with(|c| one(c, &q, &[&job_id], scan_run))
    }

    fn last_started_run(&self, job_id: &str) -> StoreResult<Option<Run>> {
        let q = format!(
            "SELECT {RUN_COLS} FROM runs WHERE job_id = ? AND status = 'started' ORDER BY started DESC, id DESC LIMIT 1"
        );
        self.with(|c| one(c, &q, &[&job_id], scan_run))
    }

    fn recent_durations(&self, job_id: &str, limit: usize) -> StoreResult<Vec<SignedDuration>> {
        let lim = sql_limit(limit);
        self.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT finished - started FROM runs
                     WHERE job_id = ? AND status = 'succeeded' AND started > 0 AND finished > 0
                     ORDER BY started DESC, id DESC LIMIT ?",
                )
                .map_err(be)?;
            let rows = stmt
                .query_map(params![job_id, lim], |r| r.get::<_, i64>(0))
                .map_err(be)?;
            rows.map(|n| n.map(SignedDuration::from_nanos).map_err(be))
                .collect()
        })
    }

    fn open_alert(&self, alert: &Alert) -> StoreResult<(Alert, bool)> {
        self.with(|c| {
            let tx = c.transaction().map_err(be)?;
            let kind = crate::kind_str(alert.kind);
            let q = format!(
                "SELECT {ALERT_COLS} FROM alerts WHERE job_id = ? AND kind = ? AND resolved = 0"
            );
            if let Some(ex) = one(&tx, &q, &[&alert.job_id, &kind], scan_alert)? {
                return Ok((ex, true));
            }
            let seq: i64 = tx
                .query_row("SELECT COALESCE(MAX(seq),0)+1 FROM alerts", [], |r| {
                    r.get(0)
                })
                .map_err(be)?;
            let mut a = alert.clone();
            if a.id.is_empty() {
                a.id = format!("al_{seq}");
            }
            a.resolved = None;
            tx.execute(
                &format!("INSERT INTO alerts (seq, {ALERT_COLS}) VALUES (?,?,?,?,?,0,?)"),
                params![seq, a.id, a.job_id, kind, ts(a.opened), a.message],
            )
            .map_err(be)?;
            tx.commit().map_err(be)?;
            Ok((a, false))
        })
    }

    fn resolve_alerts(&self, job_id: &str, at: Timestamp) -> StoreResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE alerts SET resolved = ? WHERE job_id = ? AND resolved = 0",
                params![resolved_ts(at), job_id],
            )
            .map(drop)
            .map_err(be)
        })
    }

    fn resolve_alert_kind(&self, job_id: &str, kind: AlertKind, at: Timestamp) -> StoreResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE alerts SET resolved = ? WHERE job_id = ? AND kind = ? AND resolved = 0",
                params![resolved_ts(at), job_id, crate::kind_str(kind)],
            )
            .map(drop)
            .map_err(be)
        })
    }

    fn alerts(&self, open_only: bool) -> StoreResult<Vec<Alert>> {
        self.alerts_where("", open_only)
    }

    fn job_alerts(&self, job_id: &str, open_only: bool) -> StoreResult<Vec<Alert>> {
        self.alerts_where(job_id, open_only)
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

    fn add_audit(&self, e: &AuditEntry) -> StoreResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO audit (host, at, actor, job_id, action, message) VALUES (?,?,?,?,?,?)",
                params![e.host, ts(e.at), e.actor, e.job_id, e.action, e.message],
            )
            .map(drop)
            .map_err(be)
        })
    }

    fn audit_log(&self, host: &str, limit: usize) -> StoreResult<Vec<AuditEntry>> {
        fn scan(r: &Row<'_>) -> Scanned<AuditEntry> {
            Ok(Ok(AuditEntry {
                id: r.get(0)?,
                host: r.get(1)?,
                at: from_ts(r.get(2)?).unwrap_or(Timestamp::UNIX_EPOCH),
                actor: r.get(3)?,
                job_id: r.get(4)?,
                action: r.get(5)?,
                message: r.get(6)?,
            }))
        }
        let lim = sql_limit(limit);
        let cols = "SELECT id, host, at, actor, job_id, action, message FROM audit";
        self.with(|c| {
            if host.is_empty() {
                collect(
                    c,
                    &format!("{cols} ORDER BY id DESC LIMIT ?"),
                    &[&lim],
                    scan,
                )
            } else {
                collect(
                    c,
                    &format!("{cols} WHERE host = ? ORDER BY id DESC LIMIT ?"),
                    &[&host, &lim],
                    scan,
                )
            }
        })
    }

    fn put_host_token(&self, host: &str, token_hash: &str, at: Timestamp) -> StoreResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO host_tokens (token_hash, host, created) VALUES (?,?,?)",
                params![token_hash, host, ts(at)],
            )
            .map(drop)
            .map_err(be)
        })
    }

    fn host_by_token_hash(&self, token_hash: &str) -> StoreResult<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT host FROM host_tokens WHERE token_hash = ?",
                [token_hash],
                |r| r.get(0),
            )
            .optional()
            .map_err(be)
        })
    }

    fn revoke_host_tokens(&self, host: &str) -> StoreResult<usize> {
        self.with(|c| {
            c.execute("DELETE FROM host_tokens WHERE host = ?", [host])
                .map_err(be)
        })
    }

    fn trim_runs(&self, job_id: &str, keep: usize) -> StoreResult<usize> {
        let keep = i64::try_from(keep).unwrap_or(i64::MAX);
        self.with(|c| {
            // Cheap when under the limit: one index-only count.
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM runs WHERE job_id = ?",
                    [job_id],
                    |r| r.get(0),
                )
                .map_err(be)?;
            if n <= keep {
                return Ok(0);
            }
            c.execute(
                "DELETE FROM runs WHERE job_id = ?1 AND id NOT IN (
                    SELECT id FROM runs WHERE job_id = ?1 ORDER BY started DESC, id DESC LIMIT ?2)",
                params![job_id, keep],
            )
            .map_err(be)
        })
    }

    fn delete_runs_before(&self, before: Timestamp) -> StoreResult<usize> {
        self.with(|c| {
            c.execute(
                "DELETE FROM runs WHERE started < ?1 AND EXISTS (
                    SELECT 1 FROM runs n WHERE n.job_id = runs.job_id
                      AND (n.started > runs.started OR (n.started = runs.started AND n.id > runs.id)))",
                [ts(before)],
            )
            .map_err(be)
        })
    }

    fn unregistered_run_jobs(&self, host: &str) -> StoreResult<usize> {
        // Job IDs of `host` are `host:...`; host names have no ':', so this range is exactly
        // the host's (';' sorts right after ':') and the runs index serves it.
        let (lo, hi) = host_range(host);
        self.with(|c| {
            c.query_row(
                "SELECT COUNT(DISTINCT job_id) FROM runs WHERE job_id >= ?1 AND job_id < ?2
                   AND job_id NOT IN (SELECT id FROM jobs)",
                params![lo, hi],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| usize::try_from(n).unwrap_or(0))
            .map_err(be)
        })
    }

    fn host_run_count(&self, host: &str) -> StoreResult<usize> {
        // The same namespace range as unregistered_run_jobs: an index-only count over
        // runs_job_started.
        let (lo, hi) = host_range(host);
        self.with(|c| {
            c.query_row(HOST_RUN_COUNT_SQL, params![lo, hi], |r| r.get::<_, i64>(0))
                .map(|n| usize::try_from(n).unwrap_or(0))
                .map_err(be)
        })
    }

    fn trim_host_runs(&self, host: &str, keep: usize) -> StoreResult<usize> {
        let (lo, hi) = host_range(host);
        let keep = i64::try_from(keep).unwrap_or(i64::MAX);
        self.with(|c| {
            let tx = c.transaction().map_err(be)?;
            let n: i64 = tx
                .query_row(HOST_RUN_COUNT_SQL, params![lo, hi], |r| r.get(0))
                .map_err(be)?;
            if n <= keep {
                return Ok(0);
            }
            let deleted = tx
                .execute(TRIM_HOST_RUNS_SQL, params![lo, hi, n - keep])
                .map_err(be)?;
            tx.commit().map_err(be)?;
            Ok(deleted)
        })
    }

    fn close(&self) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner()).take();
        match conn {
            Some(c) => c.close().map_err(|(_, e)| be(e)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "sqlite_tests.rs"]
mod tests;
