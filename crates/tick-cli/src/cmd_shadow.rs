//! `tick shadow`: observe-only mode. Reads cron's own log lines; executes nothing and changes
//! nothing.
use crate::flags::FlagSet;
use crate::jobs::{LoadedJob, load_jobs, sort_loaded, sources_from_flags};
use crate::uplink::{ENV_SERVER, Reporter, add_uplink_flags, local_zone_name, uplink_config};
use crate::{App, journal_flag, local_time, parse_since};
use jiff::Timestamp;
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
        "log file with CRON lines, or - for stdin (repeatable; default: the journal when journald runs, only entries cron wrote; else /var/log/syslog, /var/log/cron, ..., whose lines any local user can forge)",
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
    let tz = tick_cronexpr::local();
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

/// Concatenates the requested logs, or finds the system's: the systemd journal when journald
/// runs (only entries cron itself wrote, see [`trusted_journal_lines`]), else the classic log
/// files. Lines in a log file cannot be told apart from ones any local user forged with
/// `logger -t CRON`; the journal records who sent each entry.
pub fn read_cron_logs(
    app: &App,
    paths: &[String],
    since: Timestamp,
) -> Result<(Vec<u8>, Vec<String>), String> {
    let mut paths: Vec<String> = paths.to_vec();
    let mut journal_err = None;
    if paths.is_empty() {
        let files: Vec<String> = DEFAULT_LOGS
            .iter()
            .filter(|p| Path::new(p).exists())
            .map(|p| p.to_string())
            .collect();
        if files.is_empty() || Path::new(JOURNALD_SOCKET).exists() {
            match read_journal(app, since) {
                Ok(x) => return Ok(x),
                Err(e) if files.is_empty() => return Err(e),
                Err(e) => {
                    app.err(&format!(
                        "tick: {e}; reading {} instead (lines there can be forged by any local user)\n",
                        files.join(", ")
                    ));
                    journal_err = Some(e);
                }
            }
        }
        paths = files;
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
    match journal_err {
        Some(e) if used.is_empty() => Err(e),
        _ => Ok((buf, used)),
    }
}

/// Present while journald runs.
const JOURNALD_SOCKET: &str = "/run/systemd/journal/socket";

/// cron's entries in the systemd journal since `since`, as `short-iso` lines.
fn read_journal(app: &App, since: Timestamp) -> Result<(Vec<u8>, Vec<String>), String> {
    let mut cmd = std::process::Command::new("journalctl");
    cmd.args([
        "--no-pager",
        "-q",
        "-o",
        "json",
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
    .stdin(std::process::Stdio::null());
    let out = tick_executor::supervise::output(&mut cmd);
    match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "no cron log found (tried journalctl and {}); pass --log FILE",
            DEFAULT_LOGS.join(", ")
        )),
        Err(e) => Err(format!("journalctl: {e}")),
        Ok(o) if !o.status.success() => Err(format!("journalctl: {}", o.status)),
        Ok(o) => {
            let (lines, forged) = trusted_journal_lines(&o.stdout);
            if forged > 0 {
                app.err(&format!(
                    "tick: ignored {forged} journal entr{} tagged as cron but not written by cron (another process used its name)\n",
                    if forged == 1 { "y" } else { "ies" }
                ));
            }
            Ok((lines, vec!["journalctl".to_string()]))
        }
    }
}

/// The `cron`/`crond` processes cron logs from, and the units it runs in.
const CRON_COMMS: &[&str] = &["cron", "crond"];
const CRON_UNITS: &[&str] = &["cron.service", "crond.service"];

