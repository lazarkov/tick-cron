//! Mails a job's output the way cron does with `MAILTO`, so crontabs that rely on cron mail keep
//! working under `tick run`.
//!
//! The rules follow Debian's cron 3.0 (`do_command.c`), with cronie's `MAILFROM`:
//!
//! - A run that printed anything (stdout or stderr) is mailed; a silent run is not.
//! - `MAILTO=""` turns mail off. `MAILTO` unset mails the job's user (the crontab owner).
//!   `MAILTO` may list several comma-separated addresses.
//! - The message goes to `/usr/sbin/sendmail -FCronDaemon -i -B8BITMIME -oem <recipients>`
//!   (plus `-f <MAILFROM>` when set), run as the job's user with the job's environment.
//! - Headers: `From: root (Cron Daemon)` (or `"(Cron Daemon)" <MAILFROM>`), `To:`,
//!   `Subject: Cron <user@host> command`, `MIME-Version`, `Content-Type: text/plain;
//!   charset=UTF-8`, `Content-Transfer-Encoding: 8bit`, `Precedence: bulk` and
//!   `Auto-Submitted: auto-generated` (as cronie adds, so vacation responders stay quiet),
//!   then one `X-Cron-Env: <K=V>` line per job variable.
//! - As cron's `safe_p` does, addresses with characters other than letters, digits and
//!   `@!:%-.,_+` (or starting with anything but a letter or digit) are refused, so a crontab
//!   variable can never smuggle an option or a header into sendmail.
//!
//! Where Tick differs, it has to:
//!
//! - Like cron, the mail holds stdout and stderr interleaved in the order the job wrote them
//!   (as the executor read them from the two pipes; cron shares one pipe, so bytes written to
//!   both within the same instant may come out stdout first). Tick keeps the last
//!   [`crate::Spec::max_output`] bytes of that mixed output, not everything, preceded by a
//!   `[tick: ...]` line when its head was dropped. This third tail is only kept for runs that
//!   will be mailed; the journal keeps stdout and stderr apart, as always. (A run without it,
//!   e.g. one composed in a test, is mailed as stdout's tail, then stderr's.)
//! - The `mail=` annotation ([`MailWhen`]) can restrict mail to failed runs or turn it off.
//! - A run that did not succeed (exit code, timeout, failed assertion) gets a closing
//!   `[tick: failed: <reason>]` line, since a timeout or assertion is otherwise invisible.
//! - With retries, one mail is sent per run, for its final attempt.
//! - A missing or failing sendmail is logged (once per distinct error) and never fails the job.
//! - Mail is sent in the background, by one worker thread with a queue of [`QUEUE`] messages,
//!   so a slow MTA never delays a run's journal record or the job's next run. A message that
//!   finds the queue full is logged and dropped; at shutdown ([`Mailer::shutdown`]) queued
//!   mail gets a few seconds ([`SHUTDOWN_GRACE`]) to go out.
use crate::{Spec, Tail, proc};
use crossbeam_channel::{Sender, TrySendError};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tick_api::{Run, RunStatus};

/// Where cron (and every MTA's compatibility wrapper) puts sendmail.
pub const SENDMAIL: &str = "/usr/sbin/sendmail";

/// How long sendmail may take to accept one message before it is killed: a wedged MTA must not
/// hold the job (and its next run) forever.
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// How many messages may wait for sendmail; more are dropped (and logged).
pub const QUEUE: usize = 64;

/// How long [`Mailer::shutdown`] waits for queued mail by default (`tick run` on stop).
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// The `From:` header cron writes when `MAILFROM` is not set.
const DEFAULT_FROM: &str = "root (Cron Daemon)";

/// Distinct errors remembered for de-duplication; beyond this, errors are logged again rather
/// than letting the set grow without bound.
const MAX_REPORTED: usize = 64;

/// How much of sendmail's stderr goes into a log line.
const MAX_STDERR: u64 = 1024;

