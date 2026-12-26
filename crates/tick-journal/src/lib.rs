//! The agent's local run history. Port of the Go package `internal/journal`.
//!
//! [`Sqlite`] is the on-disk store (WAL mode plus a busy timeout, so several `tick exec`
//! processes can share one file); [`Memory`] is an in-memory store for tests. Both upsert by run
//! ID, return runs newest first, and support retention ([`Pruner`]) and per-job summaries
//! ([`JobLister`]).
#![forbid(unsafe_code)]

mod writer;
use jiff::Timestamp;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, params_from_iter};
use std::collections::HashMap;
use std::fmt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tick_api::{AssertionResult, Run, RunStatus};
pub use writer::{ErrFn, Writer};

/// Filters runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    /// Only this job ("" = all).
    pub job_id: String,
    /// Only failed or timed-out runs.
    pub only_failed: bool,
    /// Only runs started at or after this time.
    pub since: Option<Timestamp>,
    /// At most this many runs (0 = all).
    pub limit: usize,
}

/// Journal errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// `put` of a run without an ID.
    NoId,
    /// The store was closed.
    Closed,
    /// Anything else, with a Go-style message.
    Msg(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoId => f.write_str("journal: run has no ID"),
            Error::Closed => f.write_str("journal: closed"),
            Error::Msg(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

fn msg(s: impl Into<String>) -> Error {
    Error::Msg(s.into())
}

/// Persists runs locally.
pub trait Store: Send + Sync {
    /// Inserts `r`, or replaces the run with the same ID (e.g. "started" then "finished").
    fn put(&self, r: &Run) -> Result<(), Error>;
    /// Puts several runs at once (in one transaction where the store has them).
    fn put_many(&self, runs: &[Run]) -> Result<(), Error> {
        runs.iter().try_for_each(|r| self.put(r))
    }
    /// Matching runs, newest first (by start time, ties by ID descending).
    fn runs(&self, q: &Query) -> Result<Vec<Run>, Error>;
    /// Releases the store; later calls fail (SQLite) or keep working (memory).
    fn close(&self) -> Result<(), Error>;
}

/// Bounds the journal. Zero fields mean "no limit".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Retention {
    /// Drop runs that started longer ago than this.
    pub max_age: Duration,
    /// Keep at most this many most-recent runs per job.
    pub max_per_job: usize,
}

/// Keeps 90 days and at most 1000 runs per job.
pub const DEFAULT_RETENTION: Retention = Retention {
    max_age: Duration::from_secs(90 * 24 * 3600),
    max_per_job: 1000,
};

/// Implemented by stores that support retention.
pub trait Pruner {
    /// Deletes runs outside `r` (relative to `now`) and returns how many it removed.
    fn prune(&self, now: Timestamp, r: Retention) -> Result<usize, Error>;
}

/// The journal's view of one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSummary {
    pub job_id: String,
    pub runs: usize,
    /// Most recent run by start time.
    pub last: Option<Run>,
    /// Most recent failed/timed-out run.
    pub last_failure: Option<Run>,
}

/// Implemented by stores that can summarize jobs.
pub trait JobLister {
    /// Every job in the store, sorted by job ID.
    fn jobs(&self) -> Result<Vec<JobSummary>, Error>;
}

/// The environment variable that overrides the journal location.
pub const ENV_PATH: &str = "TICK_JOURNAL";

fn real_getenv(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

/// `$TICK_JOURNAL`, else `$XDG_STATE_HOME/tick/journal.db`, else `~/.local/state/tick/journal.db`.
pub fn default_path() -> PathBuf {
    default_path_with(&real_getenv)
}

/// [`default_path`] with an injectable environment lookup.
pub fn default_path_with(getenv: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match getenv(ENV_PATH) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => state_dir_with(getenv).join("journal.db"),
    }
}

/// tick's per-user state directory (`$XDG_STATE_HOME/tick` or `~/.local/state/tick`).
pub fn state_dir() -> PathBuf {
    state_dir_with(&real_getenv)
}

/// Where root keeps its state: never under a directory another user could control.
pub const ROOT_STATE_DIR: &str = "/var/lib/tick";

/// [`state_dir`] with an injectable environment lookup. Without a home, `$TMPDIR/tick`.
/// As root it is always [`ROOT_STATE_DIR`]: `$HOME` may be unset (then `$TMPDIR`, a directory
/// anyone can write to) or still name the invoking user's home under sudo.
pub fn state_dir_with(getenv: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    state_dir_for(getenv, nix::unistd::geteuid().is_root())
}

