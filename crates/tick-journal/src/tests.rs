//! Ports of journal_test.go and coverage_test.go.
use super::*;
use jiff::ToSpan;
use std::sync::Arc;

fn t0() -> Timestamp {
    "2026-12-03T02:00:00Z".parse().unwrap()
}

fn run(id: &str, job: &str, st: RunStatus, started: Timestamp) -> Run {
    Run {
        id: id.into(),
        job_id: job.into(),
        host: "h".into(),
        scheduled: Some(started),
        started,
        finished: Some(started + 1.second()),
        status: st,
        exit_code: 0,
        attempt: 1,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    }
}

/// A store under test plus the temp dir keeping its file alive.
struct Under {
    name: &'static str,
    store: Box<dyn StoreAll>,
    _dir: Option<tempfile::TempDir>,
}

trait StoreAll: Store + Pruner + JobLister {}
impl<T: Store + Pruner + JobLister> StoreAll for T {}

fn stores() -> Vec<Under> {
    let dir = tempfile::tempdir().unwrap();
    let s = Sqlite::open(&dir.path().join("dir with space").join("journal.db")).unwrap();
    vec![
        Under {
            name: "memory",
            store: Box::new(Memory::new()),
            _dir: None,
        },
        Under {
            name: "sqlite",
            store: Box::new(s),
            _dir: Some(dir),
        },
    ]
}

fn ids(runs: &[Run]) -> String {
    runs.iter().map(|r| format!("{} ", r.id)).collect()
}

#[test]
fn test_stores() {
    for u in stores() {
        let s = &u.store;
        let full = Run {
            id: "full".into(),
            job_id: "backup".into(),
            host: "db1".into(),
            scheduled: Some(t0()),
            started: t0() + 1.second(),
            finished: Some(t0() + 1.minute()),
            status: RunStatus::Failed,
            exit_code: 0,
            attempt: 2,
            reason: "assertion failed".into(),
            stdout_tail: "out\n".into(),
            stderr_tail: "err\n".into(),
            assertions: vec![AssertionResult {
                key: "expect.minsize".into(),
                ok: false,
                detail: "0 bytes".into(),
            }],
        };
        for r in [
            full.clone(),
            run("a", "backup", RunStatus::Succeeded, t0() - 2.hours()),
            run("b", "report", RunStatus::TimedOut, t0() - 1.hour()),
            run("c", "report", RunStatus::Skipped, t0() - 30.minutes()),
        ] {
            s.put(&r).unwrap();
        }
        assert!(
            s.put(&run("", "x", RunStatus::Started, t0())).is_err(),
            "{}: put without ID",
            u.name
        );

        let q = |job: &str, failed: bool, since: Option<Timestamp>, limit: usize| Query {
            job_id: job.into(),
            only_failed: failed,
            since,
            limit,
        };
        for (query, want) in [
            (q("", false, None, 0), "full c b a "),
            (q("backup", false, None, 0), "full a "),
            (q("", true, None, 0), "full b "),
            (q("", false, Some(t0() - 1.hour()), 0), "full c b "),
            (q("", false, None, 2), "full c "),
            (q("report", true, None, 0), "b "),
            (q("nope", false, None, 0), ""),
        ] {
            assert_eq!(ids(&s.runs(&query).unwrap()), want, "{}: {query:?}", u.name);
        }
        let got = s.runs(&q("backup", false, None, 1)).unwrap();
        assert_eq!(got[0], full, "{}: round trip", u.name);

        // Upsert: same ID replaces.
        s.put(&run("c", "report", RunStatus::Failed, t0() - 30.minutes()))
            .unwrap();
        let got = s.runs(&q("report", false, None, 0)).unwrap();
        assert!(
            got.len() == 2 && got[0].status == RunStatus::Failed,
            "{}: upsert {got:?}",
            u.name
        );

        let jobs = s.jobs().unwrap();
        assert!(
            jobs.len() == 2
                && jobs[0].job_id == "backup"
                && jobs[0].runs == 2
                && jobs[0].last.as_ref().unwrap().id == "full"
                && jobs[0].last_failure.as_ref().unwrap().id == "full"
                && jobs[1].job_id == "report"
                && jobs[1].last_failure.as_ref().unwrap().id == "c",
            "{}: jobs = {jobs:?}",
            u.name
        );
    }
}

