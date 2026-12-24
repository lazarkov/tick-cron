//! Runs one job: environment profile, timeout, overlap lock, retries, output capture.
//! Port of the Go package `internal/executor`.
//!
//! Jobs run as `SHELL -c COMMAND` in their own process group, in a cron-like environment
//! ([`cron_env`]). A timeout or cancellation sends SIGTERM to the whole group, then SIGKILL after
//! [`Local::kill_grace`]. With [`Spec::lock`], a non-blocking `flock` on a per-job file skips a
//! run whose previous run still holds it. Failed and timed-out attempts are retried with
//! exponential backoff. Output is captured in capped [`Tail`] buffers. With a [`Mailer`] set on
//! [`Local`], a run's output is mailed as cron does with `MAILTO` (see [`mail`]).
//!
//! `unsafe` is denied crate-wide except in the small `privdrop` module (Linux user switching
//! and the SELinux exec context in `pre_exec` closures).
#![deny(unsafe_code)]

pub mod accounts;
mod alloc;
pub mod cgroup;
pub mod context;
mod env;
pub mod helper;
mod lock;
pub mod mail;
mod privdrop;
pub mod proc;
pub mod selinux;
pub mod supervise;
mod tail;

pub use alloc::{clean_file_mappings, limit_malloc_arenas, release_free_memory};
pub use context::{Context, ContextError};
pub use env::{
    Account, CRON_PATH, CRON_SHELL, cron_env, current_account, env_list, env_map, lookup_account,
    process_env,
};
pub use lock::{LockError, LockGuard, acquire_lock, hex, lock_path};
pub use mail::{MailWhen, Mailer};
pub use supervise::adopt_orphans;
use supervise::{Limits, Pipes, supervise};
pub use tail::Tail;

use jiff::Timestamp;
use proc::WaitError;
use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tick_api::{Run, RunStatus};
use tick_assert::go;

/// The per-stream tail size when [`Spec::max_output`] is 0.
pub const DEFAULT_MAX_OUTPUT: usize = 64 << 10;

/// Caps the exponential retry backoff.
pub const MAX_BACKOFF: Duration = Duration::from_secs(3600);

const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(5);
const DEFAULT_WAIT_DELAY: Duration = Duration::from_secs(5);

/// A live output sink (e.g. the terminal, so `tick exec` stays transparent).
#[derive(Clone)]
pub struct Output(pub Arc<Mutex<dyn Write + Send>>);

impl Output {
    /// Wraps a writer.
    pub fn new<W: Write + Send + 'static>(w: W) -> Output {
        Output(Arc::new(Mutex::new(w)))
    }

    fn write_all(&self, b: &[u8]) -> std::io::Result<()> {
        let mut w = self.0.lock().unwrap_or_else(|p| p.into_inner());
        w.write_all(b)?;
        w.flush()
    }
}

impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Output")
    }
}

/// An in-memory, shareable writer (for capturing output in tests and commands).
#[derive(Clone, Default, Debug)]
pub struct SharedBuf(pub Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    /// A new empty buffer.
    pub fn new() -> SharedBuf {
        SharedBuf::default()
    }

    /// The bytes written so far, as lossy UTF-8.
    pub fn contents(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|p| p.into_inner())).into_owned()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Everything needed to run a job once (possibly with retries).
#[derive(Clone, Debug, Default)]
pub struct Spec {
    /// Shared with the scheduler's job and planner entries: one copy per job.
    pub job_id: Arc<str>,
    pub command: String,
    pub stdin: String,
    /// Default: `env["SHELL"]`, else `/bin/sh`.
    pub shell: String,
    /// The cron-style environment (not the caller's); `None` = [`cron_env`] for the current user.
    /// Shared: the jobs of one crontab owner usually have the same environment.
    pub env: Option<Arc<BTreeMap<String, String>>>,
    /// Working directory, default the user's home (`env["HOME"]`), else `/`.
    pub dir: String,
    /// Zero = none.
    pub timeout: Duration,
    pub retries: u32,
    pub backoff: Duration,
    /// Skip if a previous run of `job_id` still holds the lock.
    pub lock: bool,
    /// Where lock files live (`None`: `$TMPDIR/tick-locks`). Shared by the jobs of a crontab.
    pub lock_dir: Option<Arc<Path>>,
    /// Bytes kept per stream (tail), default [`DEFAULT_MAX_OUTPUT`].
    pub max_output: usize,
    /// Runs the job as this account (system crontab user column). Switching users needs root;
    /// empty or the current user runs as the current process.
    pub user: Arc<str>,
    /// `expect.*` annotations, evaluated after each attempt (see `tick_assert`).
    pub expect: BTreeMap<String, String>,
    /// When the run's output is mailed (the `mail=` annotation). Only matters if the executor
    /// has a [`Mailer`]; default [`MailWhen::Output`], cron's behaviour.
    pub mail: MailWhen,
    /// The crontab file the job comes from (shared by its jobs), for its SELinux context (see
    /// [`selinux`]). `None` (`tick exec`, tests): no SELinux context is set.
    pub origin: Option<Arc<selinux::Origin>>,
    /// Also receive the live output, if set.
    pub stdout: Option<Output>,
    pub stderr: Option<Output>,
}

