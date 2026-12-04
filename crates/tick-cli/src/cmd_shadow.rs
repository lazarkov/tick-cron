//! `tick shadow`: observe-only mode. Reads cron's own log lines; executes nothing and changes
//! nothing.
use crate::flags::FlagSet;
use crate::jobs::{LoadedJob, load_jobs, sort_loaded, sources_from_flags};
use crate::uplink::{ENV_SERVER, Reporter, add_uplink_flags, local_zone_name, uplink_config};
use crate::{App, journal_flag, local_time, parse_since};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tick_api::Run;
use tick_executor::Context;
use tick_journal::Store;
use tick_shadow::JobReport;

/// Where distributions write CRON lines.
pub const DEFAULT_LOGS: &[&str] = &[
    "/var/log/syslog",
    "/var/log/cron",
    "/var/log/cron.log",
    "/var/log/messages",
];

/// Adapts a scheduler schedule to shadow's schedule interface.
struct Sched(Arc<dyn tick_scheduler::Schedule>);

impl tick_shadow::Schedule for Sched {
    fn next(&self, after: Timestamp) -> Option<Timestamp> {
        self.0.next(after)
    }
}

pub fn cmd_shadow(app: &App, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("shadow");
    fs.usage =
        "usage: tick shadow [--log FILE]... [--crontab FILE]... [--since 24h] [--record]\n\n\
                Reads cron's own log lines; executes nothing and changes nothing."
            .into();
    fs.list(
        "log",
        "log file with CRON lines, or - for stdin (repeatable; default: /var/log/syslog, /var/log/cron, ... or journalctl)",
    );
    fs.list(
        "crontab",
        "user crontab file (repeatable; default: system crontabs as root, else crontab -l)",
    );
    fs.list(
        "system",
        "system crontab file with a user column (repeatable)",
    );
    fs.string(
        "since",
        "24h",
        "look back this far: a duration (24h, 7d) or a date",
    );
    fs.duration(
        "grace",
        Duration::from_secs(120),
        "how late a start may be and still count as on time",
    );
    fs.bool(
        "record",
        false,
        "write observed and missed runs to the journal (idempotent)",
    );
    journal_flag(&mut fs, app);
    fs.bool(
        "push",
        false,
        "send the inventory and observed runs to the control plane (needs --server)",
    );
    add_uplink_flags(&mut fs, app);
    fs.duration(
        "uplink-timeout",
        Duration::from_secs(30),
        "with --push: how long to try before spooling",
    );
    if app.parse_flags(&mut fs, args).is_err() {
        return 2;
    }
    let now = Timestamp::now();
    let tz = TimeZone::system();
    let from = match parse_since(&fs.get_str("since"), now, &tz) {
        Ok(f) => f.unwrap_or(Timestamp::MIN),
        Err(e) => return app.errorf(&e),
    };

    let (log_text, used) = match read_cron_logs(app, &fs.get_list("log"), from) {
        Ok(x) => x,
        Err(e) => return app.errorf(&e),
    };
    let obs = match tick_shadow::parse_log(&log_text[..], Some(now), Some(tz.clone())) {
        Ok(o) => o,
        Err(e) => return app.errorf(&format!("reading logs: {e}")),
    };
    let in_window: Vec<_> = obs.into_iter().filter(|o| o.time >= from).collect();

    let l = load_jobs(
        app,
        &sources_from_flags(&fs.get_list("crontab"), &fs.get_list("system")),
    );
    for w in &l.warnings {
        app.err(&format!("tick: {w}\n"));
    }
    if let Some(e) = &l.err {
        app.err(&format!("tick: {e}; listing log lines only\n"));
    }
    let mut loaded = l.jobs;
    sort_loaded(&mut loaded);
    let mut schedules = HashMap::new();
    let jobs: Vec<tick_shadow::Job> = loaded
        .iter()
        .map(|lj| {
            schedules.insert(lj.id.clone(), lj.entry.schedule.clone());
            tick_shadow::Job {
                id: lj.id.clone(),
                user: lj.owner.clone(),
                command: lj.entry.command.clone(),
                stdin: lj.entry.stdin.clone(),
                schedule: lj
                    .schedule
                    .clone()
                    .map(|s| Arc::new(Sched(s)) as Arc<dyn tick_shadow::Schedule>),
            }
        })
        .collect();
    let grace = fs.get_dur("grace");
    let (reports, unmatched) = tick_shadow::analyze(&jobs, &in_window, from, now, grace);

    let since_txt = if from == Timestamp::MIN {
        "the beginning".to_string()
    } else {
        local_time(from, "%Y-%m-%d %H:%M")
    };
    let mut s = format!(
        "shadow: {} cron run(s) in {} since {since_txt}\n\n",
        in_window.len(),
        used.join(", ")
    );
    s.push_str(&format!(
        "{:<28} {:<16} {:<10} {:>5} {:>6} {:>7}  {}\n",
        "JOB", "SCHEDULE", "USER", "RUNS", "FAILED", "MISSED", "LAST SEEN"
    ));
    for rep in &reports {
        let last = rep.last.map_or_else(
            || "never".to_string(),
            |t| local_time(t, "%Y-%m-%d %H:%M:%S"),
        );
        let missed = if rep.job.schedule.is_some() {
            rep.missed.len().to_string()
        } else {
            "-".to_string()
        };
        s.push_str(&format!(
            "{:<28} {:<16} {:<10} {:>5} {:>6} {:>7}  {last}\n",
            rep.job.id,
            schedules.get(&rep.job.id).map(String::as_str).unwrap_or(""),
            rep.job.user,
            rep.runs.len(),
            rep.failures,
            missed
        ));
        for (i, m) in rep.missed.iter().enumerate() {
            if i == 3 {
                s.push_str(&format!("    ... and {} more\n", rep.missed.len() - 3));
                break;
            }
            s.push_str(&format!(
                "    missed {}\n",
                local_time(*m, "%Y-%m-%d %H:%M")
            ));
        }
    }
    if !unmatched.is_empty() {
        s.push_str(&format!(
            "\n{} run(s) of commands not in the crontab(s) read:\n",
            unmatched.len()
        ));
        let mut order: Vec<(String, String)> = Vec::new();
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        for o in &unmatched {
            let k = (o.user.clone(), o.command.clone());
            let n = seen.entry(k.clone()).or_insert(0);
            if *n == 0 {
                order.push(k);
            }
            *n += 1;
        }
        for k in &order {
            s.push_str(&format!("  {:>4}x ({}) {}\n", seen[k], k.0, k.1));
        }
    }
    app.out(&s);

    if fs.get_bool("push") {
        let code = push_shadow(app, &fs, &loaded, l.err.is_some(), &reports);
        if code != 0 {
            return code;
        }
    }
    if fs.get_bool("record") {
        let jpath = PathBuf::from(fs.get_str("journal"));
        let store = match tick_journal::Sqlite::open(&jpath) {
            Ok(s) => s,
            Err(e) => return app.errorf(&e.to_string()),
        };
        let host = tick_executor::hostname();
        let mut n = 0;
        for rep in &reports {
            for o in &rep.runs {
                n += usize::from(store.put(&tick_shadow::to_run(o, &rep.job.id)).is_ok());
            }
            for m in &rep.missed {
                n += usize::from(
                    store
                        .put(&tick_shadow::missed_run(&rep.job.id, &host, *m, now))
                        .is_ok(),
                );
            }
        }
        let _ = store.close();
        app.out(&format!("\nrecorded {n} run(s) in {}\n", jpath.display()));
    }
    0
}