/// Turns `journalctl -o json` output into the log lines [`tick_shadow`] parses, keeping only
/// entries cron itself wrote: `SYSLOG_IDENTIFIER` (what `-t CRON` matches) is whatever the
/// sender says, so anyone can `logger -t CRON` a fake run. The fields journald adds itself (the
/// `_`-prefixed ones) are trusted: an entry counts when it comes from root (`_UID=0`) and from
/// cron's process (`_COMM` cron or crond) or its unit (`_SYSTEMD_UNIT` cron.service or
/// crond.service). Root is required for the unit too, because a user's own cron jobs may run in
/// cron's unit. Returns the lines and how many entries were dropped for that reason (lines that
/// are not JSON, or lack a timestamp or message, are skipped without counting).
pub fn trusted_journal_lines(json: &[u8]) -> (Vec<u8>, usize) {
    use serde_json::Value;
    // A field journalctl printed as one value: a string, or bytes (an array of numbers) when it
    // is not valid UTF-8. A field sent more than once (an array of those) has no single value.
    fn field(e: &Value, k: &str) -> Option<String> {
        match e.get(k)? {
            Value::String(s) => Some(s.clone()),
            Value::Array(a) => {
                let b: Option<Vec<u8>> = a
                    .iter()
                    .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
                    .collect();
                Some(String::from_utf8_lossy(&b?).into_owned())
            }
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut forged = 0;
    for line in json.split(|&b| b == b'\n') {
        let Ok(e) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let (Some(us), Some(msg)) = (
            field(&e, "__REALTIME_TIMESTAMP").and_then(|t| t.parse::<i64>().ok()),
            field(&e, "MESSAGE"),
        ) else {
            continue;
        };
        let Ok(ts) = Timestamp::from_microsecond(us) else {
            continue;
        };
        let uid = field(&e, "_UID");
        let comm = field(&e, "_COMM");
        let unit = field(&e, "_SYSTEMD_UNIT");
        let from_cron = uid.as_deref() == Some("0")
            && (comm.as_deref().is_some_and(|c| CRON_COMMS.contains(&c))
                || unit.as_deref().is_some_and(|u| CRON_UNITS.contains(&u)));
        if !from_cron {
            forged += 1;
            continue;
        }
        let host = field(&e, "_HOSTNAME").unwrap_or_else(|| "localhost".into());
        let ident = field(&e, "SYSLOG_IDENTIFIER").unwrap_or_else(|| "CRON".into());
        let pid = field(&e, "_PID").unwrap_or_else(|| "0".into());
        let one_line = |s: &str| s.replace(['\n', '\r', ' '], "_");
        let msg = msg.replace(['\n', '\r'], " ");
        out.extend_from_slice(
            format!(
                "{ts} {} {}[{}]: {msg}\n",
                one_line(&host),
                one_line(&ident),
                one_line(&pid)
            )
            .as_bytes(),
        );
    }
    (out, forged)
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

#[cfg(test)]
mod tests {
    use super::trusted_journal_lines;

    /// One `journalctl -o json` line: cron's own fields plus `extra` (JSON members).
    fn entry(pid: u32, msg: &str, extra: &str) -> String {
        format!(
            r#"{{"__REALTIME_TIMESTAMP":"1798150620000000","_HOSTNAME":"web1","SYSLOG_IDENTIFIER":"CRON","_PID":"{pid}","MESSAGE":"{msg}",{extra}}}"#
        )
    }

    fn observed(json: &str) -> (Vec<tick_shadow::Observed>, usize) {
        let (lines, forged) = trusted_journal_lines(json.as_bytes());
        let obs = tick_shadow::parse_log(&lines[..], None, Some(jiff::tz::TimeZone::UTC)).unwrap();
        (obs, forged)
    }

    #[test]
    fn journal_entries_from_cron_count() {
        let json = [
            entry(
                3998,
                "(root) CMD (/usr/local/bin/backup.sh)",
                r#""_UID":"0","_COMM":"cron","_SYSTEMD_UNIT":"cron.service""#,
            ),
            entry(
                3998,
                "(CRON) error (grandchild #3999 failed with exit status 3)",
                r#""_UID":"0","_COMM":"cron","_SYSTEMD_UNIT":"cron.service""#,
            ),
            // cronie on RHEL, known by its unit only.
            entry(
                4100,
                "(alice) CMD (/home/alice/report.sh)",
                r#""_UID":"0","_COMM":"crond-child","_SYSTEMD_UNIT":"crond.service""#,
            ),
        ]
        .join("\n");
        let (obs, forged) = observed(&json);
        assert_eq!(forged, 0);
        assert_eq!(obs.len(), 2, "{obs:?}");
        assert_eq!(obs[0].command, "/usr/local/bin/backup.sh");
        assert_eq!(obs[0].user, "root");
        assert_eq!(obs[0].host, "web1");
        assert_eq!(obs[0].pid, 3998);
        assert_eq!((obs[0].exit_known, obs[0].exit_code), (true, 3));
        assert_eq!(obs[0].time.as_second(), 1798150620);
        assert_eq!(obs[1].user, "alice");
    }

    #[test]
    fn forged_journal_entries_are_ignored() {
        let json = [
            // logger -t CRON '(root) CMD (backup)' from a user's shell.
            entry(
                5000,
                "(root) CMD (/usr/local/bin/backup.sh)",
                r#""_UID":"1000","_COMM":"logger","_SYSTEMD_UNIT":"session-3.scope""#,
            ),
            // The same from a process that renamed itself cron.
            entry(
                5001,
                "(root) CMD (/usr/local/bin/backup.sh)",
                r#""_UID":"1000","_COMM":"cron","_SYSTEMD_UNIT":"user@1000.service""#,
            ),
            // From a user's own cron job, which runs in cron's unit.
            entry(
                5002,
                "(root) CMD (/usr/local/bin/backup.sh)",
                r#""_UID":"1000","_COMM":"logger","_SYSTEMD_UNIT":"cron.service""#,
            ),
            // Root, but neither cron's process nor its unit; and no trusted fields at all.
            entry(5003, "(root) CMD (x)", r#""_UID":"0","_COMM":"logger""#),
            entry(5004, "(root) CMD (x)", r#""SYSLOG_PID":"1""#),
            // A field sent twice has no single value.
            entry(
                5005,
                "(root) CMD (x)",
                r#""_UID":["0","1000"],"_COMM":"cron""#,
            ),
        ]
        .join("\n");
        let (obs, forged) = observed(&json);
        assert!(obs.is_empty(), "{obs:?}");
        assert_eq!(forged, 6);
    }

    #[test]
    fn journal_lines_survive_odd_fields() {
        // Not JSON, no message, binary message (bytes), newline in the message, spaces in the host.
        let json = [
            "not json".to_string(),
            r#"{"__REALTIME_TIMESTAMP":"1","_UID":"0","_COMM":"cron"}"#.to_string(),
            format!(
                r#"{{"__REALTIME_TIMESTAMP":"1798150620000000","_HOSTNAME":"a b","SYSLOG_IDENTIFIER":"CRON","_PID":"7","_UID":"0","_COMM":"cron","MESSAGE":{:?}}}"#,
                "(root) CMD (echo é)".as_bytes()
            ),
            entry(8, "(root) CMD (a)\\nfake 2026-01-01T00:00:00Z h CRON[9]: (root) CMD (b)", r#""_UID":"0","_COMM":"cron""#),
        ]
        .join("\n");
        let (obs, forged) = observed(&json);
        assert_eq!(forged, 0);
        let cmds: Vec<_> = obs.iter().map(|o| o.command.as_str()).collect();
        assert_eq!(cmds.len(), 2, "{obs:?}");
        assert_eq!(cmds[0], "echo é");
        // The embedded newline did not start a second, forged line.
        assert!(
            cmds[1].starts_with("a)") && cmds[1].ends_with("(b"),
            "{cmds:?}"
        );
        assert_eq!(obs[0].host, "a_b");
    }
}