/// Runs jobs.
pub trait Executor: Send + Sync {
    /// Runs `s` for the fire time `scheduled` and returns the final attempt.
    fn run(&self, ctx: &Context, s: &Spec, scheduled: Timestamp) -> Run;
}

/// A clock function.
pub type NowFn = Arc<dyn Fn() -> Timestamp + Send + Sync>;
/// Waits between retries; returns the context error if canceled.
pub type SleepFn = Arc<dyn Fn(&Context, Duration) -> Result<(), ContextError> + Send + Sync>;
/// Receives runs (attempts, starts).
pub type RunHook = Arc<dyn Fn(&Run) + Send + Sync>;

/// Executes jobs as child processes on this host. `Local::default()` is usable.
#[derive(Clone, Default)]
pub struct Local {
    /// Recorded in every run; default the host name.
    pub host: String,
    /// The clock (default `Timestamp::now`). Durations of the process itself use real timers.
    pub now: Option<NowFn>,
    /// Waits between retries (default: a timer that honors the context). Tests replace it.
    pub sleep: Option<SleepFn>,
    /// Called with each attempt that failed and will be retried, so callers can journal every
    /// attempt. The final attempt is `run`'s return value and is not passed here.
    pub on_attempt: Option<RunHook>,
    /// Called with a "started" run right after each attempt's process starts; the finished
    /// attempt reuses the same ID, so a journal upsert replaces it.
    pub on_start: Option<RunHook>,
    /// How long a timed-out process group gets between SIGTERM and SIGKILL (default 5s).
    pub kill_grace: Duration,
    /// How long to wait for output pipes held open by background grandchildren after the shell
    /// itself has exited (default 5s).
    pub wait_delay: Duration,
    /// Mails each run's output as cron does with `MAILTO` (see [`mail`]). `None` (the default)
    /// mails nothing: only `tick run` sets it, since `tick exec` runs under a cron that mails.
    pub mailer: Option<Arc<Mailer>>,
    /// Receives what the executor itself has to report outside a run: the SELinux problems a
    /// permissive host lets through.
    pub log: Option<Arc<OnceLog>>,
}

/// A log that passes each distinct message on once (a job that runs every minute on a
/// permissive host must not log the same SELinux warning every minute).
pub struct OnceLog {
    hook: mail::LogHook,
    seen: Mutex<std::collections::HashSet<String>>,
}

impl OnceLog {
    /// The most distinct messages remembered; later new ones are dropped.
    pub const MAX: usize = 10_000;

    pub fn new(hook: mail::LogHook) -> Arc<OnceLog> {
        Arc::new(OnceLog {
            hook,
            seen: Mutex::default(),
        })
    }

    /// Logs `msg` unless it was logged before.
    pub fn log(&self, msg: &str) {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        if seen.len() < Self::MAX && seen.insert(msg.to_string()) {
            drop(seen);
            (self.hook)(msg);
        }
    }
}

/// The host name of this machine (empty if unknown).
pub fn hostname() -> String {
    nix::unistd::gethostname()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Whether this process runs as root (effective uid 0).
/// Root's default lock directory (beside its journal in /var/lib/tick).
pub const ROOT_LOCK_DIR: &str = "/var/lib/tick/locks";

pub fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// A random, roughly time-ordered run ID.
pub fn new_run_id(t: Timestamp) -> String {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        // No entropy source: fall back to a process-local counter mixed with the time.
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ^ (std::process::id() as u64) << 32;
        b = n.to_be_bytes();
    }
    let nanos = t.as_nanosecond() as i64;
    let ts = if nanos < 0 {
        format!("-{:x}", nanos.unsigned_abs())
    } else {
        format!("{nanos:x}")
    };
    format!("{ts}-{}", hex(&b))
}

