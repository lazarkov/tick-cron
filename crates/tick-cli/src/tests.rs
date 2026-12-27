//! Ports of the Go `cmd/tick` tests (cli, cmd_exec, agent, e2e). The control plane is the
//! in-memory [`FakeCp`] behind the `Uplink` trait; crontabs go through the test parser.
use crate::cmd_doctor::cmd_doctor;
use crate::cmd_exec::{cmd_exec, exec_exit_code};
use crate::cmd_logs::cmd_logs;
use crate::cmd_run::{Daemon, cmd_run};
use crate::cmd_shadow::{cmd_shadow, read_cron_logs};
use crate::cmd_status::cmd_status;
use crate::crond::{
    Process, find_cron_daemons, list_processes, parse_ps, proc_processes, warn_if_cron_running,
};
use crate::crontab::{Entry, Kind};
use crate::flags::FlagSet;
use crate::jobs::{
    CRONTAB_L, LoadedJob, Source, default_sources, dir_sources, load_jobs, scheduler_jobs,
    sort_loaded, sources_from_flags,
};
use crate::testsupport::*;
use crate::uplink::*;
use crate::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use tick_executor::Context;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tick_api::{AssertionResult, JobSpec, Run, RunStatus};
use tick_assert::go;
use tick_journal::{Query, Store};
use tick_scheduler::Options;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn write(p: &Path, text: &str) {
    std::fs::write(p, text).unwrap();
}

fn p(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn collect_log() -> (Arc<Mutex<Vec<String>>>, tick_scheduler::LogFn) {
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let l = logs.clone();
    (
        logs,
        Arc::new(move |m: &str| l.lock().unwrap().push(m.to_string())),
    )
}

// ---- cmd_exec_test.go ----

#[test]
fn parse_flags_interleaved() {
    let mut fs = FlagSet::new("x");
    fs.bool("failed", false, "");
    fs.string("since", "", "");
    let pos = flags::parse_flags(
        &mut fs,
        &s(&["backup", "--failed", "--since", "24h", "--", "ls", "-la"]),
        &mut Vec::new(),
    )
    .unwrap();
    assert!(fs.get_bool("failed"));
    assert_eq!(fs.get_str("since"), "24h");
    assert_eq!(pos.join(" "), "backup ls -la");
}

#[test]
fn shell_command_quoting() {
    let cases: &[(&str, &[&str])] = &[
        ("echo hi | tr a-z A-Z", &["echo hi | tr a-z A-Z"]),
        ("ls -la /tmp", &["ls", "-la", "/tmp"]),
        (
            r#"sh -c 'echo "$1"' x 'it'\''s'"#,
            &["sh", "-c", r#"echo "$1""#, "x", "it's"],
        ),
        ("printf '' done", &["printf", "", "done"]),
    ];
    for (want, args) in cases {
        assert_eq!(shell_command(&s(args)), *want);
    }
}

#[test]
fn parse_since_forms() {
    let tz = tick_cronexpr::local();
    let now = jiff::civil::date(2026, 12, 3)
        .at(12, 0, 0, 0)
        .to_zoned(tz.clone())
        .unwrap()
        .timestamp();
    assert_eq!(
        parse_since("2d", now, &tz).unwrap(),
        Some(go::add_nanos(now, -48 * go::HOUR))
    );
    let d = parse_since("2026-12-01", now, &tz).unwrap().unwrap();
    assert_eq!(d.to_zoned(tz.clone()).day(), 1);
    assert!(parse_since("2026-12-01 10:30", now, &tz).unwrap().is_some());
    assert!(parse_since("2026-12-01T10:30", now, &tz).unwrap().is_some());
    assert_eq!(
        parse_since("2026-12-01T10:30:00Z", now, &tz).unwrap(),
        Some(utc(2026, 12, 1, 10, 30, 0))
    );
    assert_eq!(parse_since("", now, &tz).unwrap(), None);
    assert!(parse_since("yesterday", now, &tz).is_err());
}

#[test]
fn dir_sources_skip_junk() {
    let dir = tempfile::tempdir().unwrap();
    for n in [
        "alice",
        ".hidden",
        "bob~",
        "x.dpkg-old",
        "carol",
        "y.rpmnew",
        "cron.update",
    ] {
        write(&dir.path().join(n), "");
    }
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let names: Vec<String> = dir_sources(dir.path(), Kind::User)
        .into_iter()
        .map(|s| s.owner)
        .collect();
    assert_eq!(names.join(","), "alice,carol");
    assert!(dir_sources(&dir.path().join("missing"), Kind::User).is_empty());
    assert!(
        dir_sources(dir.path(), Kind::System)
            .iter()
            .all(|s| s.owner.is_empty())
    );
}

#[test]
fn spool_scan_removes_busybox_update_note() {
    // BusyBox crontab (Alpine) leaves "cron.update" in the spool for crond; tick, as crond
    // does, deletes it and never loads it as a crontab.
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("alice"), "* * * * * true\n");
    write(&dir.path().join("cron.update"), "alice\n");
    let spool = |clean| {
        crate::jobs::Spool::new(
            dir.path().join(".cron.hostname"),
            std::sync::Arc::new(|| "h".to_string()),
            clean,
        )
    };
    let dirs = [(dir.path().to_path_buf(), Kind::User)];
    let logs = std::cell::RefCell::new(Vec::new());
    let found = spool(false).sources(&dirs, &|l| logs.borrow_mut().push(l.to_string()));
    assert_eq!(
        found.iter().map(|s| s.owner.as_str()).collect::<Vec<_>>(),
        ["alice"]
    );
    assert!(
        dir.path().join("cron.update").exists(),
        "kept without clean"
    );
    let found = spool(true).sources(&dirs, &|l| logs.borrow_mut().push(l.to_string()));
    assert_eq!(found.len(), 1);
    assert!(
        !dir.path().join("cron.update").exists(),
        "removed by the root scan"
    );
    assert!(dir.path().join("alice").exists());
    assert!(
        logs.borrow().iter().all(|l| !l.contains("cron.update")),
        "{:?}",
        logs.borrow()
    );
}

#[test]
fn load_jobs_reports_unreadable() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let l = load_jobs(
        &t.app,
        &[Source::new(&p(&dir.path().join("missing")), Kind::User)],
    );
    assert!(l.err.is_some());
    assert_eq!(l.warnings.len(), 1, "{:?}", l.warnings);
    // A file the parser cannot read at all is a warning too.
    let bad = dir.path().join("bad");
    std::fs::write(&bad, [0xff, 0xfe]).unwrap();
    let l = load_jobs(&t.app, &[Source::new(&p(&bad), Kind::User)]);
    assert!(l.err.is_some() && l.warnings.len() == 1);
}