/// [`state_dir_with`] for a given privilege (tests).
pub fn state_dir_for(getenv: &dyn Fn(&str) -> Option<String>, root: bool) -> PathBuf {
    if root {
        return PathBuf::from(ROOT_STATE_DIR);
    }
    if let Some(x) = getenv("XDG_STATE_HOME").filter(|x| !x.is_empty()) {
        return PathBuf::from(x).join("tick");
    }
    match getenv("HOME").filter(|h| !h.is_empty()) {
        Some(h) => PathBuf::from(h).join(".local").join("state").join("tick"),
        None => std::env::temp_dir().join("tick"),
    }
}

/// Whether a run counts as failed for [`Query::only_failed`].
pub fn is_failure(s: RunStatus) -> bool {
    matches!(s, RunStatus::Failed | RunStatus::TimedOut)
}

fn sort_runs(runs: &mut [Run]) {
    runs.sort_by(|a, b| b.started.cmp(&a.started).then_with(|| b.id.cmp(&a.id)));
}

fn cutoff(now: Timestamp, max_age: Duration) -> i128 {
    now.as_nanosecond() - max_age.as_nanos() as i128
}

// ---- memory ----

/// An in-memory store for tests. `put` with an existing ID replaces the run.
#[derive(Debug, Default)]
pub struct Memory {
    runs: Mutex<HashMap<String, Run>>,
}