/// Concatenates the requested logs, or finds the system's: classic log files first, then the
/// systemd journal.
pub fn read_cron_logs(
    app: &App,
    paths: &[String],
    since: Timestamp,
) -> Result<(Vec<u8>, Vec<String>), String> {
    let mut paths: Vec<String> = paths.to_vec();
    if paths.is_empty() {
        paths = DEFAULT_LOGS
            .iter()
            .filter(|p| Path::new(p).exists())
            .map(|p| p.to_string())
            .collect();
    }
    let mut buf = Vec::new();
    let mut used = Vec::new();
    for p in &paths {
        if p == "-" {
            let mut stdin = app.stdin.lock().unwrap_or_else(|e| e.into_inner());
            stdin
                .read_to_end(&mut buf)
                .map_err(|e| format!("{p}: {e}"))?;
        } else {
            let b = std::fs::read(p)
                .map_err(|e| format!("open {p}: {}", tick_executor::proc::io_error(&e)))?;
            buf.extend_from_slice(&b);
        }
        buf.push(b'\n');
        used.push(p.clone());
    }
    if !used.is_empty() {
        return Ok((buf, used));
    }
    let out = std::process::Command::new("journalctl")
        .args([
            "--no-pager",
            "-q",
            "-o",
            "short-iso",
            "-t",
            "CRON",
            "-t",
            "CROND",
            "-t",
            "crond",
            "-t",
            "cron",
        ])
        .arg("--since")
        .arg(format!("@{}", since.as_second().max(0)))
        .stdin(std::process::Stdio::null())
        .output();
    match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "no cron log found (tried {} and journalctl); pass --log FILE",
            DEFAULT_LOGS.join(", ")
        )),
        Err(e) => Err(format!("journalctl: {e}")),
        Ok(o) if !o.status.success() => Err(format!("journalctl: {}", o.status)),
        Ok(o) => Ok((o.stdout, vec!["journalctl".to_string()])),
    }
}

/// Sends the inventory and the observed runs to tickd. Missed fire times are not sent: tickd
/// computes those itself from the inventory, and a "skipped" record would count as an answer to
/// the fire time and suppress its missed alert.
fn push_shadow(
    app: &App,
    fs: &FlagSet,
    loaded: &[LoadedJob],
    load_failed: bool,
    reports: &[JobReport],
) -> i32 {
    let jpath = PathBuf::from(fs.get_str("journal"));
    let cfg = match uplink_config(fs, &jpath) {
        Err(e) => return app.errorf(&e),
        Ok(None) => return app.errorf(&format!("--push needs --server (or {ENV_SERVER})")),
        Ok(Some(c)) => c,
    };
    let logf: tick_scheduler::LogFn = {
        let app = app.clone();
        Arc::new(move |m: &str| app.err(&format!("tick: {m}\n")))
    };
    let rep = match Reporter::new(&app.uplink, &cfg, Duration::ZERO, logf) {
        Ok(r) => r,
        Err(e) => return app.errorf(&e),
    };
    let ctx = Context::new().with_timeout(fs.get_dur("uplink-timeout"));
    if !load_failed {
        // An empty inventory after a read failure would delete every job on tickd.
        let tz = local_zone_name(app);
        let specs: Vec<_> = loaded
            .iter()
            .map(|lj| lj.job_spec(&cfg.host, &tz))
            .collect();
        rep.push_inventory(&ctx, &specs);
    }
    let mut runs: Vec<Run> = reports
        .iter()
        .flat_map(|rp| rp.runs.iter().map(|o| tick_shadow::to_run(o, &rp.job.id)))
        .collect();
    runs.sort_by_key(|r| r.started);
    for r in &runs {
        rep.record(r);
    }
    rep.flush(&ctx);
    app.out(&format!(
        "\npushed inventory and {} observed run(s) to {} as {}\n",
        runs.len(),
        cfg.url,
        cfg.host
    ));
    0
}
