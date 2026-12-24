//! `tick run`: the daemon (replace mode).
use crate::crond::{ProcessLister, list_processes, warn_if_cron_running};
use crate::crontab::Kind;
use crate::flags::FlagSet;
use crate::jobs::{
    CRONTAB_L, LoadedJob, Source, Spool, default_roots, fingerprint, last_scheduled, load_jobs,
    scheduler_jobs,
};
use crate::signals::{Changes, watch_targets};
use crate::uplink::{Reporter, add_uplink_flags, local_zone_name, uplink_config};
use crate::{App, journal_flag, local_time, status_str};
use crossbeam_channel::{Receiver, Sender};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tick_api::{JobSpec, Run, RunStatus};
use tick_executor::{Context, Local};
use tick_journal::{DEFAULT_RETENTION, Pruner, Retention, Store};
use tick_scheduler::{Clock, Job, LogFn, RecordFn, Scheduler, Watch, linux_boot_id, reboot_once};

/// How long a "started" record waits before it is journaled; a run that finishes sooner is
/// journaled once, finished.
const JOURNAL_HOLD_STARTED: Duration = Duration::from_secs(1);

/// Overrides `--sendmail`'s default; empty turns mail off.
pub const ENV_SENDMAIL: &str = "TICK_SENDMAIL";

const USAGE: &str = "usage: tick run [--crontab FILE]... [--system FILE]... [--journal PATH] [--server URL --token-file FILE]\n\n\
Runs the crontabs like crond does, adding retries, timeouts, locks, logs and assertions.\n\
Stop crond first (replace mode), or every job runs twice.";

