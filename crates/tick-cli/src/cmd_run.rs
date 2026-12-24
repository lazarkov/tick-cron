//! `tick run`: the daemon (replace mode).
use crate::crond::{ProcessLister, list_processes, warn_if_cron_running};
use crate::flags::FlagSet;
use crate::jobs::{
    LoadedJob, Source, fingerprint, last_scheduled, load_jobs, scheduler_jobs, sources_from_flags,
};
use crate::uplink::{Reporter, add_uplink_flags, local_zone_name, uplink_config};
use crate::{App, journal_flag, local_time, status_str};
use crossbeam_channel::{Receiver, Sender, select};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tick_api::{JobSpec, Run, RunStatus};
use tick_executor::{Context, Local};
use tick_journal::{DEFAULT_RETENTION, Pruner, Retention, Store};
use tick_scheduler::{Clock, Job, LogFn, RecordFn, Scheduler, linux_boot_id, reboot_once};

/// How long a "started" record waits before it is journaled; a run that finishes sooner is
/// journaled once, finished.
const JOURNAL_HOLD_STARTED: Duration = Duration::from_secs(1);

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
        "how often to check crontabs for changes",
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
    let mut d = Daemon::new(
        sources_from_flags(&fs.get_list("crontab"), &fs.get_list("system")),
        journal_path.clone(),
        PathBuf::from(fs.get_str("lock-dir")),
        logf.clone(),
    );
    d.reload_every = fs.get_dur("reload");
    d.retention = Retention {
        max_age: fs.get_dur("keep"),
        max_per_job: usize::try_from(fs.get_int("keep-runs")).unwrap_or(0),
    };
    d.procs = Some(Arc::new(list_processes));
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
    match d.run(app, &scope.ctx) {
        Ok(()) => 0,
        Err(e) => app.errorf(&e),
    }
}

/// `tick run` with its dependencies injectable for tests.
pub struct Daemon {
    pub srcs: Vec<Source>,
    pub journal_path: PathBuf,
    pub lock_dir: PathBuf,
    /// How often to check crontabs for changes (default 1m).
    pub reload_every: Duration,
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
}

impl Daemon {
    pub fn new(srcs: Vec<Source>, journal_path: PathBuf, lock_dir: PathBuf, logf: LogFn) -> Daemon {
        Daemon {
            srcs,
            journal_path,
            lock_dir,
            reload_every: Duration::from_secs(60),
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

    fn prune(&self, store: &tick_journal::Sqlite) {
        match store.prune(self.now(), self.retention) {
            Err(e) => (self.logf)(&format!("journal prune: {e}")),
            Ok(n) if n > 0 => (self.logf)(&format!("journal: pruned {n} old run(s)")),
            Ok(_) => {}
        }
    }

    /// Schedules the crontabs until `ctx` ends.
    pub fn run(&self, app: &App, ctx: &Context) -> Result<(), String> {
        let logf = self.logf.clone();
        warn_if_cron_running(self.procs.as_ref(), &*logf);

        let store =
            Arc::new(tick_journal::Sqlite::open(&self.journal_path).map_err(|e| e.to_string())?);
        self.prune(&store);

        if let Some(up) = &self.up {
            up.start();
        }
        let load = {
            let (app, srcs, up, lock_dir, logf) = (
                app.clone(),
                self.srcs.clone(),
                self.up.clone(),
                self.lock_dir.clone(),
                logf.clone(),
            );
            Arc::new(move || -> Vec<Job> {
                let l = load_jobs(&app, &srcs);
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
        let server = self
            .up
            .as_ref()
            .map(|u| format!("; reporting to the control plane as {}", u.host))
            .unwrap_or_default();
        logf(&format!(
            "scheduling {} job(s) from {} crontab(s); journal {}{server}",
            jobs.len(),
            self.srcs.len(),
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
        let record: RecordFn = {
            let (writer, up, logf) = (writer.clone(), self.up.clone(), logf.clone());
            Arc::new(move |r: Run| {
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
            })
        };
        let hook = {
            let record = record.clone();
            Arc::new(move |r: &Run| record(r.clone()))
        };
        let mut ex = Local {
            host: self.host.clone(),
            on_attempt: Some(hook.clone()),
            on_start: Some(hook),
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
        // Between fire times the agent hands its memory back (freed heap, resident code).
        s.on_idle = Some(Arc::new(tick_executor::release_free_memory));
        let s = Arc::new(s);

        let reload_every = if self.reload_every.is_zero() {
            Duration::from_secs(60)
        } else {
            self.reload_every
        };
        let reloader = {
            let (ctx, app, srcs, s, store, logf, load) = (
                ctx.clone(),
                app.clone(),
                self.srcs.clone(),
                s.clone(),
                store.clone(),
                logf.clone(),
                load.clone(),
            );
            let hup = self.hup.clone().unwrap_or_else(crossbeam_channel::never);
            let (retention, clock) = (self.retention, self.clock.clone());
            std::thread::spawn(move || {
                let mut fp = fingerprint(&app, &srcs);
                let ticker = crossbeam_channel::tick(reload_every);
                loop {
                    select! {
                        recv(ctx.done()) -> _ => return,
                        recv(hup) -> _ => {}
                        recv(ticker) -> _ => {
                            let nfp = fingerprint(&app, &srcs);
                            if nfp == fp {
                                continue;
                            }
                            fp = nfp;
                        }
                    }
                    logf("crontab changed; reloading");
                    if s.reload(&ctx, load()).is_err() {
                        return;
                    }
                    let now = clock
                        .as_ref()
                        .map_or_else(jiff::Timestamp::now, |c| c.now());
                    if let Ok(n) = store.prune(now, retention)
                        && n > 0
                    {
                        logf(&format!("journal: pruned {n} old run(s)"));
                    }
                }
            })
        };
        if let Some(tx) = &self.started {
            let _ = tx.send(s.clone());
        }
        s.run(ctx);
        let _ = reloader.join();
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