#[test]
fn test_prune() {
    for u in stores() {
        let s = &u.store;
        for i in 0..10 {
            s.put(&run(
                &format!("a{i:02}"),
                "a",
                RunStatus::Succeeded,
                t0() - (24 * i).hours(),
            ))
            .unwrap();
        }
        s.put(&run("b0", "b", RunStatus::Succeeded, t0())).unwrap();
        let n = s.prune(
            t0(),
            Retention {
                max_age: Duration::from_secs((5 * 24 + 1) * 3600),
                max_per_job: 0,
            },
        );
        assert_eq!(n, Ok(4), "{}: age prune", u.name);
        let n = s.prune(
            t0(),
            Retention {
                max_age: Duration::ZERO,
                max_per_job: 2,
            },
        );
        assert_eq!(n, Ok(4), "{}: count prune", u.name);
        assert_eq!(
            ids(&s.runs(&Query::default()).unwrap()),
            "b0 a00 a01 ",
            "{}",
            u.name
        );
    }
}

#[test]
fn test_reopen_keeps_data_and_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j.db");
    let s = Sqlite::open(&path).unwrap();
    s.put(&run("x", "j", RunStatus::Succeeded, t0())).unwrap();
    s.close().unwrap();
    let s = Sqlite::open(&path).unwrap();
    assert_eq!(s.user_version(), Ok(SCHEMA_VERSION));
    assert_eq!(s.runs(&Query::default()).unwrap().len(), 1);
}

#[test]
fn test_newer_schema_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j.db");
    let s = Sqlite::open(&path).unwrap();
    s.exec("PRAGMA user_version = 99").unwrap();
    s.close().unwrap();
    let err = Sqlite::open(&path).unwrap_err();
    assert!(
        err.to_string().contains("schema version 99 is newer"),
        "{err}"
    );
}

#[test]
fn test_concurrent_writers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("j.db");
    let a = Arc::new(Sqlite::open(&path).unwrap());
    let b = Arc::new(Sqlite::open(&path).unwrap());
    let handles: Vec<_> = [a.clone(), b]
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            std::thread::spawn(move || {
                for j in 0..50 {
                    s.put(&run(&format!("{i}-{j}"), "j", RunStatus::Succeeded, t0()))?;
                }
                Ok::<(), Error>(())
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap().unwrap();
    }
    assert_eq!(a.runs(&Query::default()).unwrap().len(), 100);
}

#[test]
fn test_default_path() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    assert_eq!(
        default_path_with(&env(&[(ENV_PATH, "/x/j.db")])),
        PathBuf::from("/x/j.db")
    );
    if nix::unistd::geteuid().is_root() {
        // Root's state never follows $HOME (see state_dir_for).
        assert_eq!(
            default_path_with(&env(&[("HOME", "/home/u")])),
            PathBuf::from(ROOT_STATE_DIR).join("journal.db")
        );
        return;
    }
    assert_eq!(
        default_path_with(&env(&[
            (ENV_PATH, ""),
            ("XDG_STATE_HOME", ""),
            ("HOME", "/home/u")
        ])),
        PathBuf::from("/home/u/.local/state/tick/journal.db")
    );
    // The real environment works too.
    assert!(default_path().ends_with("journal.db") || std::env::var(ENV_PATH).is_ok());
    assert!(state_dir().ends_with("tick"));
}

// ---- coverage_test.go ----

#[test]
fn test_round_trip_zero_times_and_assertions() {
    for u in stores() {
        let s = &u.store;
        let mut r = run("z", "j", RunStatus::Started, t0());
        r.scheduled = None;
        r.finished = None;
        r.assertions = vec![AssertionResult {
            key: "expect.exit".into(),
            ok: false,
            detail: "got 3".into(),
        }];
        s.put(&r).unwrap();
        let got = s
            .runs(&Query {
                job_id: "j".into(),
                ..Query::default()
            })
            .unwrap();
        assert_eq!(got.len(), 1, "{}", u.name);
        let g = &got[0];
        assert!(
            g.scheduled.is_none() && g.finished.is_none() && g.started == t0(),
            "{}: {g:?}",
            u.name
        );
        assert!(
            g.assertions.len() == 1 && g.assertions[0].detail == "got 3" && !g.assertions[0].ok,
            "{}",
            u.name
        );
        assert_eq!(
            s.put(&run("", "j", RunStatus::Started, t0())),
            Err(Error::NoId)
        );
        assert_eq!(s.close(), Ok(()), "{}", u.name);
    }
}