#[test]
fn exec_end_to_end() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let jpath = dir.path().join("j.db");
    t.setenv(tick_journal::ENV_PATH, &p(&jpath));
    let out = dir.path().join("out");
    let script = format!("echo run >> {}; exit 4", p(&out));
    let code = t.run(
        cmd_exec,
        &[
            "--job",
            "e2e",
            "--quiet",
            "--retries",
            "1",
            "--backoff",
            "1ms",
            "--",
            "sh",
            "-c",
            &script,
        ],
    );
    assert_eq!(code, 4, "{}", t.err_text());
    let code = t.run(
        cmd_exec,
        &[
            "--job",
            "e2e-timeout",
            "--quiet",
            "--timeout",
            "100ms",
            "--",
            "sleep 5",
        ],
    );
    assert_eq!(code, 124, "{}", t.err_text());
    {
        let store = tick_journal::Sqlite::open(&jpath).unwrap();
        let runs = store
            .runs(&Query {
                job_id: "e2e".into(),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!((runs[0].attempt, runs[1].attempt), (2, 1));
        assert_eq!(runs[0].status, RunStatus::Failed);
        assert!(!runs[0].host.is_empty());
        let _ = store.close();
    }
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "run\nrun\n");
    assert_eq!(
        t.run(cmd_logs, &["e2e", "--failed", "--journal", &p(&jpath)]),
        0
    );
    assert_eq!(
        t.run(cmd_status, &["--journal-only", "--journal", &p(&jpath)]),
        0
    );
    assert!(t.take_out().contains("e2e-timeout"));

    // Output passes through unless --quiet; --cron-env and --expect.
    let code = t.run(
        cmd_exec,
        &[
            "--job",
            "loud",
            "--cron-env",
            "--expect",
            "stdout~=hi",
            "--",
            "echo hi",
        ],
    );
    assert_eq!(code, 0, "{}", t.err_text());
    assert!(t.take_out().contains("hi"));
    let code = t.run(
        cmd_exec,
        &[
            "--job",
            "assert",
            "--quiet",
            "--expect",
            "expect.stdout~=nope",
            "--",
            "echo hi",
        ],
    );
    assert_eq!(code, 1);
    assert_eq!(
        t.run(
            cmd_exec,
            &["--job", "x", "--expect", "novalue", "--", "true"]
        ),
        1
    );
    assert_eq!(
        t.run(
            cmd_exec,
            &["--job", "x", "--quiet", "--expect", "bogus=1", "--", "true"]
        ),
        0
    );
    assert!(t.err_text().contains("warning"));
    // Usage errors.
    assert_eq!(t.run(cmd_exec, &["--", "true"]), 2);
    assert_eq!(t.run(cmd_exec, &["--job", "x"]), 2);
    assert_eq!(t.run(cmd_exec, &["--nope"]), 2);
    // The journal never stops the job.
    let code = t.run(
        cmd_exec,
        &[
            "--job",
            "nj",
            "--quiet",
            "--journal",
            "/dev/null/x/j.db",
            "--",
            "true",
        ],
    );
    assert_eq!(code, 0);
    assert!(t.err_text().contains("journal unavailable"));
}

#[test]
fn exec_skipped_by_lock() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    t.setenv(tick_journal::ENV_PATH, &p(&dir.path().join("j.db")));
    let locks = dir.path().join("locks");
    std::fs::create_dir_all(&locks).unwrap();
    let _held = tick_executor::acquire_lock(&tick_executor::lock_path(&locks, "busy")).unwrap();
    let code = t.run(
        cmd_exec,
        &[
            "--job",
            "busy",
            "--quiet",
            "--lock-dir",
            &p(&locks),
            "--",
            "exit 3",
        ],
    );
    assert_eq!(code, 0);
    assert!(t.err_text().contains("busy: skipped"), "{}", t.err_text());
}

#[test]
fn exec_exit_codes() {
    let t = TestApp::new();
    let run = |status, exit_code, reason: &str| Run {
        status,
        exit_code,
        reason: reason.into(),
        ..tick_executor::blank_run("j", "h")
    };
    let cases = [
        (run(RunStatus::Succeeded, 0, ""), 0),
        (run(RunStatus::Skipped, 0, ""), 0),
        (run(RunStatus::TimedOut, 143, ""), 124),
        (run(RunStatus::Failed, 0, "assertion failed"), 1),
        (run(RunStatus::Failed, -1, ""), 1),
        (run(RunStatus::Failed, 7, ""), 7),
    ];
    for (r, want) in cases {
        assert_eq!(exec_exit_code(&t.app, &r), want, "{r:?}");
    }
}

const REAL_CRONTAB: &str = "SHELL=/bin/bash
PATH=/usr/local/bin:/usr/bin:/bin
# tick: name=nightly-db retries=3 backoff=30s timeout=2h catchup=true
# tick: expect.file=/backups/db-*.sql.gz expect.newer=25h expect.minsize=1MB
0 2 * * * /usr/local/bin/backup.sh
*/5 * * * * echo hi
@reboot /opt/start.sh
";

#[test]
fn jobs_share_schedules_ids_and_settings() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crontab");
    write(
        &path,
        "0 * * * * a\n0 * * * * b\nCRON_TZ=UTC\n0 * * * * c\n5 * * * * d\n",
    );
    let l = load_jobs(&t.app, &[Source::new(&p(&path), Kind::User)]);
    let jobs = scheduler_jobs(&l.jobs, dir.path(), &|_| {});
    assert_eq!(jobs.len(), 4);
    let sched = |i: usize| jobs[i].schedule.clone().unwrap();
    assert!(Arc::ptr_eq(&sched(0), &sched(1)), "same schedule and zone");
    assert!(!Arc::ptr_eq(&sched(0), &sched(2)), "another zone");
    assert!(!Arc::ptr_eq(&sched(0), &sched(3)));
    for j in &jobs {
        assert!(Arc::ptr_eq(&j.id, &j.spec.job_id));
        assert!(Arc::ptr_eq(
            j.spec.lock_dir.as_ref().unwrap(),
            jobs[0].spec.lock_dir.as_ref().unwrap()
        ));
        assert!(Arc::ptr_eq(&j.spec.user, &jobs[0].spec.user));
    }
}

#[test]
fn load_jobs_with_real_parser() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crontab");
    write(&path, REAL_CRONTAB);
    let l = load_jobs(&t.app, &[Source::new(&p(&path), Kind::User)]);
    assert!(l.err.is_none(), "{:?}", l.warnings);
    assert_eq!(l.jobs.len(), 3, "{:?}", l.warnings);
    let db = l
        .jobs
        .iter()
        .find(|j| j.id == "nightly-db")
        .expect("nightly-db");
    assert!(db.err.is_none() && db.schedule.is_some());
    assert_eq!(db.opts.retries, 3);
    assert!(db.opts.catch_up);
    assert_eq!(db.opts.expect.len(), 3);
    let tz = tick_cronexpr::local();
    let from = jiff::civil::date(2026, 12, 3)
        .at(12, 0, 0, 0)
        .to_zoned(tz.clone())
        .unwrap()
        .timestamp();
    let next = db
        .schedule
        .as_ref()
        .unwrap()
        .next(from)
        .unwrap()
        .to_zoned(tz);
    assert_eq!((next.hour(), next.day()), (2, 4));

    let jobs = scheduler_jobs(&l.jobs, dir.path(), &|_| {});
    assert_eq!(jobs.len(), 3);
    for j in &jobs {
        let env = j.spec.env.as_ref().unwrap();
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some("/usr/local/bin:/usr/bin:/bin"),
            "{}",
            j.id
        );
        assert_eq!(env.get("SHELL").map(String::as_str), Some("/bin/bash"));
        assert!(j.spec.lock);
        if &*j.id == "nightly-db" {
            assert_eq!(j.spec.timeout, Duration::from_secs(7200));
            assert!(j.catch_up);
        }
        if j.id.starts_with("start.sh-") {
            assert!(j.reboot, "@reboot not detected: {}", j.id);
        }
        if j.id.starts_with("echo-") {
            assert!(j.schedule.is_some());
        }
    }
}

// ---- cli_test.go ----

#[test]
fn cmd_run_starts_and_stops() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    t.cp_env(dir.path());
    t.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
    let tab = dir.path().join("crontab");
    write(
        &tab,
        "CRON_TZ=UTC\n# tick: name=nightly late=30m\n0 2 * * * /bin/true\n@reboot /bin/true\n",
    );
    let code = t.run(
        cmd_run,
        &[
            "--crontab",
            &p(&tab),
            "--lock-dir",
            &p(&dir.path().join("locks")),
        ],
    );
    assert_eq!(code, 0, "{}", t.err_text());
    // The inventory queued at load is pushed by the shutdown flush.
    let st = t.cp.st();
    let rec = st.jobs.get("web1:nightly").expect("inventory");
    assert_eq!(rec.timezone, "UTC");
    assert_eq!(rec.annotations.get("late").map(String::as_str), Some("30m"));
    assert_eq!(st.jobs.len(), 2);
    assert!(
        t.err_text()
            .contains("reporting to the control plane as web1")
    );
}