pub fn cmd_run(app: &App, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("run");
    fs.usage = USAGE.to_string();
    journal_flag(&mut fs, app);
    fs.list(
        "crontab",
        "user crontab file to run (repeatable; default: system crontabs as root, else crontab -l)",
    );
    fs.list(
        "system",
        "system crontab file with a user column (repeatable)",
    );
    fs.string(
        "lock-dir",
        &app.lock_dir_default().to_string_lossy(),
        "directory for overlap lock files",
    );
    fs.duration(
        "reload",
        Duration::from_secs(60),
        "how often to check crontabs for changes nothing notifies about (Linux watches them)",
    );
    fs.duration(
        "keep",
        DEFAULT_RETENTION.max_age,
        "journal retention: max age of runs",
    );
    fs.int(
        "keep-runs",
        DEFAULT_RETENTION.max_per_job as i64,
        "journal retention: max runs per job",
    );
    fs.duration(
        "flush",
        Duration::from_secs(10),
        "with --server: how often to send buffered runs",
    );
    fs.string(
        "sendmail",
        &sendmail_default(app),
        &format!(
            "sendmail program that mails job output as cron does with MAILTO; empty: no mail \
             (env {ENV_SENDMAIL})"
        ),
    );
    fs.int(
        "keep-mb-per-user",
        (DEFAULT_OWNER_BUDGET >> 20) as i64,
        "journal retention: most MiB of run output kept per crontab owner other than root; 0: no limit",
    );
    fs.int(
        "max-jobs-per-user",
        tick_scheduler::DEFAULT_MAX_PER_USER as i64,
        "most runs in progress at once for one user other than root; 0: no limit",
    );
    fs.int(
        "max-procs-per-user",
        tick_executor::cgroup::DEFAULT_MAX_PROCS as i64,
        "most processes at once from all jobs of one user other than root (cgroup pids.max, \
         else RLIMIT_NPROC); 0: no limit",
    );
    fs.bool(
        "no-cgroups",
        false,
        "do not put other users' jobs in cgroups of their own (Linux, as root)",
    );
    add_uplink_flags(&mut fs, app);
    if app.parse_flags(&mut fs, args).is_err() {
        return 2;
    }
    let logf: LogFn = {
        let app = app.clone();
        Arc::new(move |m: &str| {
            app.err(&format!(
                "tick: {} {m}\n",
                local_time(jiff::Timestamp::now(), "%Y/%m/%d %H:%M:%S")
            ))
        })
    };
    let journal_path = PathBuf::from(fs.get_str("journal"));
    let (user, system) = (fs.get_list("crontab"), fs.get_list("system"));
    let (srcs, dirs) = if user.is_empty() && system.is_empty() {
        default_roots()
    } else {
        let mut srcs: Vec<Source> = user.iter().map(|p| Source::new(p, Kind::User)).collect();
        srcs.extend(system.iter().map(|p| Source::new(p, Kind::System)));
        (srcs, Vec::new())
    };
    let mut d = Daemon::new(
        srcs,
        journal_path.clone(),
        PathBuf::from(fs.get_str("lock-dir")),
        logf.clone(),
    );
    d.dirs = dirs;
    d.reload_every = fs.get_dur("reload");
    d.retention = Retention {
        max_age: fs.get_dur("keep"),
        max_per_job: usize::try_from(fs.get_int("keep-runs")).unwrap_or(0),
    };
    d.procs = Some(Arc::new(list_processes));
    d.sendmail = sendmail_path(&fs.get_str("sendmail"));
    d.max_per_user = usize::try_from(fs.get_int("max-jobs-per-user")).unwrap_or(0);
    d.owner_budget = u64::try_from(fs.get_int("keep-mb-per-user")).unwrap_or(0) << 20;
    // Other users' jobs: a cgroup per run and a process cap per user (only root switches users).
    if nix::unistd::geteuid().is_root() {
        let max = u64::try_from(fs.get_int("max-procs-per-user")).unwrap_or(0);
        if fs.get_bool("no-cgroups") {
            tick_executor::cgroup::init_without_cgroups(max);
        } else {
            logf(&tick_executor::cgroup::init(max));
        }
    }
    // Orphans of jobs come to tick rather than to init (and as PID 1, in a container, they
    // would anyway): reap them, or they stay zombies (see `tick_executor::adopt_orphans`).
    if let Err(e) = tick_executor::adopt_orphans() {
        logf(&format!("{e}; orphans of jobs are left to init"));
    }
    match uplink_config(&fs, &journal_path) {
        Err(e) => return app.errorf(&e),
        Ok(Some(cfg)) => match Reporter::new(&app.uplink, &cfg, fs.get_dur("flush"), logf) {
            Ok(r) => d.up = Some(r),
            Err(e) => return app.errorf(&e),
        },
        Ok(None) => {}
    }
    let scope = (app.signals)(true);
    d.hup = Some(scope.hup.clone());
    d.changes = scope.changes.clone();
    match d.run(app, &scope.ctx) {
        Ok(()) => 0,
        Err(e) => app.errorf(&e),
    }
}

/// `--sendmail`'s default: `$TICK_SENDMAIL` if set (even empty), else `/usr/sbin/sendmail`.
fn sendmail_default(app: &App) -> String {
    // Not `getenv`, which reads an empty value as unset: here empty means "no mail".
    (app.env)(ENV_SENDMAIL).unwrap_or_else(|| tick_executor::mail::SENDMAIL.to_string())
}

/// The sendmail `--sendmail` names; empty turns mail off.
fn sendmail_path(flag: &str) -> Option<PathBuf> {
    (!flag.is_empty()).then(|| PathBuf::from(flag))
}

