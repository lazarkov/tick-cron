//! Test helpers: a small crontab parser standing in for `tick-crontab`/`tick-cronexpr`, an `App`
//! with captured I/O and an injected environment, an in-memory control plane behind the
//! [`Uplink`] trait, and a fake clock.
use crate::cmd_run::Daemon;
use crate::crontab::{Compiled, CrontabFile, CrontabParser, Diagnostic, Entry, Kind, Severity};
use crate::jobs::Source;
use crate::uplink::{Reporter, Uplink, UplinkConfig, UplinkError, UplinkFactory};
use crate::{App, SignalScope};
use crossbeam_channel::{Receiver, Sender};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tick_api::{JobSpec, Run, RunEvent, RunStatus};
use tick_assert::go;
use tick_executor::{Context, Output, SharedBuf};
use tick_scheduler::{Clock, Schedule};

// ---- crontab parser ----

/// Parses env lines, `CRON_TZ`/`TZ`, `# tick:` annotations, the user column, `%` and `@reboot`.
/// Schedules support `*`, `*/n` and `n` in the minute and hour fields; the other three must be
/// `*`.
pub struct MiniParser;

fn is_env_line(line: &str) -> Option<(String, String)> {
    let (k, v) = line.split_once('=')?;
    let k = k.trim();
    if k.is_empty()
        || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || k.starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    let v = v.trim();
    let v = v
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(v);
    Some((k.to_string(), v.to_string()))
}

fn split_percent(s: &str) -> (String, String) {
    let mut cmd = String::new();
    let mut rest: Option<String> = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let target = rest.as_mut().unwrap_or(&mut cmd);
        if c == '\\' && chars.peek() == Some(&'%') {
            target.push('%');
            chars.next();
        } else if c == '%' {
            match rest.as_mut() {
                None => rest = Some(String::new()),
                Some(r) => r.push('\n'),
            }
        } else {
            target.push(c);
        }
    }
    (cmd, rest.unwrap_or_default())
}