#[test]
fn cmd_run_errors() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    t.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
    let sp = p(dir.path());
    let bad_journal = p(&dir.path().join("no").join("such\0").join("j"));
    let cases: Vec<(Vec<&str>, i32)> = vec![
        (vec!["--nope"], 2),
        (vec!["--server", "https://x"], 1), // no token
        (
            vec!["--server", "ftp://x", "--token", "t", "--spool", &sp],
            1,
        ), // bad URL
        (vec!["--journal", &bad_journal], 1), // journal cannot open
    ];
    for (args, code) in cases {
        assert_eq!(t.run(cmd_run, &args), code, "{args:?}");
    }
}

#[test]
fn daemon_without_server() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let tab = dir.path().join("crontab");
    write(
        &tab,
        "CRON_TZ=UTC\n# tick: name=tock\n*/5 * * * * echo tock\n",
    );
    let clock = FakeClock::new(utc(2026, 3, 2, 10, 3, 0));
    let (logs_tx, logs_rx) = crossbeam_channel::unbounded::<String>();
    let (hup_tx, hup_rx) = crossbeam_channel::bounded(1);
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let mut d = Daemon::new(
        vec![Source::new(&p(&tab), Kind::User)],
        dir.path().join("j.db"),
        dir.path().join("locks"),
        Arc::new(move |m: &str| {
            let _ = logs_tx.send(m.trim().to_string());
        }),
    );
    d.host = "h".into();
    d.clock = Some(clock.clone());
    d.hup = Some(hup_rx);
    d.started = Some(started_tx);
    let jpath = d.journal_path.clone();
    let ctx = Context::new();
    let app = t.app.clone();
    let c2 = ctx.clone();
    let done = std::thread::spawn(move || d.run(&app, &c2));
    started_rx.recv_timeout(Duration::from_secs(20)).unwrap();
    clock.wait_sleeping();
    clock.drain_sleeps();
    clock.set(utc(2026, 3, 2, 10, 5, 0));
    clock.wait_sleeping();

    // SIGHUP reloads the edited crontab without a restart.
    write(
        &tab,
        "CRON_TZ=UTC\n# tick: name=tock\n*/5 * * * * echo tock\n# tick: name=tick\n0 * * * * echo tick\n",
    );
    hup_tx.send(()).unwrap();
    wait_log(&logs_rx, "scheduler: reloaded 2 job(s)");

    ctx.cancel();
    done.join().unwrap().unwrap();
    let store = tick_journal::Sqlite::open(&jpath).unwrap();
    let runs = store
        .runs(&Query {
            job_id: "tock".into(),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].status, RunStatus::Succeeded);
    assert_eq!(runs[0].host, "h");
    assert_eq!(runs[0].stdout_tail.trim(), "tock");
}

/// Linux: an edited crontab and a new file in a crontab directory reload at once, with no
/// SIGHUP and no polling.
#[cfg(target_os = "linux")]
#[test]
fn file_notifications_reload_edits_and_new_crontabs() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let tab = dir.path().join("crontab");
    let cron_d = dir.path().join("cron.d");
    write(&tab, "# tick: name=a\n0 * * * * true\n");
    let (logs_tx, logs_rx) = crossbeam_channel::unbounded::<String>();
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let mut d = Daemon::new(
        vec![Source::new(&p(&tab), Kind::User)],
        dir.path().join("j.db"),
        dir.path().join("locks"),
        Arc::new(move |m: &str| {
            let _ = logs_tx.send(m.trim().to_string());
        }),
    );
    d.dirs = vec![(cron_d.clone(), Kind::System)]; // created later
    d.changes = Some(crate::Changes::new().expect("inotify"));
    d.reload_every = Duration::from_secs(3600);
    d.started = Some(started_tx);
    let scope_changes = d.changes.clone().unwrap();
    let pump = std::thread::spawn(move || {
        for _ in 0..400 {
            scope_changes.pump(); // what the signal thread does
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let ctx = Context::new();
    let (app, c2) = (t.app.clone(), ctx.clone());
    let done = std::thread::spawn(move || d.run(&app, &c2));
    started_rx.recv_timeout(Duration::from_secs(20)).unwrap();

    write(
        &tab,
        "# tick: name=a\n0 * * * * true\n# tick: name=b\n0 * * * * true\n",
    );
    wait_log(&logs_rx, "scheduler: reloaded 2 job(s)");
    std::fs::create_dir(&cron_d).unwrap();
    write(
        &cron_d.join("extra"),
        "# tick: name=c\n0 * * * * root true\n",
    );
    wait_log(&logs_rx, "scheduler: reloaded 3 job(s)");

    ctx.cancel();
    done.join().unwrap().unwrap();
    drop(pump);
}

fn wait_log(logs: &crossbeam_channel::Receiver<String>, want: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match logs.recv_timeout(left) {
            Ok(l) if l.contains(want) => return,
            Ok(_) => {}
            Err(_) => panic!("no log line {want:?}"),
        }
    }
}

#[test]
fn doctor_cli() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let tab = dir.path().join("crontab");
    write(&tab, "# tick: name=report\n0 1 * * * echo report\n");
    let code = t.run(
        cmd_doctor,
        &[
            "--static",
            "--current-env",
            "--crontab",
            &p(&tab),
            "--job",
            "report",
        ],
    );
    assert_eq!(code, 0, "{}", t.err_text());
    let out = t.take_out();
    assert!(out.contains("job report ("), "{out}");
    // A single word naming a job works without --job.
    assert_eq!(
        t.run(
            cmd_doctor,
            &["--static", "--current-env", "--crontab", &p(&tab), "report"]
        ),
        0
    );
    assert!(t.take_out().contains("job report ("));
    assert_eq!(
        t.run(
            cmd_doctor,
            &["--current-env", "--timeout", "10s", "echo", "hi"]
        ),
        0,
        "{}",
        t.err_text()
    );
    let missing = p(&dir.path().join("none"));
    let tabs = p(&tab);
    let cases: Vec<(Vec<&str>, i32)> = vec![
        (vec![], 2),
        (vec!["--nope"], 2),
        (vec!["--static", "--crontab", &tabs, "--job", "missing"], 1),
        (vec!["--static", "--crontab", &missing, "--job", "x"], 1),
    ];
    for (args, code) in cases {
        assert_eq!(t.run(cmd_doctor, &args), code, "{args:?}");
    }
}

#[test]
fn logs_and_status_cli() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let jpath = dir.path().join("j.db");
    let jp = p(&jpath);
    let now = Timestamp::now();
    {
        let store = tick_journal::Sqlite::open(&jpath).unwrap();
        store
            .put(&Run {
                id: "1".into(),
                job_id: "backup".into(),
                host: "h".into(),
                scheduled: None,
                started: go::add_nanos(now, -go::HOUR),
                finished: Some(go::add_nanos(now, -go::HOUR + go::SECOND)),
                status: RunStatus::Failed,
                exit_code: 2,
                attempt: 2,
                reason: "exit status 2".into(),
                stdout_tail: "line1\nline2\n".into(),
                stderr_tail: "oops".into(),
                assertions: vec![
                    AssertionResult {
                        key: "expect.file".into(),
                        ok: false,
                        detail: "no file".into(),
                    },
                    AssertionResult {
                        key: "expect.exit".into(),
                        ok: true,
                        detail: String::new(),
                    },
                ],
            })
            .unwrap();
        store
            .put(&Run {
                id: "2".into(),
                job_id: "backup".into(),
                host: "h".into(),
                scheduled: None,
                started: go::add_nanos(now, -go::MINUTE),
                finished: Some(now),
                status: RunStatus::Succeeded,
                exit_code: 0,
                attempt: 1,
                reason: String::new(),
                stdout_tail: String::new(),
                stderr_tail: String::new(),
                assertions: vec![],
            })
            .unwrap();
        let _ = store.close();
    }
    assert_eq!(
        t.run(cmd_logs, &["backup", "--journal", &jp, "--output"]),
        0
    );
    let out = t.take_out();
    for want in [
        "attempt 2",
        "FAIL expect.file: no file",
        "ok   expect.exit",
        "--- stdout",
        "    line2",
        "--- stderr",
    ] {
        assert!(out.contains(want), "logs output lacks {want:?}:\n{out}");
    }
    t.run(cmd_logs, &["--journal", &jp, "--json", "--failed"]);
    let r: Run = serde_json::from_str(t.take_out().trim()).unwrap();
    assert_eq!(r.id, "1");
    t.run(cmd_logs, &["nothing", "--journal", &jp]);
    assert!(t.take_out().contains("no runs match"));
    assert_eq!(
        t.run(
            cmd_logs,
            &["--journal", &jp, "--since", "2h", "--limit", "1"]
        ),
        0
    );
    assert_eq!(
        t.take_out()
            .lines()
            .filter(|l| l.contains("backup"))
            .count(),
        1
    );
    let missing = p(&dir.path().join("missing.db"));
    let bad: Vec<Vec<&str>> = vec![
        vec!["a", "b", "--journal", &jp],
        vec!["--since", "later", "--journal", &jp],
        vec!["--journal", &missing],
        vec!["--bogus"],
    ];
    for args in bad {
        assert_ne!(t.run(cmd_logs, &args), 0, "{args:?}");
    }

    let tab = dir.path().join("crontab");
    write(
        &tab,
        "# tick: name=backup\n0 2 * * * /b.sh\n@reboot /start.sh\n61 * * * * /bad\n",
    );
    assert_eq!(
        t.run(cmd_status, &["--journal", &jp, "--crontab", &p(&tab)]),
        0,
        "{}",
        t.err_text()
    );
    let out = t.take_out();
    for want in ["backup", "0 2 * * *", "@reboot", "succeeded"] {
        assert!(out.contains(want), "status output lacks {want:?}:\n{out}");
    }
    assert_eq!(t.run(cmd_status, &["--bogus"]), 2);
}