#[test]
fn test_jobs_summary_last_failure() {
    for u in stores() {
        let s = &u.store;
        s.put(&run("1", "a", RunStatus::Failed, t0())).unwrap();
        s.put(&run("2", "a", RunStatus::Succeeded, t0() + 1.nanosecond()))
            .unwrap();
        s.put(&run("3", "b", RunStatus::TimedOut, t0())).unwrap();
        let js = s.jobs().unwrap();
        assert_eq!(js.len(), 2, "{}", u.name);
        assert!(
            js[0].job_id == "a"
                && js[0].runs == 2
                && js[0].last.as_ref().unwrap().id == "2"
                && js[0].last_failure.as_ref().unwrap().id == "1",
            "{}: a = {:?}",
            u.name,
            js[0]
        );
        assert!(
            js[1].job_id == "b" && js[1].last_failure.as_ref().unwrap().id == "3",
            "{}",
            u.name
        );
    }
}

#[test]
fn test_corrupt_assertions_column() {
    let dir = tempfile::tempdir().unwrap();
    let s = Sqlite::open(&dir.path().join("j.db")).unwrap();
    s.put(&run("x", "j", RunStatus::Succeeded, t0())).unwrap();
    s.exec("UPDATE runs SET assertions = '{broken'").unwrap();
    let err = s.runs(&Query::default()).unwrap_err();
    assert!(err.to_string().contains("bad assertions"), "{err}");
    assert!(s.jobs().is_err(), "jobs over a corrupt row succeeded");
    // An unknown status is an error too.
    s.exec("UPDATE runs SET assertions = '', status = 'weird'")
        .unwrap();
    assert!(
        s.runs(&Query::default())
            .unwrap_err()
            .to_string()
            .contains("unknown status")
    );
}

#[test]
fn test_closed_sqlite_reports_errors() {
    let dir = tempfile::tempdir().unwrap();
    let s = Sqlite::open(&dir.path().join("j.db")).unwrap();
    s.close().unwrap();
    assert_eq!(
        s.put(&run("x", "j", RunStatus::Succeeded, t0())),
        Err(Error::Closed)
    );
    assert!(s.runs(&Query::default()).is_err());
    assert!(s.jobs().is_err());
    let age = Retention {
        max_age: Duration::from_nanos(1),
        max_per_job: 0,
    };
    assert!(s.prune(t0(), age).is_err());
    assert!(
        s.prune(
            t0(),
            Retention {
                max_age: Duration::ZERO,
                max_per_job: 1
            }
        )
        .is_err()
    );
    assert_eq!(Error::Closed.to_string(), "journal: closed");
    assert_eq!(s.close(), Ok(()), "closing twice");
}

#[test]
fn test_open_rejects_bad_paths() {
    let dir = tempfile::tempdir().unwrap();
    let err = Sqlite::open(&dir.path().join("j.db?mode=ro")).unwrap_err();
    assert!(err.to_string().contains("must not contain"), "{err}");
    let file = dir.path().join("f");
    std::fs::write(&file, b"").unwrap();
    assert!(
        Sqlite::open(&file.join("j.db")).is_err(),
        "journal under a regular file opened"
    );
    // A file that is not a database fails setup.
    let junk = dir.path().join("junk.db");
    std::fs::write(&junk, "not a database ".repeat(100)).unwrap();
    assert!(
        Sqlite::open(&junk).is_err(),
        "garbage file opened as a journal"
    );
}

#[test]
fn test_state_dir() {
    let xdg = |k: &str| (k == "XDG_STATE_HOME").then(|| "/xdg".to_string());
    assert_eq!(state_dir_for(&xdg, false), PathBuf::from("/xdg/tick"));
    let none = |k: &str| (k == "HOME").then(String::new);
    assert_eq!(
        state_dir_for(&none, false),
        std::env::temp_dir().join("tick")
    );
}