/// An empty run for `job_id` on `host`, started at the Unix epoch.
pub fn blank_run(job_id: &str, host: &str) -> Run {
    Run {
        id: String::new(),
        job_id: job_id.to_string(),
        host: host.to_string(),
        scheduled: None,
        started: Timestamp::UNIX_EPOCH,
        finished: None,
        status: RunStatus::Started,
        exit_code: 0,
        attempt: 0,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    }
}

/// `base · 2^(attempt-1)`, capped at [`MAX_BACKOFF`].
pub fn backoff(base: Duration, attempt: u32) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let mut d = base;
    for _ in 1..attempt {
        d = d.saturating_mul(2);
        if d >= MAX_BACKOFF {
            return MAX_BACKOFF;
        }
    }
    d
}

/// Fills in the defaults of a spec (environment, shell, directory, output cap, lock dir).
pub fn with_defaults(mut s: Spec) -> Spec {
    let env = s
        .env
        .get_or_insert_with(|| Arc::new(cron_env(&current_account(), &BTreeMap::new())));
    if s.shell.is_empty() {
        s.shell = env.get("SHELL").cloned().unwrap_or_default();
    }
    if s.shell.is_empty() {
        s.shell = "/bin/sh".to_string();
    }
    if s.dir.is_empty() {
        s.dir = env.get("HOME").cloned().unwrap_or_default();
    }
    if s.dir.is_empty() {
        s.dir = "/".to_string();
    }
    if s.max_output == 0 {
        s.max_output = DEFAULT_MAX_OUTPUT;
    }
    if s.lock_dir.is_none() {
        // Root never defaults to $TMPDIR, a directory every user can write to.
        s.lock_dir = Some(if is_root() {
            Path::new(ROOT_LOCK_DIR).into()
        } else {
            std::env::temp_dir().join("tick-locks").into()
        });
    }
    s
}

/// The last non-empty line of `s`, trimmed and cut to 200 bytes (at a character boundary).
pub fn last_line(s: &str) -> String {
    let mut s = s.trim();
    if let Some(i) = s.rfind('\n') {
        s = s[i + 1..].trim();
    }
    if s.len() > 200 {
        let mut cut = 200;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        return format!("{}…", &s[..cut]);
    }
    s.to_string()
}

/// How waiting for the process ended.
struct Waited {
    pub(crate) status: Option<ExitStatus>,
    pub(crate) err: Option<WaitError>,
}

impl Executor for Local {
    /// Executes `s`, retrying failed attempts, and always returns a fully filled run: ID, job
    /// ID, host, scheduled, started, finished, status, exit code, attempt, and a reason for
    /// anything other than success.
    fn run(&self, ctx: &Context, spec: &Spec, scheduled: Timestamp) -> Run {
        let s = with_defaults(spec.clone());
        mail::take_output(); // nothing left over from an earlier run on this thread
        let r = self.run_spec(ctx, &s, scheduled);
        // After the lock is released, and only queued (sendmail runs on the mailer's own
        // thread): a slow MTA must neither delay the run's record nor look like overlap.
        if let Some(m) = &self.mailer {
            m.deliver(&s, &r, &r.host, mail::take_output().as_deref());
        }
        r
    }
}