impl CrontabParser for MiniParser {
    fn parse(&self, data: &[u8], _path: &str, kind: Kind) -> Result<CrontabFile, String> {
        let text = std::str::from_utf8(data).map_err(|e| e.to_string())?;
        let mut f = CrontabFile::default();
        let mut tz = String::new();
        let mut ann = BTreeMap::new();
        for (i, raw) in text.lines().enumerate() {
            let n = i + 1;
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(a) = line.strip_prefix("# tick:") {
                for kv in a.split_whitespace() {
                    if let Some((k, v)) = kv.split_once('=') {
                        ann.insert(k.to_string(), v.to_string());
                    }
                }
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = is_env_line(line)
                && !line.starts_with('@')
                && !line.starts_with('*')
            {
                if k == "CRON_TZ" || k == "TZ" {
                    tz = v.clone();
                }
                f.env.insert(k, v);
                continue;
            }
            let words: Vec<&str> = line.split_whitespace().collect();
            let nsched = if line.starts_with('@') { 1 } else { 5 };
            let need = nsched + usize::from(kind == Kind::System) + 1;
            if words.len() < need {
                f.diagnostics.push(Diagnostic {
                    line: n,
                    severity: Severity::Error,
                    message: "not a job or environment line".into(),
                });
                ann.clear();
                continue;
            }
            let schedule = words[..nsched].join(" ");
            let user = if kind == Kind::System {
                words[nsched].to_string()
            } else {
                String::new()
            };
            // The command is the rest of the line after the schedule (and user) words.
            let mut rest = line;
            for _ in 0..need - 1 {
                rest = rest.trim_start();
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                rest = &rest[end..];
            }
            let (command, stdin) = split_percent(rest.trim_start());
            f.entries.push(Entry {
                line: n,
                raw: raw.to_string(),
                reboot: schedule.eq_ignore_ascii_case("@reboot"),
                schedule,
                user,
                command,
                stdin,
                env: std::sync::Arc::new(f.env.clone()),
                timezone: tz.clone(),
                annotations: std::mem::take(&mut ann),
            });
        }
        Ok(f)
    }

    fn compile(&self, schedule: &str, tz: Option<&TimeZone>) -> Result<Compiled, String> {
        if schedule.eq_ignore_ascii_case("@reboot") {
            return Ok(Compiled::Reboot);
        }
        let fields: Vec<&str> = schedule.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "invalid schedule {}: want 5 fields",
                go::quote(schedule)
            ));
        }
        let field = |s: &str, name: &str, max: u32| -> Result<Vec<bool>, String> {
            let mut set = vec![false; max as usize + 1];
            if s == "*" {
                set.iter_mut().for_each(|b| *b = true);
            } else if let Some(step) = s.strip_prefix("*/") {
                let step: usize = step
                    .parse()
                    .map_err(|_| format!("{name} field: bad step {step}"))?;
                if step == 0 {
                    return Err(format!("{name} field: zero step"));
                }
                set.iter_mut().step_by(step).for_each(|b| *b = true);
            } else {
                let v: u32 = s
                    .parse()
                    .map_err(|_| format!("{name} field: bad value {s}"))?;
                if v > max {
                    return Err(format!("{name} field: {v} out of range 0-{max}"));
                }
                set[v as usize] = true;
            }
            Ok(set)
        };
        let minutes =
            field(fields[0], "minute", 59).map_err(|e| format!("invalid schedule: {e}"))?;
        let hours = field(fields[1], "hour", 23).map_err(|e| format!("invalid schedule: {e}"))?;
        if fields[2..].iter().any(|f| *f != "*") {
            return Err("test parser: only minute and hour fields are supported".into());
        }
        Ok(Compiled::Schedule(Arc::new(MiniSchedule {
            minutes,
            hours,
            tz: tz.cloned().unwrap_or_else(tick_cronexpr::local),
        })))
    }
}

struct MiniSchedule {
    minutes: Vec<bool>,
    hours: Vec<bool>,
    tz: TimeZone,
}

impl Schedule for MiniSchedule {
    fn next(&self, after: Timestamp) -> Option<Timestamp> {
        let mut t = go::add_nanos(go::truncate(after, go::MINUTE), go::MINUTE);
        for _ in 0..(2 * 24 * 60) {
            let z = t.to_zoned(self.tz.clone());
            if self.minutes[z.minute() as usize] && self.hours[z.hour() as usize] {
                return Some(t);
            }
            t = go::add_nanos(t, go::MINUTE);
        }
        None
    }
}

// ---- control plane ----

#[derive(Default)]
pub struct CpState {
    pub down: bool,
    /// Events accepted but not yet delivered (the spool).
    pub pending: Vec<RunEvent>,
    /// Delivered runs by run ID (latest status wins, as tickd upserts).
    pub runs: BTreeMap<String, Run>,
    /// Times each "runID/status" was delivered.
    pub delivered: HashMap<String, usize>,
    /// The current inventory, by wire ID.
    pub jobs: BTreeMap<String, JobSpec>,
    pub inventory_pushes: usize,
    pub configs: Vec<UplinkConfig>,
}

/// An in-memory tickd reached through the [`Uplink`] trait.
#[derive(Clone, Default)]
pub struct FakeCp(pub Arc<Mutex<CpState>>);