/// `tick run` with its dependencies injectable for tests.
pub struct Daemon {
    /// Crontab files.
    pub srcs: Vec<Source>,
    /// Directories whose files are crontabs, listed again on every reload.
    pub dirs: Vec<(PathBuf, Kind)>,
    pub journal_path: PathBuf,
    pub lock_dir: PathBuf,
    /// How often to check crontabs for changes (default 1m) when `changes` cannot watch them all.
    pub reload_every: Duration,
    /// File notifications for the crontabs; `None`: check every `reload_every`.
    pub changes: Option<Arc<Changes>>,
    pub retention: Retention,
    pub host: String,
    pub logf: LogFn,
    /// `None`: the wall clock.
    pub clock: Option<Arc<dyn Clock>>,
    /// `None`: no control plane.
    pub up: Option<Arc<Reporter>>,
    /// For the crond check; `None`: skip it.
    pub procs: Option<ProcessLister>,
    /// Reload now.
    pub hup: Option<Receiver<()>>,
    /// See `Scheduler::shutdown_grace`.
    pub shutdown_grace: Duration,
    /// Final flush budget on stop (default 10s).
    pub uplink_timeout: Duration,
    /// Tests: receives the scheduler once it runs.
    pub started: Option<Sender<Arc<Scheduler>>>,
    /// The sendmail that mails job output as cron does with `MAILTO`; `None` mails nothing.
    /// `tick run` uses `/usr/sbin/sendmail`; tests leave it unset (or point it at a fake).
    pub sendmail: Option<PathBuf>,
    /// See `Scheduler::max_per_user`.
    pub max_per_user: usize,
    /// Most bytes of run text kept per crontab owner other than root (0: no limit); see
    /// `tick_journal::Sqlite::prune_owner_bytes`.
    pub owner_budget: u64,
}

/// Default for `Daemon::owner_budget`: 64 MiB.
pub const DEFAULT_OWNER_BUDGET: u64 = 64 << 20;
/// Run text recorded between two retention passes while the daemon runs.
const PRUNE_EVERY_BYTES: u64 = 16 << 20;

impl Daemon {
    pub fn new(srcs: Vec<Source>, journal_path: PathBuf, lock_dir: PathBuf, logf: LogFn) -> Daemon {
        Daemon {
            srcs,
            dirs: Vec::new(),
            journal_path,
            lock_dir,
            reload_every: Duration::from_secs(60),
            changes: None,
            retention: DEFAULT_RETENTION,
            host: tick_executor::hostname(),
            logf,
            clock: None,
            up: None,
            procs: None,
            hup: None,
            shutdown_grace: Duration::ZERO,
            uplink_timeout: Duration::ZERO,
            started: None,
            sendmail: None,
            max_per_user: tick_scheduler::DEFAULT_MAX_PER_USER,
            owner_budget: DEFAULT_OWNER_BUDGET,
        }
    }

    fn now(&self) -> jiff::Timestamp {
        self.clock
            .as_ref()
            .map_or_else(jiff::Timestamp::now, |c| c.now())
    }

    /// The job list pushed to the control plane.
    fn inventory(app: &App, up: &Reporter, loaded: &[LoadedJob]) -> Vec<JobSpec> {
        let tz = local_zone_name(app);
        loaded.iter().map(|lj| lj.job_spec(&up.host, &tz)).collect()
    }

    /// The crontab files now: `srcs`, then what `dirs` hold.
    /// (The spool scan applies cronie's cluster host file and removes stale temp files, see
    /// [`Spool`].)
    fn sources(srcs: &[Source], dirs: &[(PathBuf, Kind)], logf: &dyn Fn(&str)) -> Vec<Source> {
        let mut all = srcs.to_vec();
        all.extend(Spool::system().sources(dirs, logf));
        all
    }

    /// Watches every crontab and crontab directory; false if some cannot be watched (then the
    /// daemon also polls).
    fn watch(&self) -> bool {
        let Some(c) = &self.changes else {
            return false;
        };
        let files: Vec<&std::path::Path> = self
            .srcs
            .iter()
            .filter(|s| s.path != CRONTAB_L)
            .map(|s| std::path::Path::new(&s.path))
            .collect();
        let mut all = files.len() == self.srcs.len();
        for (dir, name) in watch_targets(&files) {
            all &= c.watch(&dir, name.as_deref());
        }
        for (dir, _) in &self.dirs {
            // A directory that does not exist yet is watched for in its parent.
            if !c.watch(dir, None) {
                let parent = dir.parent().unwrap_or(std::path::Path::new("/"));
                all &= c.watch(parent, dir.file_name());
            }
        }
        all
    }

    fn prune(&self, store: &tick_journal::Sqlite) {
        match store.prune(self.now(), self.retention) {
            Err(e) => (self.logf)(&format!("journal prune: {e}")),
            Ok(n) if n > 0 => (self.logf)(&format!("journal: pruned {n} old run(s)")),
            Ok(_) => {}
        }
    }