impl Memory {
    /// An empty store.
    pub fn new() -> Memory {
        Memory::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Run>> {
        self.runs.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Store for Memory {
    fn put(&self, r: &Run) -> Result<(), Error> {
        if r.id.is_empty() {
            return Err(Error::NoId);
        }
        self.lock().insert(r.id.clone(), r.clone());
        Ok(())
    }

    fn runs(&self, q: &Query) -> Result<Vec<Run>, Error> {
        let mut out: Vec<Run> = self
            .lock()
            .values()
            .filter(|r| q.job_id.is_empty() || r.job_id == q.job_id)
            .filter(|r| !q.only_failed || is_failure(r.status))
            .filter(|r| q.since.is_none_or(|s| r.started >= s))
            .cloned()
            .collect();
        sort_runs(&mut out);
        if q.limit > 0 {
            out.truncate(q.limit);
        }
        Ok(out)
    }

    fn close(&self) -> Result<(), Error> {
        Ok(())
    }
}

impl Pruner for Memory {
    fn prune(&self, now: Timestamp, ret: Retention) -> Result<usize, Error> {
        let all = self.runs(&Query::default())?;
        let mut runs = self.lock();
        let mut per_job: HashMap<&str, usize> = HashMap::new();
        let mut n = 0;
        for r in &all {
            let c = per_job.entry(r.job_id.as_str()).or_default();
            *c += 1;
            let too_old =
                !ret.max_age.is_zero() && r.started.as_nanosecond() < cutoff(now, ret.max_age);
            let too_many = ret.max_per_job > 0 && *c > ret.max_per_job;
            if too_old || too_many {
                runs.remove(&r.id);
                n += 1;
            }
        }
        Ok(n)
    }
}

impl JobLister for Memory {
    fn jobs(&self) -> Result<Vec<JobSummary>, Error> {
        let all = self.runs(&Query::default())?;
        let mut by_job: HashMap<String, JobSummary> = HashMap::new();
        for r in all {
            let s = by_job
                .entry(r.job_id.clone())
                .or_insert_with(|| JobSummary {
                    job_id: r.job_id.clone(),
                    runs: 0,
                    last: Some(r.clone()),
                    last_failure: None,
                });
            s.runs += 1;
            if s.last_failure.is_none() && is_failure(r.status) {
                s.last_failure = Some(r);
            }
        }
        let mut out: Vec<JobSummary> = by_job.into_values().collect();
        out.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        Ok(out)
    }
}

// ---- sqlite ----

/// Migrations are applied in order; `PRAGMA user_version` records how many ran.
/// Append only: never edit a released migration.
const MIGRATIONS: &[&str] = &["CREATE TABLE runs (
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
		assertions  TEXT NOT NULL DEFAULT ''
	);
	CREATE INDEX runs_job_started ON runs(job_id, started);
	CREATE INDEX runs_started ON runs(started);"];

/// The schema version this build writes.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

const RUN_COLUMNS: &str = "id, job_id, host, scheduled, started, finished, status, exit_code, attempt, reason, stdout_tail, stderr_tail, assertions";

/// The upsert of one run; its column list is [`RUN_COLUMNS`] (a test checks they agree).
const INSERT_RUN: &str = "INSERT OR REPLACE INTO runs (id, job_id, host, scheduled, started, finished, status, exit_code, attempt, reason, stdout_tail, stderr_tail, assertions) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

/// The on-disk store. Safe for concurrent use within a process (one connection behind a
/// mutex); several processes may share a file thanks to WAL mode and a busy timeout.
#[derive(Debug)]
pub struct Sqlite {
    conn: Mutex<Option<Connection>>,
}

fn to_nano(t: Option<Timestamp>) -> i64 {
    t.map_or(0, |t| t.as_nanosecond() as i64)
}

fn from_nano(n: i64) -> Option<Timestamp> {
    if n == 0 {
        None
    } else {
        Timestamp::from_nanosecond(i128::from(n)).ok()
    }
}

fn status_str(s: RunStatus) -> String {
    match serde_json::to_value(s) {
        Ok(serde_json::Value::String(v)) => v,
        _ => String::new(),
    }
}

fn parse_status(s: &str) -> Result<RunStatus, Error> {
    serde_json::from_value(serde_json::Value::String(s.to_string()))
        .map_err(|_| msg(format!("journal: unknown status {s:?}")))
}

/// As root, refuses a state directory that someone else could have planted or can change:
/// every existing component of `dir` must be owned by root and not writable by group or others
/// (a sticky directory such as /tmp is fine as an ancestor, not as the directory itself).
/// Otherwise a user could point root's writes elsewhere with a symlink or read the journal.
pub fn check_private_dir(dir: &Path) -> Result<(), String> {
    if !nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    check_dir_owned_by(dir, 0)
}

/// [`check_private_dir`]'s rule for an owner `uid` (tests use their own uid).
pub use tick_api::fsutil::check_dir_owned_by;

impl Sqlite {
    /// Opens (creating if needed) the journal at `path` and migrates it. A new journal file is
    /// created 0600 (SQLite gives its -wal and -shm files the same mode): it holds every job's
    /// output. As root the directory must pass [`check_private_dir`].
    pub fn open(path: &Path) -> Result<Sqlite, Error> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| msg(format!("journal: mkdir {}: {e}", dir.display())))?;
            check_private_dir(dir).map_err(|e| msg(format!("journal: unsafe directory: {e}")))?;
        }
        {
            use std::os::unix::fs::OpenOptionsExt;
            let f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                // As root, never write through a symlink someone planted.
                .custom_flags(if nix::unistd::geteuid().is_root() {
                    nix::fcntl::OFlag::O_NOFOLLOW.bits()
                } else {
                    0
                })
                .open(path)
                .map_err(|e| msg(format!("journal: open {}: {e}", path.display())))?;
            drop(f);
        }
        if path.to_string_lossy().contains('?') {
            return Err(msg(format!(
                "journal: path {:?} must not contain '?'",
                path.to_string_lossy()
            )));
        }
        let mut conn = Connection::open(path)
            .map_err(|e| msg(format!("journal: open {}: {e}", path.display())))?;
        let wrap = |e: String| msg(format!("journal: {}: {e}", path.display()));
        setup(&mut conn).map_err(wrap)?;
        Ok(Sqlite {
            conn: Mutex::new(Some(conn)),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T, Error>) -> Result<T, Error> {
        let g = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        match g.as_ref() {
            Some(c) => f(c),
            None => Err(Error::Closed),
        }
    }

    #[cfg(test)]
    fn exec(&self, sql: &str) -> Result<(), Error> {
        self.with(|c| c.execute_batch(sql).map_err(|e| msg(e.to_string())))
    }

    #[cfg(test)]
    fn user_version(&self) -> Result<i64, Error> {
        self.with(|c| {
            c.query_row("PRAGMA user_version", [], |r| r.get(0))
                .map_err(|e| msg(e.to_string()))
        })
    }
}

fn setup(conn: &mut Connection) -> Result<(), String> {
    conn.busy_timeout(Duration::from_millis(5000))
        .map_err(|e| e.to_string())?;
    let _: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    // A journal is small and written in batches: 256 KiB of page cache is plenty (default 2 MiB).
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA cache_size=-256")
        .map_err(|e| e.to_string())?;
    // `tick exec` opens the journal once per job run: without this, closing the last
    // connection checkpoints the WAL into the database (with fsyncs) every time. The WAL is
    // still checkpointed automatically once it reaches 1000 pages, and readers see it either way.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(|e| e.to_string())?;
    migrate(conn)
}

fn migrate(conn: &mut Connection) -> Result<(), String> {
    let v: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if v > SCHEMA_VERSION {
        return Err(format!(
            "schema version {v} is newer than this tick ({SCHEMA_VERSION}); upgrade tick"
        ));
    }
    for i in v..SCHEMA_VERSION {
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute_batch(MIGRATIONS[i as usize])
            .map_err(|e| format!("migration {}: {e}", i + 1))?;
        tx.execute_batch(&format!("PRAGMA user_version = {}", i + 1))
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn scan_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Run, String, String)> {
    let status: String = row.get(6)?;
    let asserts: String = row.get(12)?;
    let r = Run {
        id: row.get(0)?,
        job_id: row.get(1)?,
        host: row.get(2)?,
        scheduled: from_nano(row.get(3)?),
        started: from_nano(row.get(4)?).unwrap_or(Timestamp::UNIX_EPOCH),
        finished: from_nano(row.get(5)?),
        status: RunStatus::Started,
        exit_code: row.get(7)?,
        attempt: row.get(8)?,
        reason: row.get(9)?,
        stdout_tail: row.get(10)?,
        stderr_tail: row.get(11)?,
        assertions: vec![],
    };
    Ok((r, status, asserts))
}

fn finish_run((mut r, status, asserts): (Run, String, String)) -> Result<Run, Error> {
    r.status = parse_status(&status)?;
    if !asserts.is_empty() {
        r.assertions = serde_json::from_str::<Vec<AssertionResult>>(&asserts)
            .map_err(|e| msg(format!("journal: run {}: bad assertions: {e}", r.id)))?;
    }
    Ok(r)
}

fn query_runs(c: &Connection, q: &Query) -> Result<Vec<Run>, Error> {
    let mut wh = Vec::new();
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    if !q.job_id.is_empty() {
        wh.push("job_id = ?");
        args.push(q.job_id.clone().into());
    }
    if q.only_failed {
        wh.push("status IN (?, ?)");
        args.push(status_str(RunStatus::Failed).into());
        args.push(status_str(RunStatus::TimedOut).into());
    }
    if let Some(s) = q.since {
        wh.push("started >= ?");
        args.push((s.as_nanosecond() as i64).into());
    }
    let mut sql = format!("SELECT {RUN_COLUMNS} FROM runs");
    if !wh.is_empty() {
        sql += &format!(" WHERE {}", wh.join(" AND "));
    }
    sql += " ORDER BY started DESC, id DESC";
    if q.limit > 0 {
        sql += &format!(" LIMIT {}", q.limit);
    }
    let qerr = |e: rusqlite::Error| msg(format!("journal: query: {e}"));
    let mut stmt = c.prepare(&sql).map_err(qerr)?;
    let rows = stmt
        .query_map(params_from_iter(args), scan_run)
        .map_err(qerr)?;
    let mut out = Vec::new();
    for row in rows {
        let row = row.map_err(|e| msg(format!("journal: scan: {e}")))?;
        out.push(finish_run(row)?);
    }
    Ok(out)
}

impl Store for Sqlite {
    fn put(&self, r: &Run) -> Result<(), Error> {
        self.put_many(std::slice::from_ref(r))
    }

    /// One transaction and one prepared statement for the whole batch.
    fn put_many(&self, runs: &[Run]) -> Result<(), Error> {
        if runs.iter().any(|r| r.id.is_empty()) {
            return Err(Error::NoId);
        }
        let mut rows = Vec::with_capacity(runs.len());
        for r in runs {
            let asserts = if r.assertions.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&r.assertions)
                    .map_err(|e| msg(format!("journal: put: {e}")))?
            };
            rows.push((r, asserts));
        }
        let err = |e: rusqlite::Error| msg(format!("journal: put: {e}"));
        self.with(|c| {
            let tx = c.unchecked_transaction().map_err(err)?;
            {
                let mut st = tx.prepare_cached(INSERT_RUN).map_err(err)?;
                for (r, asserts) in &rows {
                    st.execute(rusqlite::params![
                        r.id,
                        r.job_id,
                        r.host,
                        to_nano(r.scheduled),
                        to_nano(Some(r.started)),
                        to_nano(r.finished),
                        status_str(r.status),
                        r.exit_code,
                        r.attempt,
                        r.reason,
                        r.stdout_tail,
                        r.stderr_tail,
                        asserts
                    ])
                    .map_err(err)?;
                }
            }
            tx.commit().map_err(err)
        })
    }

    fn runs(&self, q: &Query) -> Result<Vec<Run>, Error> {
        self.with(|c| query_runs(c, q))
    }

    fn close(&self) -> Result<(), Error> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner()).take();
        match conn {
            Some(c) => c
                .close()
                .map_err(|(_, e)| msg(format!("journal: close: {e}"))),
            None => Ok(()),
        }
    }
}