impl FakeCp {
    pub fn st(&self) -> std::sync::MutexGuard<'_, CpState> {
        self.0.lock().unwrap()
    }

    pub fn set_down(&self, d: bool) {
        self.st().down = d;
    }

    /// The factory `App::uplink` uses; rejects what `tick_uplink::Client::new` rejects.
    pub fn factory(&self) -> crate::uplink::UplinkFactory {
        let cp = self.clone();
        Arc::new(move |cfg: &UplinkConfig| {
            if !(cfg.url.starts_with("http://") || cfg.url.starts_with("https://")) {
                return Err(format!(
                    "uplink: invalid server URL {}",
                    go::quote(&cfg.url)
                ));
            }
            if cfg.spool_dir.as_os_str().is_empty() {
                return Err("uplink: spool dir required".to_string());
            }
            cp.st().configs.push(cfg.clone());
            Ok(Arc::new(cp.clone()) as Arc<dyn Uplink>)
        })
    }

    /// The job's latest delivered run that is not "started".
    pub fn last_final(&self, job: &str) -> Option<Run> {
        let st = self.st();
        st.runs
            .values()
            .filter(|r| r.job_id == job && r.status != RunStatus::Started)
            .max_by_key(|r| r.started)
            .cloned()
    }

    pub fn runs_of(&self, job: &str) -> Vec<Run> {
        self.st()
            .runs
            .values()
            .filter(|r| r.job_id == job)
            .cloned()
            .collect()
    }
}

impl Uplink for FakeCp {
    fn enqueue(&self, ev: RunEvent) {
        self.st().pending.push(ev);
    }

    fn push_inventory(&self, _: &Context, jobs: &[JobSpec]) -> Result<(), UplinkError> {
        let mut st = self.st();
        if st.down {
            return Err(UplinkError::Spooled("tickd down".into()));
        }
        let mut m = BTreeMap::new();
        for j in jobs {
            if m.insert(j.id.clone(), j.clone()).is_some() {
                return Err(UplinkError::Other(format!(
                    "duplicate job id {}",
                    go::quote(&j.id)
                )));
            }
        }
        st.jobs = m;
        st.inventory_pushes += 1;
        Ok(())
    }

    fn run(&self, ctx: &Context, every: Duration) {
        loop {
            crossbeam_channel::select! {
                recv(ctx.done()) -> _ => return,
                recv(crossbeam_channel::after(every)) -> _ => { let _ = self.flush(ctx); }
            }
        }
    }

    fn flush(&self, _: &Context) -> Result<(), UplinkError> {
        let mut st = self.st();
        if st.down {
            return Err(UplinkError::Spooled("tickd down".into()));
        }
        for ev in std::mem::take(&mut st.pending) {
            *st.delivered
                .entry(format!("{}/{:?}", ev.run.id, ev.run.status))
                .or_insert(0) += 1;
            st.runs.insert(ev.run.id.clone(), ev.run);
        }
        Ok(())
    }

    fn pending(&self) -> Result<usize, String> {
        Ok(self.st().pending.len())
    }
}

// ---- app ----

/// An [`App`] with captured output.
pub struct TestApp {
    pub app: App,
    pub out: SharedBuf,
    pub err: SharedBuf,
    pub env: Arc<Mutex<HashMap<String, String>>>,
    pub cp: FakeCp,
    /// Commands see an already-canceled signal context.
    pub stopped: Arc<AtomicBool>,
    pub stdin: Arc<Mutex<std::io::Cursor<Vec<u8>>>>,
}

impl TestApp {
    pub fn new() -> TestApp {
        let (out, err) = (SharedBuf::new(), SharedBuf::new());
        let env: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let cp = FakeCp::default();
        let stopped = Arc::new(AtomicBool::new(false));
        let stdin = Arc::new(Mutex::new(std::io::Cursor::new(Vec::new())));
        let app = App {
            stdout: Output::new(out.clone()),
            stderr: Output::new(err.clone()),
            stdin: stdin.clone(),
            env: {
                let env = env.clone();
                Arc::new(move |k| env.lock().unwrap().get(k).cloned())
            },
            signals: {
                let stopped = stopped.clone();
                Arc::new(move |_| {
                    let ctx = Context::new();
                    if stopped.load(Ordering::SeqCst) {
                        ctx.cancel();
                    }
                    SignalScope::manual(ctx, crossbeam_channel::never())
                })
            },
            crontab: Arc::new(MiniParser),
            uplink: cp.factory(),
            validate: Arc::new(crate::integration::validate_main),
            next: Arc::new(crate::integration::next_main),
        };
        TestApp {
            app,
            out,
            err,
            env,
            cp,
            stopped,
            stdin,
        }
    }