impl Local {
    /// [`Executor::run`] for a spec with defaults filled in, without mailing.
    fn run_spec(&self, ctx: &Context, s: &Spec, scheduled: Timestamp) -> Run {
        let mut base = blank_run(&s.job_id, &self.host_name());
        base.scheduled = Some(scheduled);
        base.attempt = 1;

        if s.command.is_empty() {
            return self.finish_early(base, RunStatus::Failed, "empty command".to_string());
        }
        let _guard = if s.lock {
            let path = lock_path(s.lock_dir.as_deref().unwrap_or(Path::new("")), &s.job_id);
            match acquire_lock(&path) {
                Ok(g) => Some(g),
                Err(LockError::Held) => {
                    let why = format!(
                        "overlap: previous run of {} still holds lock {}",
                        go::quote(&s.job_id),
                        path.display()
                    );
                    return self.finish_early(base, RunStatus::Skipped, why);
                }
                Err(LockError::Io(e)) => {
                    return self.finish_early(base, RunStatus::Failed, format!("lock: {e}"));
                }
            }
        } else {
            None
        };

        let max_attempts = s.retries.saturating_add(1);
        let mut attempt = 1;
        loop {
            let mut r = self.attempt(ctx, s, &base, attempt);
            let retryable = matches!(r.status, RunStatus::Failed | RunStatus::TimedOut);
            if !retryable || attempt >= max_attempts || ctx.is_done() {
                if attempt > 1 {
                    r.reason = format!("{} (attempt {attempt} of {max_attempts})", r.reason)
                        .trim()
                        .to_string();
                }
                return r;
            }
            let wait = backoff(s.backoff, attempt);
            let reason = r.reason.clone();
            r.reason = format!(
                "{reason} (attempt {attempt} of {max_attempts}, retrying in {})",
                go::format_duration(wait)
            );
            if let Some(h) = &self.on_attempt {
                h(&r);
            }
            if !wait.is_zero()
                && let Err(e) = self.sleep(ctx, wait)
            {
                // Same ID as the record passed to on_attempt: a journal upsert replaces it.
                r.reason =
                    format!("{reason} (attempt {attempt} of {max_attempts}; retry canceled: {e})");
                return r;
            }
            attempt += 1;
        }
    }
}

impl Local {
    fn now(&self) -> Timestamp {
        self.now.as_ref().map_or_else(Timestamp::now, |f| f())
    }

    fn host_name(&self) -> String {
        if self.host.is_empty() {
            hostname()
        } else {
            self.host.clone()
        }
    }

    /// Waits `d` between retries (the injected sleeper, or a timer that honors `ctx`).
    pub fn sleep(&self, ctx: &Context, d: Duration) -> Result<(), ContextError> {
        match &self.sleep {
            Some(f) => f(ctx, d),
            None => ctx.sleep(d),
        }
    }

    fn finish_early(&self, mut base: Run, st: RunStatus, reason: String) -> Run {
        let now = self.now();
        base.id = new_run_id(now);
        base.started = now;
        base.finished = Some(now);
        base.status = st;
        base.reason = reason;
        if st == RunStatus::Failed {
            base.exit_code = -1;
        }
        base
    }

    fn fail_attempt(&self, mut r: Run, reason: String) -> Run {
        r.finished = Some(self.now());
        r.status = RunStatus::Failed;
        r.exit_code = -1;
        r.reason = reason;
        r
    }