/// When a job's output is mailed (the `mail=` annotation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MailWhen {
    /// Whenever the run printed something: cron's behaviour, and the default.
    #[default]
    Output,
    /// Only when the run failed or timed out, with or without output: for chatty jobs whose
    /// owners only want to hear about trouble.
    Failure,
    /// Never: the journal and the control plane are enough.
    Never,
}

impl MailWhen {
    /// Parses an annotation value (`output`, `failure`, `never`).
    pub fn parse(v: &str) -> Option<MailWhen> {
        match v {
            "output" => Some(MailWhen::Output),
            "failure" => Some(MailWhen::Failure),
            "never" => Some(MailWhen::Never),
            _ => None,
        }
    }

    /// The annotation value.
    pub fn as_str(self) -> &'static str {
        match self {
            MailWhen::Output => "output",
            MailWhen::Failure => "failure",
            MailWhen::Never => "never",
        }
    }
}

impl fmt::Display for MailWhen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One message ready for sendmail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Envelope recipients, one sendmail argument each.
    pub recipients: Vec<String>,
    /// `MAILFROM`, if set: the envelope sender (`-f`) and the `From:` address.
    pub from: Option<String>,
    /// Headers, a blank line, then the body (LF line endings; sendmail -i converts).
    pub data: Vec<u8>,
}

impl Message {
    /// sendmail's arguments: Debian cron's `-FCronDaemon -i -B8BITMIME -oem`, then `-f FROM`
    /// if `MAILFROM` is set, then the recipients.
    pub fn sendmail_args(&self) -> Vec<String> {
        let mut a: Vec<String> = ["-FCronDaemon", "-i", "-B8BITMIME", "-oem"]
            .map(String::from)
            .into();
        if let Some(f) = &self.from {
            a.push("-f".to_string());
            a.push(f.clone());
        }
        a.extend(self.recipients.iter().cloned());
        a
    }
}

/// Cron's `safe_p`: printable ASCII letters and digits, plus `@!:%-.,_+` after the first
/// character. This keeps `MAILTO` from turning into a sendmail option (`-oQ/tmp`) or a header.
pub fn safe_address(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphanumeric() || (i > 0 && "@!:%-.,_+".contains(c)))
}

/// The recipients for a job whose environment has `mailto` (`MAILTO`) and that runs as `user`.
/// Empty means "do not mail": `MAILTO=""`, or `MAILTO` unset and no user known. Addresses are
/// split on commas and trimmed (cron passes the string to sendmail as is, which splits it the
/// same way). An unsafe address is an error, and nothing is mailed, as in cron.
pub fn recipients(mailto: Option<&str>, user: &str) -> Result<Vec<String>, String> {
    let list = match mailto {
        Some(m) => m,
        None if user.is_empty() => return Ok(Vec::new()),
        None => user,
    };
    let out: Vec<String> = list
        .split(',')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(String::from)
        .collect();
    if let Some(bad) = out.iter().find(|a| !safe_address(a)) {
        return Err(format!(
            "MAILTO address {} is unsafe; not mailing",
            tick_assert::go::quote(bad)
        ));
    }
    Ok(out)
}

/// The account a spec runs as: `Spec::user`, else the environment's `LOGNAME`/`USER`.
fn job_user<'a>(s: &'a Spec, env: &'a BTreeMap<String, String>) -> &'a str {
    if !s.user.is_empty() {
        return &s.user;
    }
    ["LOGNAME", "USER"]
        .iter()
        .find_map(|k| env.get(*k).filter(|v| !v.is_empty()))
        .map_or("", String::as_str)
}

/// Whether a run counts as failed for `mail=failure`.
fn failed(r: &Run) -> bool {
    matches!(r.status, RunStatus::Failed | RunStatus::TimedOut)
}

/// A header value on one line (a command or variable can never add a header).
fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