impl Pruner for Sqlite {
    fn prune(&self, now: Timestamp, ret: Retention) -> Result<usize, Error> {
        self.with(|c| {
            let perr = |e: rusqlite::Error| msg(format!("journal: prune: {e}"));
            let mut total = 0;
            if !ret.max_age.is_zero() {
                let cut = cutoff(now, ret.max_age).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                total += c.execute("DELETE FROM runs WHERE started < ?", [cut]).map_err(perr)?;
            }
            if ret.max_per_job > 0 {
                total += c
                    .execute(
                        "DELETE FROM runs WHERE id IN (
                            SELECT id FROM (
                                SELECT id, ROW_NUMBER() OVER (PARTITION BY job_id ORDER BY started DESC, id DESC) AS rn FROM runs
                            ) WHERE rn > ?)",
                        [ret.max_per_job as i64],
                    )
                    .map_err(perr)?;
            }
            Ok(total)
        })
    }
}

impl Sqlite {
    /// Keeps each crontab owner's runs within `budget` bytes of stored text (output tails,
    /// reasons, assertions, plus a fixed cost per row), dropping that owner's oldest runs first.
    /// `owner_of` maps a job ID to its owner (`None`: unknown, e.g. a job no longer loaded;
    /// those share one budget). Root's runs are never dropped here. Root keeps the journal, so
    /// without this one user's chatty jobs could fill /var past every quota (the files are
    /// root's) and push everyone else's history out. Returns how many runs were dropped.
    pub fn prune_owner_bytes(
        &self,
        budget: u64,
        owner_of: &dyn Fn(&str) -> Option<String>,
    ) -> Result<usize, Error> {
        if budget == 0 {
            return Ok(0);
        }
        /// What a row costs beyond its text (ids, times, index entries).
        const ROW: u64 = 200;
        self.with(|c| {
            let perr = |e: rusqlite::Error| msg(format!("journal: prune: {e}"));
            let mut stmt = c
                .prepare(
                    "SELECT id, job_id, length(CAST(stdout_tail AS BLOB)) + length(CAST(stderr_tail AS BLOB))
                       + length(CAST(reason AS BLOB)) + length(CAST(assertions AS BLOB))
                     FROM runs ORDER BY started DESC, id DESC",
                )
                .map_err(perr)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
                })
                .map_err(perr)?;
            let mut owners: HashMap<String, Option<String>> = HashMap::new();
            let mut used: HashMap<Option<String>, u64> = HashMap::new();
            let mut drop = Vec::new();
            for row in rows {
                let (id, job, n) = row.map_err(perr)?;
                let owner = owners
                    .entry(job)
                    .or_insert_with_key(|j| owner_of(j))
                    .clone();
                if owner.as_deref() == Some("root") {
                    continue;
                }
                let u = used.entry(owner).or_default();
                *u += u64::try_from(n).unwrap_or(0) + ROW;
                if *u > budget {
                    drop.push(id);
                }
            }
            drop_runs(c, &drop).map_err(perr)
        })
    }
}