#[test]
fn sources() {
    let srcs = sources_from_flags(&s(&["/u"]), &s(&["/s"]));
    assert_eq!(srcs.len(), 2);
    assert_eq!((srcs[0].kind, srcs[1].kind), (Kind::User, Kind::System));
    let def = default_sources();
    assert!(!def.is_empty());
    if !tick_executor::is_root() {
        assert_eq!(def[0].path, CRONTAB_L);
    }
    // "crontab -l" never fails the load: no crontab is an empty one, a missing binary a warning.
    let t = TestApp::new();
    let empty = tempfile::tempdir().unwrap();
    t.setenv("PATH", &p(empty.path()));
    let err = Source::new(CRONTAB_L, Kind::User).read(&t.app).unwrap_err();
    assert!(err.contains("crontab -l"), "{err}");
    // A fake crontab binary: "no crontab" is empty, other failures are errors.
    let bin = empty.path().join("crontab");
    write_script(
        &bin,
        "#!/bin/sh\necho \"no crontab for $USER\" >&2\nexit 1\n",
    );
    assert_eq!(
        Source::new(CRONTAB_L, Kind::User).read(&t.app).unwrap(),
        Vec::<u8>::new()
    );
    write(&bin, "#!/bin/sh\necho broken >&2\nexit 2\n");
    assert!(Source::new(CRONTAB_L, Kind::User).read(&t.app).is_err());
    write(&bin, "#!/bin/sh\necho '0 1 * * * /x'\n");
    assert_eq!(
        Source::new(CRONTAB_L, Kind::User).read(&t.app).unwrap(),
        b"0 1 * * * /x\n"
    );
}

#[test]
fn load_jobs_details() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let sys = dir.path().join("system");
    write(
        &sys,
        "CRON_TZ=Nowhere/Land\n0 1 * * * root /a.sh\nCRON_TZ=UTC\n# tick: name=dup retries=x\n0 2 * * * root /b.sh\n# tick: name=dup\n0 3 * * * daemon /c.sh\n",
    );
    let mut l = load_jobs(&t.app, &[Source::new(&p(&sys), Kind::System)]);
    assert!(l.err.is_none());
    sort_loaded(&mut l.jobs);
    let all = l.warnings.join("\n");
    for want in ["retries=\"x\"", "job name \"dup\" is used more than once"] {
        assert!(all.contains(want), "warnings lack {want:?}:\n{all}");
    }
    assert_eq!(l.jobs.len(), 3);
    for j in &l.jobs {
        if j.id.starts_with("dup@") {
            assert!(j.owner == "root" || j.owner == "daemon", "{}", j.owner);
        }
    }
    let bad = l.jobs.iter().find(|j| j.entry.command == "/a.sh").unwrap();
    assert!(
        bad.err
            .as_deref()
            .unwrap_or("")
            .contains("CRON_TZ=Nowhere/Land")
    );
    let logged = Mutex::new(Vec::new());
    let jobs = scheduler_jobs(&l.jobs, dir.path(), &|m| {
        logged.lock().unwrap().push(m.to_string())
    });
    let logged = logged.into_inner().unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(logged.len(), 1);
    assert!(logged[0].contains("not scheduled"));
}

// ---- agent_test.go ----

#[test]
fn uplink_config_cases() {
    let dir = tempfile::tempdir().unwrap();
    let tok_file = dir.path().join("tok");
    write(&tok_file, "  tkh_fromfile\n");
    let jpath = dir.path().join("journal.db");
    let t = TestApp::new();
    let parse = |t: &TestApp, args: &[&str]| {
        let mut fs = FlagSet::new("x");
        add_uplink_flags(&mut fs, &t.app);
        fs.parse(&s(args), &mut Vec::new()).unwrap();
        uplink_config(&fs, &jpath)
    };
    assert_eq!(parse(&t, &[]), Ok(None));
    assert!(
        parse(&t, &["--server", "https://x"])
            .unwrap_err()
            .contains("needs a token")
    );
    let c = parse(
        &t,
        &["--server", "https://x", "--token", "t1", "--host", "h1"],
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        (c.token.as_str(), c.host.as_str(), c.spool_dir.clone()),
        ("t1", "h1", dir.path().join("spool"))
    );
    let tf = p(&tok_file);
    let c = parse(
        &t,
        &[
            "--server",
            "https://x",
            "--token",
            "t1",
            "--token-file",
            &tf,
            "--spool",
            "/sp",
        ],
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        (c.token.as_str(), c.host.clone(), c.spool_dir.clone()),
        ("tkh_fromfile", tick_executor::hostname(), "/sp".into())
    );
    let missing = p(&dir.path().join("nope"));
    assert!(
        parse(&t, &["--server", "https://x", "--token-file", &missing])
            .unwrap_err()
            .contains("--token-file")
    );
    // Environment variables are the flag defaults.
    t.setenv(ENV_SERVER, "https://tick.example");
    t.setenv(ENV_TOKEN, "envtok");
    let mut fs = FlagSet::new("x");
    add_uplink_flags(&mut fs, &t.app);
    let c = uplink_config(&fs, Path::new("/var/lib/tick/journal.db"))
        .unwrap()
        .unwrap();
    assert_eq!(c.url, "https://tick.example");
    assert_eq!(c.token, "envtok");
    assert_eq!(c.spool_dir, Path::new("/var/lib/tick/spool"));
}