/// The mail body: `both` (stdout and stderr interleaved, as a [`Tail`] formats it) when given,
/// else stdout's tail, then stderr's; each with a note when its head was dropped, and a closing
/// note when the run did not succeed.
pub fn body(r: &Run, max_output: usize, both: Option<&str>) -> String {
    let mut out = String::new();
    let sections = match both {
        Some(b) => vec![("output", b)],
        None => vec![("stdout", &*r.stdout_tail), ("stderr", &*r.stderr_tail)],
    };
    for (name, tail) in sections {
        if tail.is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let (dropped, kept) = crate::tail::split_marker(tail);
        if let Some(n) = dropped {
            out.push_str(&format!(
                "[tick: {name} truncated: the first {n} bytes were dropped; \
                 the last {max_output} bytes follow]\n"
            ));
        }
        out.push_str(kept);
    }
    if failed(r) {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let what = if r.status == RunStatus::TimedOut {
            "timed out"
        } else {
            "failed"
        };
        let reason = if r.reason.is_empty() {
            String::new()
        } else {
            format!(": {}", one_line(&r.reason))
        };
        out.push_str(&format!("[tick: {what}{reason}]\n"));
    }
    out
}

/// Builds the message for a finished run of `s` (a spec with defaults filled in) on `host`, or
/// `None` when nothing is to be mailed: `mail=never`, no output (or, with `mail=failure`, no
/// failure), or `MAILTO=""`. `both` is the run's interleaved output, if it was kept (see
/// [`body`]). An unsafe `MAILTO`/`MAILFROM` is an error.
pub fn compose(
    s: &Spec,
    r: &Run,
    host: &str,
    both: Option<&str>,
) -> Result<Option<Message>, String> {
    let has_output = !r.stdout_tail.is_empty() || !r.stderr_tail.is_empty();
    let wanted = match s.mail {
        MailWhen::Output => has_output,
        MailWhen::Failure => failed(r),
        MailWhen::Never => false,
    };
    if !wanted || r.status == RunStatus::Started {
        return Ok(None);
    }
    let empty = BTreeMap::new();
    let env = s.env.as_deref().unwrap_or(&empty);
    let user = job_user(s, env);
    let to = recipients(env.get("MAILTO").map(String::as_str), user)?;
    if to.is_empty() {
        return Ok(None);
    }
    let from = match env.get("MAILFROM").map(|f| f.trim()) {
        Some(f) if !f.is_empty() => {
            if !safe_address(f) {
                return Err(format!(
                    "MAILFROM address {} is unsafe; not mailing",
                    tick_assert::go::quote(f)
                ));
            }
            Some(f.to_string())
        }
        _ => None,
    };
    let short_host = host.split('.').next().unwrap_or(host);
    let mut m = String::new();
    match &from {
        Some(f) => m.push_str(&format!("From: \"(Cron Daemon)\" <{f}>\n")),
        None => m.push_str(&format!("From: {DEFAULT_FROM}\n")),
    }
    m.push_str(&format!("To: {}\n", to.join(", ")));
    m.push_str(&format!(
        "Subject: Cron <{user}@{short_host}> {}\n",
        one_line(&s.command)
    ));
    m.push_str("MIME-Version: 1.0\n");
    m.push_str("Content-Type: text/plain; charset=UTF-8\n");
    m.push_str("Content-Transfer-Encoding: 8bit\n");
    m.push_str("Precedence: bulk\n");
    m.push_str("Auto-Submitted: auto-generated\n");
    for (k, v) in env {
        m.push_str(&format!("X-Cron-Env: <{}={}>\n", one_line(k), one_line(v)));
    }
    m.push('\n');
    let max = if s.max_output == 0 {
        crate::DEFAULT_MAX_OUTPUT
    } else {
        s.max_output
    };
    m.push_str(&body(r, max, both.filter(|b| !b.is_empty())));
    Ok(Some(Message {
        recipients: to,
        from,
        data: m.into_bytes(),
    }))
}

/// Receives the mailer's log lines (sendmail missing or failing).
pub type LogHook = Arc<dyn Fn(&str) + Send + Sync>;