    pub fn setenv(&self, k: &str, v: &str) {
        self.env
            .lock()
            .unwrap()
            .insert(k.to_string(), v.to_string());
    }

    pub fn run(&self, f: fn(&App, &[String]) -> i32, args: &[&str]) -> i32 {
        f(
            &self.app,
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    }

    /// Takes the captured stdout.
    pub fn take_out(&self) -> String {
        let s = self.out.contents();
        self.out.0.lock().unwrap().clear();
        s
    }

    pub fn err_text(&self) -> String {
        self.err.contents()
    }

    /// Points the control-plane env at the fake tickd and the journal into `dir`.
    pub fn cp_env(&self, dir: &std::path::Path) {
        self.setenv(crate::uplink::ENV_SERVER, "https://tickd.test");
        self.setenv(crate::uplink::ENV_TOKEN, "tkh_test");
        self.setenv(crate::uplink::ENV_HOST, "web1");
        self.setenv(
            tick_journal::ENV_PATH,
            &dir.join("journal.db").to_string_lossy(),
        );
    }
}

// ---- clock ----

struct Waiter {
    at: Timestamp,
    tx: Sender<Instant>,
}

/// A scheduler clock moved by the test.
pub struct FakeClock {
    state: Mutex<(Timestamp, Vec<Waiter>)>,
    slept_tx: Sender<()>,
    slept: Receiver<()>,
}

impl FakeClock {
    pub fn new(t: Timestamp) -> Arc<FakeClock> {
        let (slept_tx, slept) = crossbeam_channel::bounded(1000);
        Arc::new(FakeClock {
            state: Mutex::new((t, Vec::new())),
            slept_tx,
            slept,
        })
    }

    /// Moves the clock and fires every due timer.
    pub fn set(&self, now: Timestamp) {
        let mut st = self.state.lock().unwrap();
        st.0 = now;
        st.1.retain(|w| {
            if w.at <= now {
                let _ = w.tx.try_send(Instant::now());
                false
            } else {
                true
            }
        });
    }

    /// Waits until the scheduler loop sleeps on the clock again.
    pub fn wait_sleeping(&self) {
        self.slept
            .recv_timeout(Duration::from_secs(20))
            .expect("scheduler loop never slept");
    }

    pub fn drain_sleeps(&self) {
        while self.slept.try_recv().is_ok() {}
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        self.state.lock().unwrap().0
    }