#[test]
fn detect_zone_cases() {
    let no_link = |_: &str| -> Result<String, String> { Err("not exist".into()) };
    let no_file = |_: &str| -> Result<Vec<u8>, String> { Err("not exist".into()) };
    let fixed = TimeZone::fixed(jiff::tz::offset(1));
    type Env = Box<dyn Fn(&str) -> String>;
    type Link = Box<dyn Fn(&str) -> Result<String, String>>;
    type File = Box<dyn Fn(&str) -> Result<Vec<u8>, String>>;
    let env = |v: &'static str| -> Env { Box::new(move |_| v.to_string()) };
    let link = |v: &'static str| -> Link { Box::new(move |_| Ok(v.to_string())) };
    let file = |v: &'static str| -> File { Box::new(move |_| Ok(v.as_bytes().to_vec())) };
    let cases: Vec<(&str, Env, Link, File, TimeZone, &str)> = vec![
        (
            "TZ",
            env("Europe/Belgrade"),
            Box::new(no_link),
            Box::new(no_file),
            fixed.clone(),
            "Europe/Belgrade",
        ),
        (
            "TZ with colon",
            env(":America/New_York"),
            Box::new(no_link),
            Box::new(no_file),
            fixed.clone(),
            "America/New_York",
        ),
        (
            "bad TZ → symlink",
            env("Mars/Base"),
            link("/usr/share/zoneinfo/Asia/Tokyo"),
            Box::new(no_file),
            fixed.clone(),
            "Asia/Tokyo",
        ),
        (
            "macOS symlink",
            env(""),
            link("/var/db/timezone/zoneinfo/Europe/Paris"),
            Box::new(no_file),
            fixed.clone(),
            "Europe/Paris",
        ),
        (
            "symlink without zoneinfo",
            env(""),
            link("/etc/somewhere"),
            file("Australia/Sydney\n"),
            fixed.clone(),
            "Australia/Sydney",
        ),
        (
            "absolute TZ path ignored",
            env("/usr/share/zoneinfo/UTC"),
            Box::new(no_link),
            file("bogus"),
            fixed.clone(),
            "",
        ),
        (
            "UTC fallback",
            env(""),
            Box::new(no_link),
            Box::new(no_file),
            TimeZone::UTC,
            "UTC",
        ),
        (
            "unknown",
            env(""),
            Box::new(no_link),
            Box::new(no_file),
            fixed.clone(),
            "",
        ),
    ];
    for (name, e, l, f, local, want) in cases {
        assert_eq!(detect_zone(&*e, &*l, &*f, Some(&local)), want, "{name}");
    }
    let t = TestApp::new();
    let z = local_zone_name(&t.app);
    if !z.is_empty() {
        assert!(jiff::tz::db().get(&z).is_ok(), "{z}");
    }
}

#[test]
fn job_spec_view() {
    let mut lj = LoadedJob {
        id: "backup".into(),
        source: "/etc/crontab:3".into(),
        owner: "root".into(),
        entry: Entry {
            schedule: "0 2 * * *".into(),
            command: "/b.sh".into(),
            annotations: [("late".to_string(), "1h".to_string())].into(),
            ..Entry::default()
        },
        opts: Options::default(),
        schedule: None,
        reboot: false,
        err: None,
        origin: None,
    };
    let js = lj.job_spec("web1", "Europe/Belgrade");
    assert_eq!(js.id, "web1:backup");
    assert_eq!(
        (js.name.as_str(), js.host.as_str(), js.timezone.as_str()),
        ("backup", "web1", "Europe/Belgrade")
    );
    assert_eq!(
        (js.user.as_str(), js.source.as_str()),
        ("root", "/etc/crontab:3")
    );
    assert_eq!(js.annotations.get("late").map(String::as_str), Some("1h"));
    lj.entry.timezone = "UTC".into();
    assert_eq!(lj.job_spec("web1", "Europe/Belgrade").timezone, "UTC");
}

fn test_cfg(spool: &Path) -> UplinkConfig {
    UplinkConfig {
        url: "https://tickd.test".into(),
        host: "web1".into(),
        token: "tkh_test".into(),
        spool_dir: spool.to_path_buf(),
        attempts: 1,
        base_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(1),
    }
}

fn spec_id(id: &str) -> JobSpec {
    JobSpec {
        id: id.into(),
        ..JobSpec::default()
    }
}

#[test]
fn reporter_inventory_latest_wins() {
    let cp = FakeCp::default();
    let dir = tempfile::tempdir().unwrap();
    let (logs, logf) = collect_log();
    let rep = Reporter::new(
        &cp.factory(),
        &test_cfg(dir.path()),
        Duration::ZERO,
        logf.clone(),
    )
    .unwrap();
    assert_eq!(rep.every, Duration::from_secs(10));
    rep.set_inventory(vec![spec_id("web1:old")]);
    rep.set_inventory(vec![spec_id("web1:new")]);
    rep.stop(Duration::from_secs(5)); // never started: stop still pushes the queued inventory
    assert_eq!(
        cp.st().jobs.keys().cloned().collect::<Vec<_>>(),
        vec!["web1:new".to_string()]
    );
    // A rejected inventory (duplicate IDs) is logged, not spooled.
    rep.push_inventory(&Context::new(), &[spec_id("web1:x"), spec_id("web1:x")]);
    assert!(
        logs.lock()
            .unwrap()
            .join("\n")
            .contains("inventory rejected")
    );
    // Down: the inventory is spooled and the flush failure is logged with the pending count.
    cp.set_down(true);
    rep.record(&tick_executor::blank_run("j", "h"));
    rep.push_inventory(&Context::new(), &[spec_id("web1:y")]);
    rep.flush(&Context::new());
    let all = logs.lock().unwrap().join("\n");
    assert!(
        all.contains("inventory spooled") && all.contains("1 run event(s) spooled"),
        "{all}"
    );
    // Started: the loop delivers once tickd is back.
    cp.set_down(false);
    let rep = Reporter::new(
        &cp.factory(),
        &test_cfg(dir.path()),
        Duration::from_millis(5),
        logf.clone(),
    )
    .unwrap();
    rep.start();
    rep.set_inventory(vec![spec_id("web1:z")]);
    eventually("delivery", || {
        cp.st().pending.is_empty() && cp.st().jobs.contains_key("web1:z")
    });
    rep.stop(Duration::from_secs(1));
    assert!(
        Reporter::new(
            &cp.factory(),
            &test_cfg(Path::new("")),
            Duration::ZERO,
            logf
        )
        .is_err()
    );
}

#[test]
fn exec_reports_to_control_plane() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    t.cp_env(dir.path());
    let before = go::truncate(Timestamp::now(), go::MINUTE);
    assert_eq!(
        t.run(
            cmd_exec,
            &["--job", "nightly", "--quiet", "--", "sh", "-c", "echo done"]
        ),
        0,
        "{}",
        t.err_text()
    );
    let r = t.cp.last_final("web1:nightly").expect("run on tickd");
    assert_eq!(r.status, RunStatus::Succeeded);
    assert_eq!(r.host, "web1");
    assert_eq!(r.stdout_tail.trim(), "done");
    let sched = r.scheduled.unwrap();
    assert!(
        sched.as_second() % 60 == 0 && sched >= before,
        "scheduled {sched}"
    );
    assert_eq!(
        t.cp.runs_of("web1:nightly").len(),
        1,
        "started and finished share the run ID"
    );

    // Control plane down: the job still runs with its own exit code; reports are spooled.
    t.cp.set_down(true);
    assert_eq!(
        t.run(
            cmd_exec,
            &[
                "--job",
                "nightly",
                "--quiet",
                "--uplink-timeout",
                "2s",
                "--",
                "exit 5"
            ]
        ),
        5
    );
    assert!(t.cp.st().pending.len() >= 2);
    assert!(t.err_text().contains("spooled for later delivery"));
    // Back up: the next exec drains the spool along with its own run.
    t.cp.set_down(false);
    assert_eq!(
        t.run(cmd_exec, &["--job", "other", "--quiet", "--", "true"]),
        0
    );
    let r = t.cp.last_final("web1:nightly").unwrap();
    assert_eq!((r.status, r.exit_code), (RunStatus::Failed, 5));
    assert!(t.cp.st().pending.is_empty());
    assert!(t.cp.st().delivered.values().all(|n| *n == 1));
}

#[test]
fn exec_bad_uplink_config_still_runs() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    t.setenv(tick_journal::ENV_PATH, &p(&dir.path().join("j.db")));
    for args in [
        vec!["--server", "http://127.0.0.1:1"],
        vec!["--server", "ftp://x", "--token", "t", "--host", "h"],
    ] {
        let mut args = args;
        args.extend(["--job", "j", "--quiet", "--", "true"]);
        assert_eq!(t.run(cmd_exec, &args), 0, "{args:?}");
    }
    assert!(t.err_text().contains("not reporting to the control plane"));
}