#[test]
fn helpers() {
    assert!(
        is_failure(RunStatus::Failed)
            && is_failure(RunStatus::TimedOut)
            && !is_failure(RunStatus::Skipped)
    );
    assert_eq!(status_str(RunStatus::TimedOut), "timed_out");
    assert_eq!(parse_status("observed"), Ok(RunStatus::Observed));
    assert_eq!(from_nano(0), None);
    assert_eq!(to_nano(None), 0);
    assert_eq!(DEFAULT_RETENTION.max_per_job, 1000);
    assert_eq!(Error::Msg("m".into()).to_string(), "m");
    let m = Memory::new();
    m.put(&run("x", "j", RunStatus::Failed, t0())).unwrap();
    assert_eq!(m.prune(t0(), Retention::default()), Ok(0));
}

proptest::proptest! {
    #[test]
    fn memory_and_sqlite_agree(starts in proptest::collection::vec(0i64..1_000_000, 1..20), limit in 0usize..5) {
        let dir = tempfile::tempdir().unwrap();
        let sq = Sqlite::open(&dir.path().join("j.db")).unwrap();
        let mem = Memory::new();
        for (i, s) in starts.iter().enumerate() {
            let st = if i % 3 == 0 { RunStatus::Failed } else { RunStatus::Succeeded };
            let r = run(&format!("r{i}"), if i % 2 == 0 { "a" } else { "b" }, st, t0() + s.seconds());
            sq.put(&r).unwrap();
            mem.put(&r).unwrap();
        }
        let q = Query { limit, only_failed: limit % 2 == 1, ..Query::default() };
        proptest::prop_assert_eq!(sq.runs(&q).unwrap(), mem.runs(&q).unwrap());
        proptest::prop_assert_eq!(sq.jobs().unwrap(), mem.jobs().unwrap());
    }
}

fn all_ids(s: &dyn Store) -> String {
    let mut v: Vec<String> = s
        .runs(&Query::default())
        .unwrap()
        .into_iter()
        .map(|r| format!("{}:{}", r.id, status_str(r.status)))
        .collect();
    v.sort();
    v.join(",")
}

#[test]
fn writer_batches_and_skips_started_of_short_runs() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(Sqlite::open(&dir.path().join("j.db")).unwrap());
    let errs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let e2 = errs.clone();
    let w = Writer::new(
        store.clone(),
        Duration::from_millis(300),
        Arc::new(move |e: &Error| e2.lock().unwrap().push(e.to_string())),
    );
    // A short run: "started" then "succeeded" within the hold: only the final is stored.
    w.put(run("a", "j", RunStatus::Started, t0()));
    w.put(run("a", "j", RunStatus::Succeeded, t0()));
    // A long run: its "started" record is stored once the hold passes.
    w.put(run("b", "j", RunStatus::Started, t0()));
    for i in 0..1500 {
        w.put(run(&format!("n{i:04}"), "k", RunStatus::Failed, t0()));
    }
    std::thread::sleep(Duration::from_millis(100));
    w.flush();
    let ids = all_ids(&*store);
    assert!(
        ids.contains("a:succeeded") && !ids.contains("a:started"),
        "{}",
        &ids[..80]
    );
    assert!(ids.contains("b:started"), "flush stores held runs");
    assert_eq!(store.runs(&Query::default()).unwrap().len(), 1502);
    // The final record replaces the held-then-stored "started" one.
    w.put(run("c", "j", RunStatus::Started, t0()));
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        all_ids(&*store).contains("c:started"),
        "held run stored after the hold"
    );
    w.put(run("c", "j", RunStatus::TimedOut, t0()));
    w.close();
    w.put(run("late", "j", RunStatus::Failed, t0())); // after close: dropped
    w.flush(); // after close: returns at once
    let ids = all_ids(&*store);
    assert!(
        ids.contains("c:timed_out") && !ids.contains("late"),
        "{ids:.80}"
    );
    assert!(errs.lock().unwrap().is_empty());
}

#[test]
fn writer_reports_store_errors_and_writes_on_drop() {
    let mem: Arc<dyn Store> = Arc::new(Memory::default());
    let errs = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let e2 = errs.clone();
    {
        let w = Writer::new(
            mem.clone(),
            Duration::ZERO,
            Arc::new(move |e: &Error| e2.lock().unwrap().push(e.to_string())),
        );
        w.put(run("", "j", RunStatus::Failed, t0())); // no ID: an error, reported
        w.put(run("s", "j", RunStatus::Started, t0())); // no hold: stored at once
    }
    assert!(all_ids(&*mem).contains("s:started"));
    assert_eq!(errs.lock().unwrap().len(), 1);
}