thread_local! {
    /// The interleaved output of the last attempt run on this thread, left by [`Combined`] for
    /// [`take_output`]: an attempt and the mail of its run happen on the same thread.
    static LAST_OUTPUT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The interleaved stdout and stderr of one attempt, kept only when its run will be mailed (no
/// mailer, `mail=never` or `MAILTO=""` cost nothing). Dropped at the end of the attempt, it
/// leaves its content for [`take_output`], so a run mails its final attempt's output.
pub(crate) struct Combined(Option<Tail>);

impl Combined {
    pub(crate) fn start(mailer: Option<&Mailer>, s: &Spec) -> Combined {
        Combined(
            mailer
                .filter(|m| m.wants(s))
                .map(|_| Tail::new(s.max_output)),
        )
    }

    /// The tail to feed, if the output is kept.
    pub(crate) fn tail(&self) -> Option<&Tail> {
        self.0.as_ref()
    }
}

impl Drop for Combined {
    fn drop(&mut self) {
        let out = self.0.as_ref().map(Tail::to_string);
        LAST_OUTPUT.with(|l| *l.borrow_mut() = out);
    }
}

/// Takes the interleaved output the last attempt on this thread left (see [`Combined`]).
pub(crate) fn take_output() -> Option<String> {
    LAST_OUTPUT.with(|l| l.borrow_mut().take())
}

/// One message waiting for sendmail, with what sendmail runs as.
struct Job {
    job: Arc<str>,
    env: Option<Arc<BTreeMap<String, String>>>,
    user: Arc<str>,
    msg: Message,
}

/// The background sender's state.
enum Worker {
    /// Nothing mailed yet: the thread starts with the first message.
    Idle,
    Running(Sender<Job>),
    /// [`Mailer::shutdown`] was called.
    Stopped,
}

/// Messages queued or being sent, so callers can wait for them.
#[derive(Default)]
struct Pending {
    n: Mutex<usize>,
    cv: Condvar,
}

impl Pending {
    fn lock(&self) -> std::sync::MutexGuard<'_, usize> {
        self.n.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn add(&self) {
        *self.lock() += 1;
    }

    fn done(&self) {
        let mut n = self.lock();
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.cv.notify_all();
        }
    }

    /// Waits up to `timeout` for nothing to be pending; returns what still is.
    fn wait(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        let mut n = self.lock();
        while *n > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            n = self
                .cv
                .wait_timeout(n, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        *n
    }
}

/// Sends job output with sendmail after each run (see the module docs). Only `tick run` sets
/// one on its executor: `tick exec` runs under cron, which already mails.
pub struct Mailer {
    /// The sendmail program, default [`SENDMAIL`]; tests point it at a fake.
    pub sendmail: PathBuf,
    /// How long sendmail may take, default [`DEFAULT_SEND_TIMEOUT`].
    pub timeout: Duration,
    /// Where errors go; `None` drops them.
    pub log: Option<LogHook>,
    /// How many messages may wait for sendmail, default [`QUEUE`]. These settings are read when
    /// the first message is queued.
    pub queue: usize,
    /// Errors already logged, so a missing sendmail is one line, not one per run.
    reported: Arc<Mutex<HashSet<String>>>,
    worker: Mutex<Worker>,
    pending: Arc<Pending>,
}

impl fmt::Debug for Mailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mailer")
            .field("sendmail", &self.sendmail)
            .field("timeout", &self.timeout)
            .field("queue", &self.queue)
            .finish_non_exhaustive()
    }
}

impl Mailer {
    /// A mailer using `sendmail` and logging to `log`.
    pub fn new(sendmail: impl Into<PathBuf>, log: Option<LogHook>) -> Mailer {
        Mailer {
            sendmail: sendmail.into(),
            timeout: DEFAULT_SEND_TIMEOUT,
            log,
            queue: QUEUE,
            reported: Arc::default(),
            worker: Mutex::new(Worker::Idle),
            pending: Arc::default(),
        }
    }

    /// Whether a run of `s` may be mailed at all (so its interleaved output is worth keeping):
    /// not `mail=never`, and `MAILTO` names someone.
    pub fn wants(&self, s: &Spec) -> bool {
        if s.mail == MailWhen::Never || !self.mta_installed() {
            return false;
        }
        let empty = BTreeMap::new();
        let env = s.env.as_deref().unwrap_or(&empty);
        matches!(
            recipients(env.get("MAILTO").map(String::as_str), job_user(s, env)),
            Ok(to) if !to.is_empty()
        )
    }

