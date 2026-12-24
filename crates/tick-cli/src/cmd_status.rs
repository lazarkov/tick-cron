//! `tick status`: last and next run of every job.
use crate::flags::FlagSet;
use crate::jobs::{LoadedJob, load_jobs, sort_loaded, sources_from_flags};
use crate::{App, journal_flag, local_time, status_str};
use jiff::Timestamp;
use std::collections::BTreeMap;
use std::path::PathBuf;
use tick_api::Run;
use tick_assert::go;
use tick_journal::{JobLister, JobSummary, Store};

pub fn cmd_status(app: &App, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("status");
    journal_flag(&mut fs, app);
    fs.list(
        "crontab",
        "user crontab file (repeatable; default: system crontabs as root, else crontab -l)",
    );
    fs.list(
        "system",
        "system crontab file with a user column (repeatable)",
    );
    fs.bool(
        "journal-only",
        false,
        "do not read crontabs; list only jobs in the journal",
    );
    if app.parse_flags(&mut fs, args).is_err() {
        return 2;
    }
    let now = Timestamp::now();

    let mut summaries: BTreeMap<String, JobSummary> = BTreeMap::new();
    let jpath = PathBuf::from(fs.get_str("journal"));
    if jpath.exists() {
        let store = match tick_journal::Sqlite::open(&jpath) {
            Ok(s) => s,
            Err(e) => return app.errorf(&e.to_string()),
        };
        let jobs = store.jobs();
        let _ = store.close();
        match jobs {
            Ok(jobs) => summaries.extend(jobs.into_iter().map(|j| (j.job_id.clone(), j))),
            Err(e) => return app.errorf(&e.to_string()),
        }
    }

    let mut loaded: Vec<LoadedJob> = Vec::new();
    if !fs.get_bool("journal-only") {
        let l = load_jobs(
            app,
            &sources_from_flags(&fs.get_list("crontab"), &fs.get_list("system")),
        );
        for w in &l.warnings {
            app.err(&format!("tick: {w}\n"));
        }
        if let Some(e) = &l.err {
            app.err(&format!("tick: {e}; showing journal only\n"));
        }
        loaded = l.jobs;
        sort_loaded(&mut loaded);
    }

    let row = |a: &str, b: &str, c: &str, d: &str, e: &str| {
        let [a, b, c, d, e] = [a, b, c, d, e].map(crate::cmd_logs::printable);
        format!("{a:<28} {b:<16} {c:<22} {d:<22} {e}\n")
    };
    let mut s = row("JOB", "SCHEDULE", "LAST RUN", "NEXT RUN", "LAST FAILURE");
    for lj in &loaded {
        let next = match (&lj.err, lj.reboot, &lj.schedule) {
            (Some(e), _, _) => format!("error: {e}"),
            (None, true, _) => "at boot".to_string(),
            (None, false, Some(sch)) => sch
                .next(now)
                .map_or_else(|| "-".to_string(), |t| local_time(t, "%Y-%m-%d %H:%M:%S")),
            _ => "-".to_string(),
        };
        let sum = summaries.get(&lj.id);
        s.push_str(&row(
            &lj.id,
            &lj.entry.schedule,
            &last_run(sum.and_then(|x| x.last.as_ref())),
            &next,
            &last_failure(sum.and_then(|x| x.last_failure.as_ref()), now),
        ));
    }
    for (id, sum) in &summaries {
        if loaded.iter().any(|l| &l.id == id) {
            continue;
        }
        s.push_str(&row(
            id,
            "(not in crontab)",
            &last_run(sum.last.as_ref()),
            "-",
            &last_failure(sum.last_failure.as_ref(), now),
        ));
    }
    if loaded.is_empty() && summaries.is_empty() {
        s.push_str("no jobs found\n");
    }
    app.out(&s);
    0
}

fn last_run(r: Option<&Run>) -> String {
    match r {
        None => "never".to_string(),
        Some(r) => format!(
            "{} {}",
            local_time(r.started, "%m-%d %H:%M"),
            status_str(r.status)
        ),
    }
}

fn last_failure(r: Option<&Run>, now: Timestamp) -> String {
    let Some(r) = r else { return "-".to_string() };
    let mut reason = r.reason.clone();
    if reason.len() > 60 {
        let mut cut = 60;
        while !reason.is_char_boundary(cut) {
            cut -= 1;
        }
        reason = format!("{}…", &reason[..cut]);
    }
    let ago = go::format_nanos(go::round_nanos(
        go::nanos_between(r.started, now),
        go::MINUTE,
    ));
    format!("{ago} ago: {reason}")
}
