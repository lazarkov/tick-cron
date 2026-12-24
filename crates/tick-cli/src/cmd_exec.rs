//! `tick exec`: run one command with retries, timeout, lock and logging (for crond users).
use crate::flags::FlagSet;
use crate::uplink::{Reporter, add_uplink_flags, uplink_config};
use crate::{App, journal_flag, shell_command};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tick_api::{Run, RunStatus};
use tick_assert::go;
use tick_executor::{Context, DEFAULT_MAX_OUTPUT, Executor, Local, Spec};
use tick_journal::Store;

const USAGE: &str = "usage: tick exec --job NAME [flags] -- COMMAND [ARGS...]\n\n\
In a crontab:  0 2 * * * tick exec --job nightly-db --retries 2 --timeout 2h -- /usr/local/bin/backup.sh\n\n\
Exit status: the job's, 124 on timeout, 0 when skipped by the lock.";

pub fn cmd_exec(app: &App, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("exec");
    fs.usage = USAGE.to_string();
    fs.string(
        "job",
        "",
        "job name (required): the key for logs, locks and alerts",
    );
    fs.duration(
        "timeout",
        Duration::ZERO,
        "kill the process group after this long (0 = no limit)",
    );
    fs.int("retries", 0, "retry a failed run this many times");
    fs.duration(
        "backoff",
        Duration::from_secs(10),
        "wait before the first retry; doubles each time",
    );
    fs.bool(
        "lock",
        true,
        "skip the run if the previous run of this job is still going",
    );
    fs.string(
        "lock-dir",
        &app.lock_dir_default().to_string_lossy(),
        "directory for lock files",
    );
    journal_flag(&mut fs, app);
    fs.bool(
        "cron-env",
        false,
        "run in a fresh cron-like environment instead of the inherited one",
    );
    fs.string("shell", "/bin/sh", "shell that runs the command");
    fs.int(
        "max-output",
        DEFAULT_MAX_OUTPUT as i64,
        "bytes of stdout/stderr tail kept in the journal",
    );
    fs.bool(
        "quiet",
        false,
        "do not pass the job's output through (it is still journaled)",
    );
    add_uplink_flags(&mut fs, app);
    fs.duration(
        "uplink-timeout",
        Duration::from_secs(5),
        "with --server: how long to try delivering each report before spooling it",
    );
    fs.list(
        "expect",
        "output assertion, e.g. --expect file=/backups/*.gz --expect minsize=1MB (repeatable)",
    );
    let Ok(cmd_args) = app.parse_flags(&mut fs, args) else {
        return 2;
    };
    let job = fs.get_str("job");
    if job.is_empty() || cmd_args.is_empty() {
        app.usage(&fs);
        return 2;
    }
    let mut expect = BTreeMap::new();
    for e in fs.get_list("expect") {
        let Some((k, v)) = e.split_once('=') else {
            return app.errorf(&format!("--expect {}: want key=value", go::quote(&e)));
        };
        let k = if k.starts_with(tick_assert::PREFIX) {
            k.to_string()
        } else {
            format!("{}{k}", tick_assert::PREFIX)
        };
        expect.insert(k, v.to_string());
    }
    for w in tick_assert::validate(&expect) {
        app.err(&format!("tick: warning: {w}\n"));
    }

    let mut spec = Spec {
        job_id: job.as_str().into(),
        command: shell_command(&cmd_args),
        shell: fs.get_str("shell"),
        timeout: fs.get_dur("timeout"),
        retries: u32::try_from(fs.get_int("retries")).unwrap_or(0),
        backoff: fs.get_dur("backoff"),
        lock: fs.get_bool("lock"),
        lock_dir: Some(PathBuf::from(fs.get_str("lock-dir")).into())
            .filter(|d: &Arc<std::path::Path>| !d.as_os_str().is_empty()),
        max_output: usize::try_from(fs.get_int("max-output")).unwrap_or(0),
        expect,
        ..Spec::default()
    };
    if fs.get_bool("cron-env") {
        spec.env = Some(Arc::new(tick_executor::cron_env(
            &tick_executor::current_account(),
            &BTreeMap::new(),
        )));
    } else {
        spec.env = Some(Arc::new(tick_executor::process_env()));
        spec.dir = std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    if !fs.get_bool("quiet") {
        spec.stdout = Some(app.stdout.clone());
        spec.stderr = Some(app.stderr.clone());
    }

    // The journal must never stop the job from running: on error, warn and carry on.
    let jpath = PathBuf::from(fs.get_str("journal"));
    let store: Option<Arc<dyn Store>> = match tick_journal::Sqlite::open(&jpath) {
        Ok(s) => Some(Arc::new(s)),
        Err(e) => {
            app.err(&format!(
                "tick: warning: journal unavailable, run not recorded: {e}\n"
            ));
            None
        }
    };
    let put = {
        let (store, app) = (store.clone(), app.clone());
        move |r: &Run| {
            if let Some(s) = &store
                && let Err(e) = s.put(r)
            {
                app.err(&format!("tick: warning: journal: {e}\n"));
            }
        }
    };

    // Reporting to tickd, like the journal, must never stop or fail the job.
    let warnf: tick_scheduler::LogFn = {
        let app = app.clone();
        Arc::new(move |m: &str| app.err(&format!("tick: warning: {m}\n")))
    };
    let mut rep: Option<Arc<Reporter>> = None;
    match uplink_config(&fs, &jpath) {
        Err(e) => warnf(&format!("not reporting to the control plane: {e}")),
        Ok(Some(mut cfg)) => {
            cfg.attempts = 2;
            cfg.base_backoff = Duration::from_millis(500);
            match Reporter::new(&app.uplink, &cfg, Duration::ZERO, warnf.clone()) {
                Ok(r) => rep = Some(r),
                Err(e) => warnf(&format!("not reporting to the control plane: {e}")),
            }
        }
        Ok(None) => {}
    }
    let up_timeout = fs.get_dur("uplink-timeout");
    let sending: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
    let report = {
        let (rep, sending) = (rep.clone(), sending.clone());
        move |r: &Run, now: bool| {
            let Some(rep) = &rep else { return };
            rep.record(r);
            if now {
                // Deliver "started" right away so tickd can spot a hung run.
                let rep = rep.clone();
                let h =
                    std::thread::spawn(move || rep.flush(&Context::new().with_timeout(up_timeout)));
                sending.lock().unwrap_or_else(|p| p.into_inner()).push(h);
            }
        }
    };
    let put = Arc::new(put);
    let report = Arc::new(report);
    let ex = Local {
        on_start: Some({
            let (put, report) = (put.clone(), report.clone());
            Arc::new(move |r: &Run| {
                put(r);
                report(r, true);
            })
        }),
        on_attempt: Some({
            let (put, report, app) = (put.clone(), report.clone(), app.clone());
            Arc::new(move |r: &Run| {
                put(r);
                report(r, false);
                app.err(&format!("tick: {}: {}\n", r.job_id, r.reason));
            })
        }),
        ..Local::default()
    };

    let scope = (app.signals)(false);
    // crond starts jobs at the top of the minute: that minute is the fire time the run answers.
    let scheduled = go::truncate(jiff::Timestamp::now(), go::MINUTE);
    let r = ex.run(&scope.ctx, &spec, scheduled);
    put(&r);
    if let Some(rep) = &rep {
        report(&r, false);
        for h in sending.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
            let _ = h.join();
        }
        rep.flush(&Context::new().with_timeout(up_timeout));
    }
    if let Some(s) = &store {
        let _ = s.close();
    }
    exec_exit_code(app, &r)
}

/// The exit status of `tick exec`: the job's, 124 on timeout, 0 when skipped by the lock, 1 for
/// failures without a usable exit code.
pub fn exec_exit_code(app: &App, r: &Run) -> i32 {
    match r.status {
        RunStatus::Succeeded => 0,
        RunStatus::Skipped => {
            app.err(&format!("tick: {}: skipped: {}\n", r.job_id, r.reason));
            0
        }
        RunStatus::TimedOut => {
            app.err(&format!("tick: {}: {}\n", r.job_id, r.reason));
            124
        }
        _ => {
            app.err(&format!("tick: {}: failed: {}\n", r.job_id, r.reason));
            if r.exit_code > 0 && r.exit_code < 256 {
                r.exit_code
            } else {
                1
            }
        }
    }
}