    /// Queues the mail for run `r` of `s` if the rules say so; `both` is its interleaved
    /// output, if kept. It returns at once: sendmail runs on the mailer's worker thread.
    /// Errors are logged, never returned: mail is a side channel and must not change the
    /// run's outcome.
    pub fn deliver(&self, s: &Spec, r: &Run, host: &str, both: Option<&str>) {
        match compose(s, r, host, both) {
            Err(e) => self.report(&s.job_id, e),
            Ok(None) => {}
            // As cron: "No MTA installed, discarding output", once.
            Ok(Some(_)) if !self.mta_installed() => self.report(
                &s.job_id,
                format!(
                    "no MTA installed ({} not found), discarding output",
                    self.sendmail.display()
                ),
            ),
            Ok(Some(msg)) => self.enqueue(Job {
                job: s.job_id.clone(),
                env: s.env.clone(),
                user: s.user.clone(),
                msg,
            }),
        }
    }

    fn enqueue(&self, j: Job) {
        let mut w = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*w, Worker::Idle) {
            match self.start() {
                Ok(tx) => *w = Worker::Running(tx),
                Err(e) => {
                    drop(w);
                    return self.report(&j.job, e);
                }
            }
        }
        let Worker::Running(tx) = &*w else {
            drop(w);
            return self.report(&j.job, "tick is stopping; message dropped".to_string());
        };
        self.pending.add();
        let why = match tx.try_send(j) {
            Ok(()) => return,
            Err(TrySendError::Full(j)) => (
                j.job,
                format!(
                    "{} message(s) already wait for sendmail; message dropped",
                    self.queue.max(1)
                ),
            ),
            Err(TrySendError::Disconnected(j)) => {
                (j.job, "the mail worker died; message dropped".to_string())
            }
        };
        drop(w);
        self.pending.done();
        self.report(&why.0, why.1);
    }

    /// Starts the worker thread that feeds queued messages to sendmail one at a time.
    fn start(&self) -> Result<Sender<Job>, String> {
        let (tx, rx) = crossbeam_channel::bounded::<Job>(self.queue.max(1));
        let (prog, timeout) = (self.sendmail.clone(), self.timeout);
        let (log, reported, pending) = (
            self.log.clone(),
            self.reported.clone(),
            self.pending.clone(),
        );
        std::thread::Builder::new()
            .name("tick-mail".into())
            .spawn(move || {
                for j in rx {
                    if let Err(e) = send_as(&prog, timeout, j.env.as_deref(), &j.user, &j.msg) {
                        report_to(log.as_ref(), &reported, &j.job, e);
                    }
                    pending.done();
                }
            })
            .map_err(|e| format!("start the mail worker: {e}"))?;
        Ok(tx)
    }

    /// Waits up to `timeout` for every queued message to be handed to sendmail (or to fail);
    /// returns whether none is left.
    pub fn flush(&self, timeout: Duration) -> bool {
        self.pending.wait(timeout) == 0
    }

    /// Stops taking mail and gives what is queued up to `grace` to go out; returns whether it
    /// all did. Mail still queued after that is logged as lost (the worker keeps trying until
    /// the process exits).
    pub fn shutdown(&self, grace: Duration) -> bool {
        *self.worker.lock().unwrap_or_else(|p| p.into_inner()) = Worker::Stopped;
        let left = self.pending.wait(grace);
        if left > 0
            && let Some(log) = &self.log
        {
            log(&format!(
                "mail: {left} message(s) not sent within {} of stopping; they may be lost",
                tick_assert::go::format_duration(grace)
            ));
        }
        left == 0
    }

    /// Pipes `m` into sendmail, run as the job's user with the job's environment, and waits up
    /// to `timeout` for it to accept the message. It runs on the calling thread.
    pub fn send(&self, s: &Spec, m: &Message) -> Result<(), String> {
        send_as(&self.sendmail, self.timeout, s.env.as_deref(), &s.user, m)
    }

    /// Logs `e` the first time it is seen.
    /// Whether the sendmail program is there, checked on each run as cron does, so installing
    /// an MTA later needs no restart. A bare name (found on PATH when run) counts as present.
    fn mta_installed(&self) -> bool {
        !self.sendmail.is_absolute() || self.sendmail.exists()
    }

    fn report(&self, job: &str, e: String) {
        report_to(self.log.as_ref(), &self.reported, job, e);
    }
}