#[test]
fn shadow_push() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    t.cp_env(dir.path());
    let log = dir.path().join("syslog");
    write(&log, &shadow_log_text());
    let tab = dir.path().join("crontab");
    write(
        &tab,
        "# tick: name=report late=5m\n*/5 * * * * /opt/report.sh\n",
    );
    let (lp, tp) = (p(&log), p(&tab));
    let code = t.run(
        cmd_shadow,
        &[
            "--log",
            &lp,
            "--crontab",
            &tp,
            "--since",
            "1h",
            "--push",
            "--record",
        ],
    );
    let out = t.take_out();
    assert_eq!(code, 0, "{out}{}", t.err_text());
    for want in [
        "report",
        "pushed inventory and 2 observed run(s)",
        "1x (alice) /usr/bin/unknown",
        "recorded",
    ] {
        assert!(out.contains(want), "output lacks {want:?}:\n{out}");
    }
    {
        let st = t.cp.st();
        let rec = st.jobs.get("web1:report").expect("inventory");
        assert_eq!(rec.annotations.get("late").map(String::as_str), Some("5m"));
        assert!(!rec.timezone.is_empty() || local_zone_name(&t.app).is_empty());
    }
    let runs = t.cp.runs_of("web1:report");
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(
        runs.iter()
            .all(|r| r.status == RunStatus::Observed && r.host == "web1")
    );
    // Recorded in the journal too.
    let store = tick_journal::Sqlite::open(&dir.path().join("journal.db")).unwrap();
    let local = store
        .runs(&Query {
            job_id: "report".into(),
            ..Query::default()
        })
        .unwrap();
    assert!(
        local
            .iter()
            .filter(|r| r.status == RunStatus::Observed)
            .count()
            == 2,
        "{local:?}"
    );
    let _ = store.close();
    // Pushing again is idempotent: observed runs have stable IDs.
    t.run(
        cmd_shadow,
        &["--log", &lp, "--crontab", &tp, "--since", "1h", "--push"],
    );
    assert_eq!(t.cp.runs_of("web1:report").len(), 2);

    t.setenv(ENV_SERVER, "");
    assert_eq!(
        t.run(cmd_shadow, &["--log", &lp, "--crontab", &tp, "--push"]),
        1
    );
    t.setenv(ENV_SERVER, "ftp://x");
    assert_eq!(
        t.run(cmd_shadow, &["--log", &lp, "--crontab", &tp, "--push"]),
        1
    );
    t.setenv(ENV_TOKEN, "");
    assert_eq!(
        t.run(cmd_shadow, &["--log", &lp, "--crontab", &tp, "--push"]),
        1
    );
}

#[test]
fn shadow_errors() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    t.setenv(tick_journal::ENV_PATH, &p(&dir.path().join("j.db")));
    let missing = p(&dir.path().join("missing.log"));
    for args in [
        vec!["--since", "whenever", "--log", "/dev/null"],
        vec!["--log", &missing],
        vec!["--nope"],
    ] {
        assert_ne!(t.run(cmd_shadow, &args), 0, "{args:?}");
    }
    // No crontab readable: the log lines are still listed.
    let log = dir.path().join("syslog");
    write(&log, &shadow_log_text());
    let none = p(&dir.path().join("none"));
    assert_eq!(
        t.run(
            cmd_shadow,
            &["--log", &p(&log), "--crontab", &none, "--since", "1h"]
        ),
        0
    );
    let out = t.take_out();
    assert!(
        out.contains("3 run(s) of commands not in the crontab"),
        "{out}"
    );
    assert!(t.err_text().contains("listing log lines only"));
    // A bad journal path with --record fails after the report.
    let tab = dir.path().join("crontab");
    write(&tab, "*/5 * * * * /opt/report.sh\n");
    let code = t.run(
        cmd_shadow,
        &[
            "--log",
            &p(&log),
            "--crontab",
            &p(&tab),
            "--since",
            "",
            "--record",
            "--journal",
            "/dev/null/j.db",
        ],
    );
    assert_eq!(code, 1);
    assert!(t.take_out().contains("since the beginning"));
}

#[test]
fn shadow_reports_missed() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("syslog");
    write(&log, &shadow_log_text());
    let tab = dir.path().join("crontab");
    // Every minute: most fire times in the last hour have no log line.
    write(
        &tab,
        "# tick: name=minutely\n* * * * * /opt/report.sh\n# tick: name=boot\n@reboot /opt/boot.sh\n",
    );
    let jp = p(&dir.path().join("j.db"));
    assert_eq!(
        t.run(
            cmd_shadow,
            &[
                "--log",
                &p(&log),
                "--crontab",
                &p(&tab),
                "--since",
                "1h",
                "--record",
                "--journal",
                &jp
            ]
        ),
        0
    );
    let out = t.take_out();
    assert!(out.contains("... and") && out.contains("missed "), "{out}");
    let boot = out.lines().find(|l| l.starts_with("boot")).unwrap();
    assert!(boot.contains(" - ") && boot.contains("never"), "{boot}");
    let store = tick_journal::Sqlite::open(Path::new(&jp)).unwrap();
    let runs = store
        .runs(&Query {
            job_id: "minutely".into(),
            limit: 0,
            ..Query::default()
        })
        .unwrap();
    assert!(
        runs.iter().any(|r| r.status == RunStatus::Skipped),
        "{runs:?}"
    );
}

#[test]
fn read_cron_logs_stdin() {
    let t = TestApp::new();
    *t.stdin.lock().unwrap() = std::io::Cursor::new(shadow_log_text().into_bytes());
    let (b, used) = read_cron_logs(&t.app, &s(&["-"]), Timestamp::MIN).unwrap();
    assert_eq!(used, vec!["-".to_string()]);
    assert!(String::from_utf8_lossy(&b).contains("report.sh"));
}

#[test]
fn find_cron_daemons_and_warn() {
    let pr = |pid, name: &str| Process {
        pid,
        name: name.into(),
    };
    let procs = vec![
        pr(1, "systemd"),
        pr(50, "cron"),
        pr(51, "crond"),
        pr(52, "cronolog"),
        pr(53, "tick"),
        pr(54, "cronie"),
    ];
    assert_eq!(
        find_cron_daemons(&procs, 51),
        vec![pr(50, "cron"), pr(54, "cronie")]
    );
    let logged = Mutex::new(Vec::<String>::new());
    let logf = |m: &str| logged.lock().unwrap().push(m.to_string());
    let failing: crate::crond::ProcessLister = Arc::new(|| Err("no ps".into()));
    let init: crate::crond::ProcessLister = Arc::new(|| {
        Ok(vec![Process {
            pid: 1,
            name: "init".into(),
        }])
    });
    warn_if_cron_running(Some(&failing), &logf);
    warn_if_cron_running(Some(&init), &logf);
    warn_if_cron_running(None, &logf);
    assert!(logged.lock().unwrap().is_empty());
    let all: crate::crond::ProcessLister = {
        let procs = procs.clone();
        Arc::new(move || Ok(procs.clone()))
    };
    warn_if_cron_running(Some(&all), &logf);
    let l = logged.lock().unwrap();
    assert_eq!(l.len(), 1);
    assert!(
        l[0].contains("cron (pid 50), crond (pid 51), cronie (pid 54) is running"),
        "{}",
        l[0]
    );
}

#[test]
fn parse_ps_output() {
    let out = b"    1 /sbin/launchd\n  312 /usr/sbin/cron\n  400 /Applications/Some App.app/Contents/MacOS/Some App\nbogus line\n\n 77\n";
    let got: Vec<(i64, String)> = parse_ps(out).into_iter().map(|p| (p.pid, p.name)).collect();
    assert_eq!(
        got,
        vec![
            (1, "launchd".into()),
            (312, "cron".into()),
            (400, "Some App".into())
        ]
    );
}