    fn after(&self, d: Duration) -> Receiver<Instant> {
        let mut st = self.state.lock().unwrap();
        let (tx, rx) = crossbeam_channel::bounded(1);
        if d.is_zero() {
            let _ = tx.try_send(Instant::now());
        } else {
            let at = go::add_nanos(st.0, i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
            st.1.push(Waiter { at, tx });
        }
        let _ = self.slept_tx.try_send(());
        rx
    }
}

/// Polls `cond` (real time) until it holds or 20s pass.
pub fn eventually(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A UTC timestamp.
pub fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    jiff::civil::date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
}

/// A syslog excerpt with two runs of `/opt/report.sh` as the current user and one unknown
/// command, in the last hour.
pub fn shadow_log_text() -> String {
    let user = tick_executor::current_account().name;
    let t1 = go::add_nanos(
        go::truncate(
            go::add_nanos(Timestamp::now(), -20 * go::MINUTE),
            5 * go::MINUTE,
        ),
        go::SECOND,
    );
    let t2 = go::add_nanos(t1, 5 * go::MINUTE);
    let line = |t: Timestamp, pid: u32, user: &str, cmd: &str| {
        format!(
            "{} web1 CRON[{pid}]: ({user}) CMD ({cmd})\n",
            t.to_zoned(tick_cronexpr::local())
                .strftime("%b %e %H:%M:%S")
        )
    };
    line(t1, 100, &user, "/opt/report.sh")
        + &line(t2, 101, &user, "/opt/report.sh")
        + &line(t2, 102, "alice", "/usr/bin/unknown")
}

// ---- agent ----

/// A `tick run` daemon on a fake clock, reporting through an uplink factory (the fake control
/// plane by default).
pub struct Agent {
    pub factory: UplinkFactory,
    pub cfg: UplinkConfig,
    /// The reporter of the latest start.
    pub reporter: Option<Arc<Reporter>>,
    pub app: TestApp,
    pub clock: Arc<FakeClock>,
    pub srcs: Vec<Source>,
    pub journal: std::path::PathBuf,
    pub locks: std::path::PathBuf,
    pub spool: std::path::PathBuf,
    pub logs: Arc<Mutex<Vec<String>>>,
    pub running: Option<(Context, std::thread::JoinHandle<Result<(), String>>)>,
}

impl Agent {
    pub fn new(dir: &Path, text: &str, clock: Arc<FakeClock>) -> Agent {
        let path = dir.join("crontab");
        std::fs::write(&path, text).unwrap();
        let app = TestApp::new();
        let spool = dir.join("spool");
        Agent {
            factory: app.cp.factory(),
            cfg: UplinkConfig {
                url: "https://tickd.test".into(),
                host: "web1".into(),
                token: "tkh_test".into(),
                spool_dir: spool.clone(),
                attempts: 1,
                base_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(1),
            },
            reporter: None,
            app,
            clock,
            srcs: vec![Source::new(&path.to_string_lossy(), Kind::User)],
            journal: dir.join("journal.db"),
            locks: dir.join("locks"),
            spool,
            logs: Arc::default(),
            running: None,
        }
    }

    pub fn start(&mut self, procs: Option<crate::crond::ProcessLister>) {
        let logs = self.logs.clone();
        let logf: tick_scheduler::LogFn =
            Arc::new(move |m: &str| logs.lock().unwrap().push(m.to_string()));
        let mut d = Daemon::new(
            self.srcs.clone(),
            self.journal.clone(),
            self.locks.clone(),
            logf.clone(),
        );
        d.reload_every = Duration::from_secs(3600);
        d.host = "web1".into();
        d.clock = Some(self.clock.clone());
        d.shutdown_grace = Duration::from_secs(5);
        d.uplink_timeout = Duration::from_secs(2);
        d.procs = procs;
        let rep = Reporter::new(&self.factory, &self.cfg, Duration::from_millis(10), logf).unwrap();
        d.up = Some(rep.clone());
        self.reporter = Some(rep);
        let (tx, rx) = crossbeam_channel::bounded(1);
        d.started = Some(tx);
        let ctx = Context::new();
        self.clock.drain_sleeps();
        let (app, c) = (self.app.app.clone(), ctx.clone());
        let h = std::thread::spawn(move || d.run(&app, &c));
        rx.recv_timeout(Duration::from_secs(20))
            .expect("daemon did not start");
        self.clock.wait_sleeping();
        self.running = Some((ctx, h));
    }

    pub fn stop(&mut self) {
        if let Some((ctx, h)) = self.running.take() {
            ctx.cancel();
            h.join().unwrap().unwrap();
        }
    }

    /// Moves the clock to `at` and waits for the scheduler to dispatch and sleep again.
    pub fn fire(&self, at: Timestamp) {
        self.clock.drain_sleeps();
        self.clock.set(at);
        self.clock.wait_sleeping();
    }

    pub fn log(&self) -> String {
        self.logs.lock().unwrap().join("\n")
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some((ctx, h)) = self.running.take() {
            ctx.cancel();
            let _ = h.join();
        }
    }
}