    fn attempt(&self, ctx: &Context, s: &Spec, base: &Run, attempt: u32) -> Run {
        let mut r = base.clone();
        r.attempt = attempt;
        r.started = self.now();
        r.id = new_run_id(r.started);

        let stdout = Tail::new(s.max_output);
        let stderr = Tail::new(s.max_output);
        // Both streams in arrival order, only for a run that will be mailed (see `mail`).
        let both = mail::Combined::start(self.mailer.as_deref(), s);
        let mut cmd = Command::new(&s.shell);
        cmd.arg("-c")
            .arg(&s.command)
            .env_clear()
            .envs(s.env.iter().flat_map(|e| e.iter()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let cred = match proc::credential_for(&s.user) {
            Err(e) => return self.fail_attempt(r, e),
            Ok(c) => c,
        };
        if cred.is_some()
            && let Err(e) = accounts::check(&s.user)
        {
            // What cron's PAM account stack (pam_unix) refuses, even without PAM.
            return self.fail_attempt(r, e);
        }
        // The SELinux context cronie would give the job (feature `selinux`; nothing otherwise).
        let sel = match selinux::for_job(s) {
            Ok(d) => d,
            Err(e) => return self.fail_attempt(r, e),
        };
        if let Some(log) = &self.log {
            for w in &sel.warnings {
                log.log(&format!("{}: {w}", s.job_id));
            }
        }
        // With PAM, a wrapper process opens the session and starts the job (see helper::pam).
        #[cfg(all(feature = "pam", target_os = "linux"))]
        let mut pam_status = None;
        #[cfg(all(feature = "pam", target_os = "linux"))]
        let pam = cred.is_some() && helper::pam_enabled();
        #[cfg(all(feature = "pam", target_os = "linux"))]
        if pam {
            match helper::pam::command(s, &s.user, &sel) {
                Ok((c, pipes)) => {
                    cmd = c;
                    cmd.stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    pam_status = Some(pipes);
                }
                Err(e) => return self.fail_attempt(r, format!("start: pam: {e}")),
            }
        }
        proc::set_process_group(&mut cmd);
        #[cfg(not(all(feature = "pam", target_os = "linux")))]
        let pam = false;
        // A PAM wrapper sets it on the job it starts; the wrapper itself keeps the agent's.
        if !pam && let Err(e) = proc::set_exec_context(&mut cmd, &sel) {
            return self.fail_attempt(r, e);
        }
        // Another user's run: a cgroup of its own (a timeout kills all of it, `setsid` or not)
        // and that user's process cap. Registered before the user switch, which it needs root for.
        let cgroup = match &cred {
            Some(c) => match cgroup::prepare(&mut cmd, c.uid) {
                Ok(slot) => slot,
                Err(e) => return self.fail_attempt(r, e),
            },
            None => None,
        };
        match &cred {
            // With PAM the wrapper switches users itself, after opening the session as root.
            Some(_) if pam => {}
            // The directory (the user's HOME, which the crontab may set) is entered as the
            // user, after the switch, as cron does: never resolved with root's rights.
            Some(cred) => proc::apply_credential_in(&mut cmd, cred, Path::new(&s.dir)),
            None => {
                cmd.current_dir(&s.dir);
            }
        }
        let spawned = supervise::spawn(&mut cmd);
        // The wrapper has its copy of the status pipe; ours must close so reading ends.
        #[cfg(all(feature = "pam", target_os = "linux"))]
        let pam_status = pam_status.map(helper::pam::Prepared::spawned);
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let mut why = format!("start: fork/exec {}: {}", s.shell, proc::io_error(&e));
                if let Some(c) = &sel.context {
                    why = format!("{why} (SELinux exec context {c})");
                }
                return self.fail_attempt(r, why);
            }
        };
        if let Some(h) = &self.on_start {
            let mut st = r.clone();
            st.status = RunStatus::Started;
            h(&st);
        }
        let wait_delay = if self.wait_delay.is_zero() {
            DEFAULT_WAIT_DELAY
        } else {
            self.wait_delay
        };
        let kill_grace = if self.kill_grace.is_zero() {
            DEFAULT_KILL_GRACE
        } else {
            self.kill_grace
        };
        let (waited, timed_out, canceled) = supervise(
            &mut child,
            Pipes {
                stdin: s.stdin.as_bytes(),
                out: (&stdout, s.stdout.as_ref()),
                err: (&stderr, s.stderr.as_ref()),
                both: both.tail(),
            },
            ctx,
            Limits {
                timeout: (!s.timeout.is_zero()).then(|| Instant::now() + s.timeout),
                wait_delay,
                kill_grace,
                cgroup,
            },
        );
        r.finished = Some(self.now());
        r.stdout_tail = stdout.to_string();
        r.stderr_tail = stderr.to_string();
        #[cfg(all(feature = "pam", target_os = "linux"))]
        if let Some(why) = pam_status.and_then(helper::pam::read_status) {
            // PAM refused (or the job could not start): the wrapper's exit status is not the job's.
            return self.fail_attempt(r, why);
        }
        let (code, reason) = proc::exit_info(waited.status, waited.err.as_ref());
        r.exit_code = code;
        r.reason = reason;

        if timed_out {
            r.status = RunStatus::TimedOut;
            r.reason = format!(
                "timed out after {}; process group killed ({})",
                go::format_duration(s.timeout),
                r.reason
            );
        } else if canceled {
            r.status = RunStatus::Failed;
            let e = ctx.err().unwrap_or(ContextError::Canceled);
            r.reason = format!("canceled ({e}); process group killed ({})", r.reason);
        } else if r.exit_code == 0 {
            r.status = RunStatus::Succeeded;
            r.reason.clear();
        } else {
            r.status = RunStatus::Failed;
            let line = last_line(&r.stderr_tail);
            if !line.is_empty() {
                r.reason = format!("{}: {line}", r.reason);
            }
        }
        if !timed_out && !canceled && !s.expect.is_empty() {
            match &cred {
                // expect.file is checked with the job user's rights, not root's.
                Some(c) => tick_assert::apply_with(&mut r, &s.expect, self.now(), &|p| {
                    helper::newest_match_as(&s.user, c, p)
                }),
                None => tick_assert::apply(&mut r, &s.expect, self.now()),
            }
        }
        r
    }
}

#[cfg(test)]
mod tests;