    /// Holds each owner to `owner_budget` (see [`Daemon::owner_budget`]); `owners` maps the
    /// loaded job IDs to their owners.
    fn prune_owners(
        store: &tick_journal::Sqlite,
        budget: u64,
        owners: &Mutex<HashMap<String, String>>,
        logf: &LogFn,
    ) {
        let owners = owners.lock().unwrap_or_else(|p| p.into_inner()).clone();
        match store.prune_owner_bytes(budget, &|j| owners.get(j).cloned()) {
            Err(e) => logf(&format!("journal prune: {e}")),
            Ok(n) if n > 0 => logf(&format!(
                "journal: pruned {n} run(s) of owners past their {} MiB",
                budget >> 20
            )),
            Ok(_) => {}
        }
    }

    /// Schedules the crontabs until `ctx` ends.
    pub fn run(&self, app: &App, ctx: &Context) -> Result<(), String> {
        let logf = self.logf.clone();
        warn_if_cron_running(self.procs.as_ref(), &*logf);
        if let Some(note) = tick_executor::selinux::agent_note() {
            logf(&note);
        }

        let store =
            Arc::new(tick_journal::Sqlite::open(&self.journal_path).map_err(|e| e.to_string())?);
        self.prune(&store);
        // Job ID -> owner, for the per-owner budget; refreshed on every load.
        let owners: Arc<Mutex<HashMap<String, String>>> = Arc::default();

        if let Some(up) = &self.up {
            up.start();
        }
        let load = {
            let (app, srcs, dirs, up, lock_dir, logf, owners) = (
                app.clone(),
                self.srcs.clone(),
                self.dirs.clone(),
                self.up.clone(),
                self.lock_dir.clone(),
                logf.clone(),
                owners.clone(),
            );
            Arc::new(move || -> Vec<Job> {
                let l = load_jobs(&app, &Daemon::sources(&srcs, &dirs, &*logf));
                *owners.lock().unwrap_or_else(|p| p.into_inner()) = l
                    .jobs
                    .iter()
                    .map(|j| (j.id.clone(), j.owner.clone()))
                    .collect();
                for w in &l.warnings {
                    logf(w);
                }
                if let Some(e) = &l.err {
                    logf(e);
                }
                if let Some(up) = &up
                    && l.err.is_none()
                {
                    up.set_inventory(Daemon::inventory(&app, up, &l.jobs));
                }
                let jobs = scheduler_jobs(&l.jobs, &lock_dir, &*logf);
                drop(l);
                // Parsing a large crontab peaks well above what the jobs keep: hand it back.
                tick_executor::release_free_memory();
                jobs
            })
        };
        let jobs = load();
        Daemon::prune_owners(&store, self.owner_budget, &owners, &logf);
        let server = self
            .up
            .as_ref()
            .map(|u| format!("; reporting to the control plane as {}", u.host))
            .unwrap_or_default();
        logf(&format!(
            "scheduling {} job(s) from {} crontab(s); journal {}{server}",
            jobs.len(),
            Daemon::sources(&self.srcs, &self.dirs, &*logf).len(),
            self.journal_path.display()
        ));

        // Runs reach the journal through a background writer, in batches: job threads never
        // wait for the disk, and a job that ends within a second is one write, not two.
        let writer = Arc::new(tick_journal::Writer::new(
            store.clone(),
            JOURNAL_HOLD_STARTED,
            {
                let logf = logf.clone();
                Arc::new(move |e: &tick_journal::Error| logf(&format!("journal: {e}")))
            },
        ));
        // Bytes recorded since the last retention pass; the run that crosses
        // PRUNE_EVERY_BYTES runs the next one (on its job thread, after it is written).
        let since_prune = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let record: RecordFn = {
            let (writer, up, logf) = (writer.clone(), self.up.clone(), logf.clone());
            let (store, owners, budget, since_prune) = (
                store.clone(),
                owners.clone(),
                self.owner_budget,
                since_prune.clone(),
            );
            Arc::new(move |r: Run| {
                use std::sync::atomic::Ordering::Relaxed;
                let size = (r.stdout_tail.len() + r.stderr_tail.len() + r.reason.len()) as u64;
                let due = budget > 0
                    && r.status != RunStatus::Started
                    && since_prune.fetch_add(size, Relaxed) + size >= PRUNE_EVERY_BYTES;
                let failed = r.status != RunStatus::Started && r.status != RunStatus::Succeeded;
                if failed {
                    logf(&format!(
                        "{}: {}: {}",
                        r.job_id,
                        status_str(r.status),
                        r.reason
                    ));
                }
                if let Some(up) = &up {
                    up.record(&r);
                }
                writer.put(r);
                if due && since_prune.swap(0, Relaxed) >= PRUNE_EVERY_BYTES {
                    Daemon::prune_owners(&store, budget, &owners, &logf);
                }
            })
        };
        let hook = {
            let record = record.clone();
            Arc::new(move |r: &Run| record(r.clone()))
        };
        // Mail goes out on the mailer's own thread; on stop it gets a short grace to drain.
        let mailer = self
            .sendmail
            .as_ref()
            .map(|p| Arc::new(tick_executor::Mailer::new(p, Some(logf.clone()))));
        let mut ex = Local {
            host: self.host.clone(),
            on_attempt: Some(hook.clone()),
            on_start: Some(hook),
            mailer: mailer.clone(),
            log: Some(tick_executor::OnceLog::new(logf.clone())),
            ..Local::default()
        };
        if let Some(c) = &self.clock {
            let c = c.clone();
            ex.now = Some(Arc::new(move || c.now()));
        }
        let mut s = Scheduler::new(jobs, Arc::new(ex));
        s.clock = self.clock.clone();
        s.record = Some(record);
        s.history = Some(last_scheduled(store.clone()));
        let state = self
            .journal_path
            .parent()
            .map(|p| p.join("reboot.id"))
            .unwrap_or_else(|| "reboot.id".into());
        s.run_reboot = Some(reboot_once(state, linux_boot_id));
        s.host = self.host.clone();
        s.logf = Some(logf.clone());
        s.shutdown_grace = self.shutdown_grace;
        s.max_per_user = self.max_per_user;
        // Between fire times the agent hands its memory back (freed heap, resident code).
        s.on_idle = Some(Arc::new(tick_executor::release_free_memory));
        // Reload checks run on the scheduler's thread: on SIGHUP, when a watched crontab changes,
        // and (only for crontabs nothing watches) every `reload_every`.
        let watched = self.watch();
        s.watch = Some(Watch {
            hup: self.hup.clone().unwrap_or_else(crossbeam_channel::never),
            changed: self
                .changes
                .as_ref()
                .map_or_else(crossbeam_channel::never, |c| c.changed()),
            every: match (watched, self.reload_every.is_zero()) {
                (true, _) => Duration::ZERO,
                (false, true) => Duration::from_secs(60),
                (false, false) => self.reload_every,
            },
            check: {
                let (app, srcs, dirs, store, logf, load) = (
                    app.clone(),
                    self.srcs.clone(),
                    self.dirs.clone(),
                    store.clone(),
                    logf.clone(),
                    load.clone(),
                );
                let (retention, clock) = (self.retention, self.clock.clone());
                let fp = Mutex::new(fingerprint(&app, &Daemon::sources(&srcs, &dirs, &*logf)));
                let rewatch = self.changes.clone().map(|c| (c, self.dirs.clone()));
                Arc::new(move |force: bool| {
                    let nfp = fingerprint(&app, &Daemon::sources(&srcs, &dirs, &*logf));
                    let mut fp = fp.lock().unwrap_or_else(|p| p.into_inner());
                    if nfp == *fp && !force {
                        return None;
                    }
                    *fp = nfp;
                    drop(fp);
                    if let Some((c, dirs)) = &rewatch {
                        for (d, _) in dirs {
                            c.watch(d, None); // a directory created since the start
                        }
                    }
                    logf("crontab changed; reloading");
                    let jobs = load();
                    let now = clock
                        .as_ref()
                        .map_or_else(jiff::Timestamp::now, |c| c.now());
                    if let Ok(n) = store.prune(now, retention)
                        && n > 0
                    {
                        logf(&format!("journal: pruned {n} old run(s)"));
                    }
                    Some(jobs)
                })
            },
        });
        let s = Arc::new(s);

        if let Some(tx) = &self.started {
            let _ = tx.send(s.clone());
        }
        s.run(ctx);
        if let Some(m) = &mailer {
            m.shutdown(tick_executor::mail::SHUTDOWN_GRACE);
        }
        if let Some(up) = &self.up {
            let t = if self.uplink_timeout.is_zero() {
                Duration::from_secs(10)
            } else {
                self.uplink_timeout
            };
            up.stop(t);
        }
        writer.close();
        let _ = store.close();
        logf("stopped");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testsupport::{FakeClock, TestApp, utc};

    #[test]
    fn sendmail_flag_defaults_and_env() {
        let t = TestApp::new();
        assert_eq!(sendmail_default(&t.app), tick_executor::mail::SENDMAIL);
        t.setenv(ENV_SENDMAIL, "/opt/bin/msmtp");
        assert_eq!(sendmail_default(&t.app), "/opt/bin/msmtp");
        t.setenv(ENV_SENDMAIL, "");
        assert_eq!(sendmail_default(&t.app), "");
        assert_eq!(sendmail_path(""), None);
        assert_eq!(
            sendmail_path("/usr/sbin/sendmail"),
            Some(PathBuf::from("/usr/sbin/sendmail"))
        );
    }

    /// A job's output goes to sendmail in the background, and mail still queued when the
    /// daemon stops is sent before it returns.
    #[test]
    fn daemon_mails_job_output_and_drains_on_stop() {
        let t = TestApp::new();
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("sendmail");
        let d = dir.path().display();
        // Slow enough that the mail is still on its way when the daemon is told to stop.
        std::fs::write(
            &fake,
            format!("#!/bin/sh\nsleep 0.5\ncat > {d}/msg.tmp && mv {d}/msg.tmp {d}/msg\n"),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tab = dir.path().join("crontab");
        std::fs::write(
            &tab,
            "CRON_TZ=UTC\nMAILTO=ops@example.com\n# tick: name=tock\n*/5 * * * * echo out; sleep 0.1; echo err >&2\n",
        )
        .unwrap();
        let clock = FakeClock::new(utc(2026, 3, 2, 10, 3, 0));
        let (started_tx, started_rx) = crossbeam_channel::bounded(1);
        let mut dm = Daemon::new(
            vec![Source::new(&tab.to_string_lossy(), Kind::User)],
            dir.path().join("j.db"),
            dir.path().join("locks"),
            Arc::new(|_: &str| {}),
        );
        dm.host = "h".into();
        dm.clock = Some(clock.clone());
        dm.started = Some(started_tx);
        dm.shutdown_grace = Duration::from_secs(10);
        dm.sendmail = Some(fake);
        let ctx = Context::new();
        let (app, c2) = (t.app.clone(), ctx.clone());
        let done = std::thread::spawn(move || dm.run(&app, &c2));
        started_rx.recv_timeout(Duration::from_secs(20)).unwrap();
        clock.wait_sleeping();
        clock.drain_sleeps();
        clock.set(utc(2026, 3, 2, 10, 5, 0));
        clock.wait_sleeping();
        let journal = dir.path().join("j.db");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let store = tick_journal::Sqlite::open(&journal).unwrap();
            let runs = tick_journal::Store::runs(
                &store,
                &tick_journal::Query {
                    job_id: "tock".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            if runs.iter().any(|r| r.status == RunStatus::Succeeded) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the job never ran");
            std::thread::sleep(Duration::from_millis(20));
        }
        ctx.cancel();
        done.join().unwrap().unwrap();
        let msg = std::fs::read_to_string(dir.path().join("msg")).expect("mail not sent");
        assert!(msg.contains("Subject: Cron <"), "{msg}");
        assert!(msg.ends_with("\n\nout\nerr\n"), "{msg}");
    }
}