#[test]
fn proc_processes_table() {
    let root = tempfile::tempdir().unwrap();
    for (pid, comm) in [("1", "systemd\n"), ("812", "cron\n")] {
        std::fs::create_dir_all(root.path().join(pid)).unwrap();
        write(&root.path().join(pid).join("comm"), comm);
    }
    std::fs::create_dir_all(root.path().join("999")).unwrap(); // exited: no comm
    std::fs::create_dir_all(root.path().join("self")).unwrap();
    write(&root.path().join("uptime"), "");
    let procs = proc_processes(root.path()).unwrap();
    assert_eq!(procs.len(), 2);
    assert_eq!(find_cron_daemons(&procs, 0).len(), 1);
    assert!(
        proc_processes(tempfile::tempdir().unwrap().path()).is_err(),
        "empty dir is not a /proc"
    );
    assert!(proc_processes(&root.path().join("missing")).is_err());
    // The real lister works on this machine (via /proc or ps) and sees this process.
    if let Ok(procs) = list_processes() {
        assert!(procs.iter().any(|p| p.pid == i64::from(std::process::id())));
    }
}

#[test]
fn run_main_dispatch() {
    let t = TestApp::new();
    assert_eq!(run_main(&t.app, &[]), 2);
    assert!(t.err_text().contains("usage: tick <command>"));
    assert_eq!(run_main(&t.app, &s(&["bogus"])), 2);
    assert!(t.err_text().contains("unknown command \"bogus\""));
    assert_eq!(run_main(&t.app, &s(&["help"])), 0);
    for name in [
        "exec", "logs", "next", "run", "shadow", "status", "validate", "doctor",
    ] {
        assert!(
            t.err_text().contains(&format!("  {name}")),
            "usage lacks {name}"
        );
    }
    // next and validate are tick-crontab's.
    assert_eq!(run_main(&t.app, &s(&["next", "0 12 * * *", "-n", "1"])), 0);
    assert!(t.take_out().contains(":00:00"));
    assert_eq!(
        run_main(&t.app, &s(&["validate", "/nonexistent/crontab"])),
        1
    );
    assert!(
        t.err_text().contains("/nonexistent/crontab"),
        "{}",
        t.err_text()
    );
    // The external mains get the app's streams.
    let mut t2 = TestApp::new();
    t2.app.next = Arc::new(|args, out, _err, inp| {
        let mut b = String::new();
        let _ = inp.read_to_string(&mut b);
        let _ = write!(out, "{} {b}", args.join(","));
        0
    });
    *t2.stdin.lock().unwrap() = std::io::Cursor::new(b"in".to_vec());
    assert_eq!(run_main(&t2.app, &s(&["next", "a", "b"])), 0);
    assert_eq!(t2.take_out(), "a,b in");
    // Every command dispatches (bad flags → 2).
    for name in ["doctor", "exec", "logs", "run", "shadow", "status"] {
        assert_eq!(
            run_main(&t.app, &s(&[name, "--definitely-not-a-flag"])),
            2,
            "{name}"
        );
    }
}

#[test]
fn signal_scope_system() {
    let sc = SignalScope::system(true);
    assert!(!sc.ctx.is_done());
    drop(sc);
    let app = App::system();
    assert!(app.getenv("TICK_TEST_SURELY_UNSET_VAR").is_none());
    assert!(!app.journal_default().as_os_str().is_empty());
}

#[test]
fn status_str_names() {
    use RunStatus::*;
    let got: Vec<&str> = [Started, Succeeded, Failed, TimedOut, Skipped, Observed]
        .into_iter()
        .map(status_str)
        .collect();
    assert_eq!(
        got,
        [
            "started",
            "succeeded",
            "failed",
            "timed_out",
            "skipped",
            "observed"
        ]
    );
}

// ---- e2e_test.go (agent side; the control plane is the fake) ----

const E2E_CRONTAB: &str = "# Integration fixture: a plain cronie crontab with tick annotations.
CRON_TZ=UTC
# tick: name=ok expect.stdout~=hello
*/5 * * * * echo hello
# tick: name=bad
*/5 * * * * echo boom >&2; exit 3
# tick: name=assert-bad expect.stdout~=OK
*/5 * * * * echo nope
# tick: name=locked
*/5 * * * * echo locked-run
# tick: name=hourly late=10m alert=webhook
0 * * * * echo hourly
";

#[test]
fn end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(utc(2026, 3, 2, 10, 2, 30));
    let mut a = Agent::new(dir.path(), E2E_CRONTAB, clock.clone());
    let cp = a.app.cp.clone();
    std::fs::create_dir_all(&a.locks).unwrap();
    let held = tick_executor::acquire_lock(&tick_executor::lock_path(&a.locks, "locked")).unwrap();
    a.start(Some(Arc::new(|| {
        Ok(vec![Process {
            pid: 4242,
            name: "crond".into(),
        }])
    })));
    assert!(
        a.log().contains("crond (pid 4242) is running"),
        "{}",
        a.log()
    );

    // The inventory arrives with wire IDs and an explicit zone.
    eventually("inventory", || cp.st().jobs.len() == 5);
    for j in cp.st().jobs.values() {
        assert!(
            j.id.starts_with("web1:")
                && j.host == "web1"
                && j.timezone == "UTC"
                && !j.source.is_empty(),
            "{j:?}"
        );
    }

    let fire = utc(2026, 3, 2, 10, 5, 0);
    a.fire(fire);
    for id in ["ok", "bad", "assert-bad", "locked"] {
        eventually(&format!("final run of {id}"), || {
            cp.last_final(&format!("web1:{id}")).is_some()
        });
    }
    drop(held);
    let want = [
        ("ok", RunStatus::Succeeded),
        ("bad", RunStatus::Failed),
        ("assert-bad", RunStatus::Failed),
        ("locked", RunStatus::Skipped),
    ];
    for (id, st) in want {
        let r = cp.last_final(&format!("web1:{id}")).unwrap();
        assert_eq!(
            (r.status, r.scheduled, r.host.as_str()),
            (st, Some(fire), "web1"),
            "{id}: {r:?}"
        );
    }
    let r = cp.last_final("web1:bad").unwrap();
    assert!(r.exit_code == 3 && r.stderr_tail.contains("boom"), "{r:?}");
    let r = cp.last_final("web1:assert-bad").unwrap();
    assert!(
        r.assertions.len() == 1 && !r.assertions[0].ok && r.exit_code == 0,
        "{r:?}"
    );
    let r = cp.last_final("web1:ok").unwrap();
    assert!(
        r.assertions.len() == 1 && r.assertions[0].ok && r.stdout_tail.trim() == "hello",
        "{r:?}"
    );
    assert!(
        cp.last_final("web1:locked")
            .unwrap()
            .reason
            .contains("overlap")
    );
    // Runs were journaled locally too, under the local names.
    {
        let store = tick_journal::Sqlite::open(&a.journal).unwrap();
        let local = store
            .runs(&Query {
                job_id: "bad".into(),
                ..Query::default()
            })
            .unwrap();
        assert!(
            local.len() == 1 && local[0].status == RunStatus::Failed,
            "{local:?}"
        );
        let _ = store.close();
    }
    assert!(a.log().contains("bad: failed: "), "{}", a.log());

    // The agent goes down and comes back at 11:59:30. Like cron, it does not replay the fire
    // times it was down for, however recent (catch-up is off): 11:55 is reported missed.
    a.stop();
    clock.set(utc(2026, 3, 2, 11, 59, 30));
    a.start(None);
    let late = utc(2026, 3, 2, 11, 55, 0);
    for id in ["ok", "bad", "assert-bad", "locked"] {
        eventually(&format!("missed record of {id}"), || {
            cp.last_final(&format!("web1:{id}")).is_some_and(|r| {
                r.scheduled == Some(late)
                    && r.status == RunStatus::Skipped
                    && r.reason.starts_with("missed ")
            })
        });
    }
    assert!(a.log().contains("(catch-up off)"), "{}", a.log());
    assert!(cp.last_final("web1:hourly").is_none());

    // 12:00: the hourly job succeeds; bad keeps failing.
    let noon = utc(2026, 3, 2, 12, 0, 0);
    a.fire(noon);
    eventually("hourly success", || {
        cp.last_final("web1:hourly")
            .is_some_and(|r| r.status == RunStatus::Succeeded && r.scheduled == Some(noon))
    });
    eventually("bad failed again", || {
        cp.last_final("web1:bad")
            .is_some_and(|r| r.status == RunStatus::Failed && r.scheduled == Some(noon))
    });
    a.stop();
    let st = cp.st();
    assert!(st.delivered.values().all(|n| *n == 1), "{:?}", st.delivered);
    // ok ran at 10:05 and 12:00; 11:55, while the agent was down, is only recorded as missed.
    drop(st);
    assert_eq!(cp.runs_of("web1:ok").len(), 3);
}