/// Deletes the runs with these IDs, in batches; returns how many.
fn drop_runs(c: &Connection, ids: &[String]) -> rusqlite::Result<usize> {
    let mut n = 0;
    for chunk in ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        n += c.execute(
            &format!("DELETE FROM runs WHERE id IN ({marks})"),
            params_from_iter(chunk.iter()),
        )?;
    }
    Ok(n)
}

impl JobLister for Sqlite {
    fn jobs(&self) -> Result<Vec<JobSummary>, Error> {
        self.with(|c| {
            let jerr = |e: rusqlite::Error| msg(format!("journal: jobs: {e}"));
            let mut stmt = c
                .prepare("SELECT job_id, COUNT(*) FROM runs GROUP BY job_id ORDER BY job_id")
                .map_err(jerr)?;
            let ids = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(jerr)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(jerr)?;
            let mut out = Vec::new();
            for (job_id, n) in ids {
                let one = |only_failed| {
                    query_runs(
                        c,
                        &Query {
                            job_id: job_id.clone(),
                            only_failed,
                            limit: 1,
                            ..Query::default()
                        },
                    )
                    .map(|v| v.into_iter().next())
                };
                let last = one(false)?;
                let last_failure = one(true)?;
                out.push(JobSummary {
                    job_id: job_id.clone(),
                    runs: n as usize,
                    last,
                    last_failure,
                });
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests;