/// [`Mailer::send`] with its settings spelled out (the worker has no `Mailer`).
fn send_as(
    sendmail: &Path,
    timeout: Duration,
    env: Option<&BTreeMap<String, String>>,
    user: &str,
    m: &Message,
) -> Result<(), String> {
    let prog = sendmail.display().to_string();
    let mut cmd = Command::new(sendmail);
    cmd.args(m.sendmail_args())
        .env_clear()
        .envs(env.iter().flat_map(|e| e.iter()))
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    proc::set_process_group(&mut cmd);
    match proc::credential_for(user) {
        Err(e) => return Err(format!("sendmail: {e}")),
        Ok(Some(cred)) => proc::apply_credential(&mut cmd, &cred),
        Ok(None) => {}
    }
    let mut child = crate::supervise::spawn(&mut cmd)
        .map_err(|e| format!("fork/exec {prog}: {}", proc::io_error(&e)))?;
    wait_for(&mut child, &prog, timeout, m)
}

/// Feeds `m` to a started sendmail and waits for it.
fn wait_for(
    child: &mut crate::supervise::Managed,
    prog: &str,
    timeout: Duration,
    m: &Message,
) -> Result<(), String> {
    // Feed stdin and drain stderr on helper threads: sendmail may read lazily, and an MTA
    // that forks a delivery process can keep either pipe open after sendmail itself exits,
    // so the caller waits on the exit, never on the pipes.
    let (wtx, wrx) = crossbeam_channel::bounded(1);
    let stdin = child.child().stdin.take();
    let data = m.data.clone();
    std::thread::spawn(move || {
        let res = stdin.map_or(Ok(()), |mut w| w.write_all(&data));
        let _ = wtx.send(res);
    });
    let (etx, erx) = crossbeam_channel::bounded(1);
    if let Some(mut e) = child.child().stderr.take() {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = e.by_ref().take(MAX_STDERR).read_to_end(&mut b);
            let _ = etx.send(b);
            let _ = std::io::copy(&mut e, &mut std::io::sink());
        });
    }

    let timeout = if timeout.is_zero() {
        DEFAULT_SEND_TIMEOUT
    } else {
        timeout
    };
    let deadline = Instant::now() + timeout;
    let mut step = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => return Err(format!("wait for {prog}: {}", proc::io_error(&e))),
        }
        if Instant::now() >= deadline {
            proc::signal_group(Some(child.id()), true);
            let _ = child.wait();
            return Err(format!(
                "{prog} did not finish within {}; killed",
                tick_assert::go::format_duration(timeout)
            ));
        }
        std::thread::sleep(step);
        step = (step * 2).min(Duration::from_millis(50));
    };
    let grace = Duration::from_millis(500);
    if !status.success() {
        let (_, why) = proc::exit_info(Some(status), None);
        let stderr = erx.recv_timeout(grace).unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("{prog}: {why}")
        } else {
            format!("{prog}: {why}: {}", one_line(stderr))
        });
    }
    if let Ok(Err(e)) = wrx.recv_timeout(grace) {
        return Err(format!("write to {prog}: {}", proc::io_error(&e)));
    }
    Ok(())
}

/// Logs `e` for `job` the first time it is seen.
fn report_to(log: Option<&LogHook>, reported: &Mutex<HashSet<String>>, job: &str, e: String) {
    let Some(log) = log else {
        return;
    };
    {
        let mut seen = reported.lock().unwrap_or_else(|p| p.into_inner());
        if seen.contains(&e) {
            return;
        }
        if seen.len() >= MAX_REPORTED {
            seen.clear();
        }
        seen.insert(e.clone());
    }
    log(&format!(
        "{job}: mail: {e} (the job itself is unaffected; repeats of this error are not logged)"
    ));
}

#[cfg(test)]
mod tests;