#[test]
fn crontab_files_must_pass_crons_checks() {
    use crate::jobs::{trust, valid_system_name};
    assert_eq!(trust(Kind::System, 0, 0, 0o100644, 1, true), Ok(()));
    assert!(
        trust(Kind::System, 0, 0, 0o100664, 1, true)
            .unwrap_err()
            .contains("BAD FILE MODE")
    );
    assert!(
        trust(Kind::System, 0, 1000, 0o100644, 1, true)
            .unwrap_err()
            .contains("WRONG FILE OWNER")
    );
    assert_eq!(trust(Kind::User, 1000, 1000, 0o100600, 1, true), Ok(()));
    assert!(trust(Kind::User, 1000, 1000, 0o100640, 1, true).is_err());
    assert!(trust(Kind::User, 1000, 1001, 0o100600, 1, true).is_err());
    // cronie's crontab (RHEL) leaves spool files owned by root, 0600.
    assert_eq!(trust(Kind::User, 1000, 0, 0o100600, 1, true), Ok(()));
    assert!(trust(Kind::User, 1000, 0, 0o100644, 1, true).is_err());
    assert!(
        trust(Kind::User, 1000, 1000, 0o100600, 2, true)
            .unwrap_err()
            .contains("HARD LINKS")
    );
    assert!(trust(Kind::User, 1000, 1000, 0o100600, 1, false).is_err());

    for ok in ["php", "e2scrub_all", "0hourly", "sysstat-1"] {
        assert!(valid_system_name(ok), "{ok}");
    }
    for bad in ["foo.disabled", "foo.bak", "x.dpkg-old", ""] {
        assert!(!valid_system_name(bad), "{bad}");
    }
    let dir = tempfile::tempdir().unwrap();
    for n in ["keep", "off.disabled"] {
        write(&dir.path().join(n), "* * * * * root true\n");
    }
    let names: Vec<_> = crate::jobs::dir_sources(dir.path(), Kind::System)
        .into_iter()
        .map(|s| s.path)
        .collect();
    assert_eq!(names, vec![p(&dir.path().join("keep"))]);
    // User spools keep dotted login names.
    write(&dir.path().join("j.doe"), "");
    assert!(
        crate::jobs::dir_sources(dir.path(), Kind::User)
            .iter()
            .any(|s| s.owner == "j.doe")
    );
}

#[test]
fn one_user_cannot_crowd_out_anothers_job_names() {
    // alice's file sorts first and claims bob's name and its first-round rename.
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let (alice, bob) = (dir.path().join("alice"), dir.path().join("bob"));
    write(
        &alice,
        "# tick: name=db-backup\n* * * * * true\n# tick: name=db-backup@bob\n* * * * * true\n",
    );
    write(&bob, "# tick: name=db-backup\n0 2 * * * backup\n");
    let l = load_jobs(
        &t.app,
        &[
            Source::new(&p(&alice), Kind::User),
            Source::new(&p(&bob), Kind::User),
        ],
    );
    let ids: std::collections::HashSet<_> = l.jobs.iter().map(|j| j.id.clone()).collect();
    assert_eq!(
        ids.len(),
        l.jobs.len(),
        "duplicate IDs left: {:?}",
        l.jobs.iter().map(|j| &j.id).collect::<Vec<_>>()
    );
    assert_eq!(l.jobs.len(), 3, "{:?}", l.warnings);
    assert!(l.jobs.iter().any(|j| j.entry.command == "backup"));
}

#[test]
fn shadow_records_are_not_run_history() {
    use tick_journal::Store;
    let d = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> =
        Arc::new(tick_journal::Sqlite::open(&d.path().join("j.db")).unwrap());
    let at = |s: i64| jiff::Timestamp::from_second(s).unwrap();
    // What `tick shadow --record` writes for a fire cron missed (ID "obs-…").
    let missed = tick_shadow::missed_run("j", "h", at(5000), at(5000));
    assert!(missed.id.starts_with("obs-"));
    let mut own = missed.clone();
    own.id = "run-1".into();
    own.scheduled = Some(at(1000));
    own.started = at(1000);
    own.status = tick_api::RunStatus::Succeeded;
    store.put(&own).unwrap();
    store.put(&missed).unwrap();
    assert_eq!(crate::jobs::last_scheduled(store)("j"), Some(at(1000)));
}

/// A job's output, name and reason cannot drive root's terminal: escape sequences, carriage
/// returns and backspaces print escaped.
#[test]
fn logs_and_status_escape_terminal_control_characters() {
    use crate::cmd_logs::{format_run, printable};
    assert_eq!(printable("plain\ttext"), "plain\ttext");
    assert_eq!(
        printable("\x1b[31mFORGED\x1b[0m"),
        "\\x1b[31mFORGED\\x1b[0m"
    );
    assert_eq!(printable("ok\r\x08done\n"), "ok\\x0d\\x08done\\x0a");
    assert_eq!(printable("\u{9b}2J"), "\\u{9b}2J");
    let mut r = tick_executor::blank_run("job\x1b]0;pwned\x07", "h");
    r.reason = "exit status 1: \x1b[2Ksucceeded".into();
    r.stdout_tail = "line one\n\x1b[1Aline two\r\n".into();
    let out = format_run(&r, true);
    assert!(
        !out.contains('\x1b') && !out.contains('\r') && !out.contains('\x07'),
        "{out:?}"
    );
    assert!(
        out.contains("\\x1b[2Ksucceeded") && out.contains("\\x1b[1Aline two\\x0d"),
        "{out}"
    );
}

/// A user who reuses the name of a system job is the one renamed: the system job keeps its
/// name (and so its history, lock and tickd identity), whichever file sorts first.
#[test]
fn a_user_cannot_rename_a_system_job_by_copying_its_name() {
    let t = TestApp::new();
    let dir = tempfile::tempdir().unwrap();
    let (alice, system) = (dir.path().join("alice"), dir.path().join("backup"));
    write(&alice, "# tick: name=nightly-db\n* * * * * true\n");
    write(
        &system,
        "# tick: name=nightly-db lock=true\n0 2 * * * root backup\n",
    );
    for order in [[0, 1], [1, 0]] {
        let srcs = [
            Source::new(&p(&alice), Kind::User),
            Source::new(&p(&system), Kind::System),
        ];
        let l = load_jobs(&t.app, &[srcs[order[0]].clone(), srcs[order[1]].clone()]);
        let id_of = |cmd: &str| {
            l.jobs
                .iter()
                .find(|j| j.entry.command == cmd)
                .map(|j| j.id.clone())
                .unwrap()
        };
        assert_eq!(id_of("backup"), "nightly-db", "{:?}", l.warnings);
        assert_ne!(id_of("true"), "nightly-db", "{:?}", l.warnings);
    }
}

/// Writes an executable test file through `cp`, so this process never holds it open for
/// writing: another test thread's fork would inherit that descriptor until its exec, and
/// running the file meanwhile fails with ETXTBSY ("text file busy").
#[allow(dead_code)]
fn write_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let src = path.with_extension("src");
    std::fs::write(&src, body).unwrap();
    let ok = std::process::Command::new("cp")
        .arg(&src)
        .arg(path)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "cp {} {}", src.display(), path.display());
    std::fs::remove_file(&src).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