#[test]
fn insert_statement_matches_the_columns() {
    assert!(INSERT_RUN.contains(&format!("({RUN_COLUMNS})")));
}

#[test]
fn root_state_lives_in_var_lib_and_private_dirs_are_checked() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let env = |k: &str| (k == "HOME").then(|| "/home/alice".to_string());
    assert_eq!(state_dir_for(&env, true), PathBuf::from(ROOT_STATE_DIR));
    assert_eq!(
        state_dir_for(&env, false),
        PathBuf::from("/home/alice/.local/state/tick")
    );

    let d = tempfile::tempdir().unwrap();
    let me = std::fs::metadata(d.path()).unwrap().uid();
    let ok = d.path().join("ok");
    std::fs::create_dir(&ok).unwrap();
    std::fs::set_permissions(&ok, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(check_dir_owned_by(&ok, me), Ok(()));
    assert_eq!(check_dir_owned_by(&ok.join("not-yet"), me), Ok(()));
    let open = d.path().join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        check_dir_owned_by(&open, me)
            .unwrap_err()
            .contains("writable")
    );
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&ok, &link).unwrap();
    assert!(
        check_dir_owned_by(&link, me)
            .unwrap_err()
            .contains("symlink")
    );
    if me != 0 {
        assert!(
            check_dir_owned_by(&ok, me + 1)
                .unwrap_err()
                .contains("owned by")
        );
    }

    // A new journal is private.
    let j = ok.join("j.db");
    drop(Sqlite::open(&j).unwrap());
    assert_eq!(std::fs::metadata(&j).unwrap().mode() & 0o777, 0o600);
}

/// One user's chatty jobs are held to that user's byte budget, oldest runs first; another
/// user's and root's history is untouched.
#[test]
fn one_owner_cannot_fill_the_journal() {
    let d = tempfile::tempdir().unwrap();
    let s = Sqlite::open(&d.path().join("j.db")).unwrap();
    let t0 = Timestamp::from_second(1_000_000).unwrap();
    let mut runs = Vec::new();
    for i in 0..40 {
        for job in ["flood-a", "flood-b"] {
            let mut r = tick_executor_free_run(job, i);
            r.started = t0 + (i as i64).seconds();
            r.stdout_tail = "x".repeat(10_000);
            runs.push(r);
        }
    }
    for (job, n) in [("bob-job", 5), ("root-job", 5)] {
        for i in 0..n {
            let mut r = tick_executor_free_run(job, i);
            r.started = t0 + (i as i64).seconds();
            r.stdout_tail = "y".repeat(10_000);
            runs.push(r);
        }
    }
    s.put_many(&runs).unwrap();
    let owner = |j: &str| {
        Some(
            match j {
                "bob-job" => "bob",
                "root-job" => "root",
                _ => "mallory",
            }
            .to_string(),
        )
    };
    // 100 kB for each user: mallory keeps about 10 of her 80 runs, the newest ones.
    let dropped = s.prune_owner_bytes(100_000, &owner).unwrap();
    assert!((68..=72).contains(&dropped), "dropped {dropped}");
    let count = |job: &str| {
        s.runs(&Query {
            job_id: job.into(),
            limit: 1000,
            ..Query::default()
        })
        .unwrap()
    };
    assert_eq!(count("bob-job").len(), 5);
    assert_eq!(count("root-job").len(), 5);
    let left = count("flood-a");
    assert!(
        left.iter().all(|r| r.started >= t0 + 30.seconds()),
        "oldest kept"
    );
    assert_eq!(s.prune_owner_bytes(0, &owner).unwrap(), 0, "0 turns it off");
}

fn tick_executor_free_run(job: &str, i: usize) -> Run {
    Run {
        id: format!("{job}-{i}"),
        job_id: job.into(),
        host: "h".into(),
        scheduled: None,
        started: Timestamp::UNIX_EPOCH,
        finished: None,
        status: RunStatus::Succeeded,
        exit_code: 0,
        attempt: 1,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    }
}
