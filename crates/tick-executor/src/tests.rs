//! Ports of executor_test.go and coverage_test.go. Real `sh` processes, temp dirs.
use super::*;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::thread;

struct TestSpec {
    spec: Spec,
    _home: tempfile::TempDir,
}

fn test_spec(name: &str, cmd: &str) -> TestSpec {
    let home = tempfile::tempdir().unwrap();
    let h = home.path().to_string_lossy().into_owned();
    TestSpec {
        spec: Spec {
            job_id: format!("job-{name}").into(),
            command: cmd.to_string(),
            env: Some(Arc::new(cron_env(
                &Account {
                    name: "tester".into(),
                    home: h,
                },
                &BTreeMap::new(),
            ))),
            lock_dir: Some(home.path().join("locks").into()),
            ..Spec::default()
        },
        _home: home,
    }
}

fn check_filled(r: &Run) {
    assert!(
        !r.id.is_empty()
            && !r.job_id.is_empty()
            && !r.host.is_empty()
            && r.finished.is_some()
            && r.attempt >= 1,
        "run not fully filled: {r:?}"
    );
    assert!(
        r.finished.unwrap() >= r.started,
        "finished before started: {r:?}"
    );
    assert!(
        r.status == RunStatus::Succeeded || !r.reason.is_empty(),
        "status {:?} without a reason",
        r.status
    );
}

fn bg() -> Context {
    Context::new()
}

fn now() -> Timestamp {
    Timestamp::now()
}

#[test]
fn test_run_basics() {
    let sched: Timestamp = "2026-12-03T02:00:00Z".parse().unwrap();
    let cases = [
        (
            "success",
            "echo hello",
            "",
            RunStatus::Succeeded,
            0,
            "hello\n",
            "",
            "",
        ),
        (
            "exit code",
            "echo boom >&2; exit 3",
            "",
            RunStatus::Failed,
            3,
            "",
            "boom\n",
            "exit status 3: boom",
        ),
        (
            "stdin from percent",
            "cat",
            "line1\nline2\n",
            RunStatus::Succeeded,
            0,
            "line1\nline2\n",
            "",
            "",
        ),
        (
            "not found",
            "definitely-not-a-binary-xyz",
            "",
            RunStatus::Failed,
            127,
            "",
            "not found",
            "exit status 127",
        ),
        (
            "signal",
            "kill -9 $$",
            "",
            RunStatus::Failed,
            137,
            "",
            "",
            "killed by signal",
        ),
    ];
    for (name, cmd, stdin, want_status, want_exit, want_out, want_err, want_reason) in cases {
        let mut t = test_spec(name, cmd);
        t.spec.stdin = stdin.to_string();
        let r = Local {
            host: "h1".into(),
            ..Local::default()
        }
        .run(&bg(), &t.spec, sched);
        check_filled(&r);
        assert_eq!(
            (r.status, r.exit_code),
            (want_status, want_exit),
            "{name}: reason {:?}",
            r.reason
        );
        if !want_out.is_empty() {
            assert_eq!(r.stdout_tail, want_out, "{name}");
        }
        assert!(
            r.stderr_tail.contains(want_err),
            "{name}: stderr {:?}",
            r.stderr_tail
        );
        assert!(
            r.reason.contains(want_reason),
            "{name}: reason {:?}",
            r.reason
        );
        assert!(
            r.scheduled == Some(sched) && r.host == "h1" && r.attempt == 1,
            "{name}: {r:?}"
        );
    }
}

#[test]
fn test_cron_like_environment() {
    // Go sets TICK_LEAK_CHECK with t.Setenv; mutating the environment is unsafe in Rust 2024,
    // so the leak probe is CARGO_PKG_NAME, which cargo sets for every test process.
    let mut t = test_spec(
        "env",
        r#"echo "PATH=$PATH"; echo "SHELL=$SHELL"; echo "HOME=$HOME"; echo "LOGNAME=$LOGNAME"; echo "LEAK=$CARGO_PKG_NAME"; echo "FOO=$FOO"; pwd -P"#,
    );
    let home = t.spec.env.as_ref().unwrap()["HOME"].clone();
    let entry: BTreeMap<String, String> = [("FOO", "bar"), ("LOGNAME", "evil")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    t.spec.env = Some(Arc::new(cron_env(
        &Account {
            name: "tester".into(),
            home: home.clone(),
        },
        &entry,
    )));
    let r = Local::default().run(&bg(), &t.spec, now());
    let real_home = fs::canonicalize(&home)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for want in [
        "PATH=/usr/bin:/bin\n".to_string(),
        "SHELL=/bin/sh\n".to_string(),
        format!("HOME={home}\n"),
        "LOGNAME=tester\n".to_string(),
        "LEAK=\n".to_string(),
        "FOO=bar\n".to_string(),
        format!("{real_home}\n"),
    ] {
        assert!(
            r.stdout_tail.contains(&want),
            "output {:?} missing {want:?}",
            r.stdout_tail
        );
    }
    assert!(
        !std::env::var("CARGO_PKG_NAME")
            .unwrap_or_default()
            .is_empty(),
        "leak probe not set in the test process"
    );
}

#[test]
fn test_timeout_kills_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("survived");
    // The grandchild would write the marker after 1s if it survived the group kill.
    let mut t = test_spec(
        "timeout",
        &format!("(sleep 1; touch {}) & sleep 30", marker.display()),
    );
    t.spec.timeout = Duration::from_millis(150);
    let start = Instant::now();
    let r = Local {
        kill_grace: Duration::from_millis(100),
        ..Local::default()
    }
    .run(&bg(), &t.spec, now());
    check_filled(&r);
    assert!(
        r.status == RunStatus::TimedOut && r.reason.contains("timed out after 150ms"),
        "got {:?} {:?}",
        r.status,
        r.reason
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "took {:?}, kill did not work",
        start.elapsed()
    );
    thread::sleep(Duration::from_millis(1200));
    assert!(!marker.exists(), "grandchild survived the timeout");
}

#[test]
fn test_timeout_escalates_to_sigkill() {
    let mut t = test_spec("sigkill", "trap '' TERM; sleep 30");
    t.spec.timeout = Duration::from_millis(100);
    let start = Instant::now();
    let r = Local {
        kill_grace: Duration::from_millis(100),
        ..Local::default()
    }
    .run(&bg(), &t.spec, now());
    assert!(
        r.status == RunStatus::TimedOut && start.elapsed() < Duration::from_secs(3),
        "got {:?} after {:?}",
        r.status,
        start.elapsed()
    );
}

#[test]
fn test_context_cancel() {
    let t = test_spec("cancel", "sleep 30");
    let ctx = Context::new().with_timeout(Duration::from_millis(100));
    let r = Local {
        kill_grace: Duration::from_millis(100),
        ..Local::default()
    }
    .run(&ctx, &t.spec, now());
    assert!(
        r.status == RunStatus::Failed && r.reason.contains("canceled"),
        "got {:?} {:?}",
        r.status,
        r.reason
    );
    assert!(
        r.reason.contains("context deadline exceeded"),
        "{:?}",
        r.reason
    );
}

#[test]
fn test_overlap_lock_skips() {
    let mut t = test_spec("overlap", "sleep 0.5");
    t.spec.lock = true;
    // on_start fires once the first run's process is up, i.e. while it holds the lock.
    let (tx, rx) = crossbeam_channel::bounded::<()>(1);
    let l = Local {
        on_start: Some(Arc::new(move |_: &Run| {
            let _ = tx.try_send(());
        })),
        ..Local::default()
    };
    let (l1, s1) = (l.clone(), t.spec.clone());
    let first = thread::spawn(move || l1.run(&Context::new(), &s1, Timestamp::now()));
    rx.recv_timeout(Duration::from_secs(5))
        .expect("first run never started");
    let second = l.run(&bg(), &t.spec, now());
    let first = first.join().unwrap();
    check_filled(&second);
    assert!(
        second.status == RunStatus::Skipped && second.reason.contains("overlap"),
        "second run = {:?} {:?}",
        second.status,
        second.reason
    );
    assert_eq!(
        first.status,
        RunStatus::Succeeded,
        "first run: {:?}",
        first.reason
    );
    // Lock released afterwards.
    let third = l.run(&bg(), &t.spec, now());
    assert_eq!(
        third.status,
        RunStatus::Succeeded,
        "third run: {:?}",
        third.reason
    );
}

#[test]
fn test_retries_with_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("n");
    let c = counter.display();
    // Fails twice, then succeeds.
    let mut t = test_spec(
        "retries",
        &format!("n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {c}; [ $n -ge 3 ]"),
    );
    t.spec.retries = 5;
    t.spec.backoff = Duration::from_secs(10);
    let slept = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (sl, at) = (slept.clone(), attempts.clone());
    let l = Local {
        sleep: Some(Arc::new(move |_: &Context, d| {
            sl.lock().unwrap().push(d);
            Ok(())
        })),
        on_attempt: Some(Arc::new(move |r: &Run| at.lock().unwrap().push(r.clone()))),
        ..Local::default()
    };
    let r = l.run(&bg(), &t.spec, now());
    assert!(
        r.status == RunStatus::Succeeded && r.attempt == 3,
        "final = {:?} attempt {} ({:?})",
        r.status,
        r.attempt,
        r.reason
    );
    let attempts = attempts.lock().unwrap();
    assert!(
        attempts.len() == 2 && attempts[0].attempt == 1 && attempts[1].attempt == 2,
        "{attempts:?}"
    );
    assert!(
        attempts[0].id != attempts[1].id && attempts[1].id != r.id,
        "attempt IDs not distinct"
    );
    assert!(
        attempts[0]
            .reason
            .contains("attempt 1 of 6, retrying in 10s"),
        "{:?}",
        attempts[0].reason
    );
    assert_eq!(
        *slept.lock().unwrap(),
        vec![Duration::from_secs(10), Duration::from_secs(20)]
    );
}

#[test]
fn test_retries_exhausted() {
    let mut t = test_spec("exhausted", "exit 1");
    t.spec.retries = 2;
    let r = Local::default().run(&bg(), &t.spec, now());
    assert!(
        r.status == RunStatus::Failed && r.attempt == 3 && r.reason.contains("attempt 3 of 3"),
        "got {:?} attempt {} {:?}",
        r.status,
        r.attempt,
        r.reason
    );
}

#[test]
fn test_retry_canceled_during_backoff() {
    let mut t = test_spec("canceled-backoff", "exit 1");
    t.spec.retries = 3;
    t.spec.backoff = Duration::from_secs(3600);
    let ctx = Context::new();
    let c2 = ctx.clone();
    let l = Local {
        sleep: Some(Arc::new(move |_: &Context, _| {
            c2.cancel();
            Err(ContextError::Canceled)
        })),
        ..Local::default()
    };
    let r = l.run(&ctx, &t.spec, now());
    assert!(
        r.status == RunStatus::Failed && r.attempt == 1 && r.reason.contains("retry canceled"),
        "got {:?} attempt {} {:?}",
        r.status,
        r.attempt,
        r.reason
    );
}

#[test]
fn test_backoff() {
    let s = Duration::from_secs;
    assert_eq!(backoff(Duration::ZERO, 3), Duration::ZERO);
    assert_eq!(backoff(s(1), 1), s(1));
    assert_eq!(backoff(s(1), 4), s(8));
    assert_eq!(backoff(s(60), 30), MAX_BACKOFF);
    assert_eq!(backoff(Duration::MAX, 2), MAX_BACKOFF);
}

#[test]
fn test_output_capped() {
    let mut t = test_spec(
        "capped",
        r#"i=0; while [ $i -lt 200 ]; do echo "line $i"; i=$((i+1)); done"#,
    );
    t.spec.max_output = 64;
    let live = SharedBuf::new();
    t.spec.stdout = Some(Output::new(live.clone()));
    let r = Local::default().run(&bg(), &t.spec, now());
    assert!(
        r.stdout_tail.starts_with("[tick: ") && r.stdout_tail.ends_with("line 199\n"),
        "tail = {:?}",
        r.stdout_tail
    );
    assert!(live.contents().contains("line 0\n"), "live tee lost output");
    assert!(format!("{:?}", t.spec).contains("Output"));
}

#[test]
fn test_assertions_after_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = test_spec(
        "assert",
        &format!("touch {}", dir.path().join("backup.gz").display()),
    ); // exit 0, zero bytes
    t.spec.expect = [
        (
            "expect.file".to_string(),
            dir.path().join("*.gz").to_string_lossy().into_owned(),
        ),
        ("expect.minsize".to_string(), "1KB".to_string()),
    ]
    .into_iter()
    .collect();
    let r = Local::default().run(&bg(), &t.spec, now());
    assert!(
        r.status == RunStatus::Failed
            && r.reason.contains("expect.minsize")
            && r.assertions.len() == 2,
        "got {:?} {:?} {:?}",
        r.status,
        r.reason,
        r.assertions
    );
}

#[test]
fn test_empty_command_and_bad_shell() {
    let t = test_spec("empty", "");
    let r = Local::default().run(&bg(), &t.spec, now());
    check_filled(&r);
    assert_eq!(r.status, RunStatus::Failed);
    let mut t = test_spec("badshell", "true");
    t.spec.shell = "/nonexistent/shell".into();
    let r = Local::default().run(&bg(), &t.spec, now());
    check_filled(&r);
    assert!(
        r.status == RunStatus::Failed && r.reason.starts_with("start:"),
        "got {:?} {:?}",
        r.status,
        r.reason
    );
}

#[test]
fn test_background_child_holding_pipe() {
    let t = test_spec("bgchild", "sleep 5 & echo started");
    let start = Instant::now();
    let r = Local {
        wait_delay: Duration::from_millis(100),
        ..Local::default()
    }
    .run(&bg(), &t.spec, now());
    assert!(
        r.status == RunStatus::Succeeded && start.elapsed() < Duration::from_secs(3),
        "got {:?} {:?} after {:?}",
        r.status,
        r.reason,
        start.elapsed()
    );
}

#[test]
fn test_tail() {
    let tl = Tail::new(5);
    tl.write(b"ab");
    tl.write(b"cdefg");
    assert!(tl.bytes() == b"cdefg" && tl.dropped() == 2 && tl.total() == 7);
    tl.write(b"0123456789");
    assert!(
        tl.bytes() == b"56789" && tl.dropped() == 12,
        "{:?} {}",
        tl.bytes(),
        tl.dropped()
    );
    tl.write(b"x");
    assert_eq!(tl.bytes(), b"6789x");
    assert_eq!(tl.to_string(), "[tick: 13 earlier bytes truncated]\n6789x");
}

#[test]
fn test_lock_path() {
    let (a, b) = (
        lock_path(Path::new("/l"), "a/b"),
        lock_path(Path::new("/l"), "a_b"),
    );
    assert!(
        a != b && a.to_string_lossy().starts_with("/l/a_b-"),
        "{a:?} {b:?}"
    );
}

#[test]
fn test_cron_env() {
    let entry: BTreeMap<String, String> = [("PATH", "/opt/bin:/usr/bin"), ("MAILTO", "x")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let env = cron_env(
        &Account {
            name: "bob".into(),
            home: "/home/bob".into(),
        },
        &entry,
    );
    assert!(
        env["PATH"] == "/opt/bin:/usr/bin"
            && env["SHELL"] == "/bin/sh"
            && env["HOME"] == "/home/bob"
            && env["USER"] == "bob"
            && env["MAILTO"] == "x",
        "{env:?}"
    );
    let m = env_map(["A=1", "B=x=y", "bad", "A=2", "=v"]);
    assert!(m["A"] == "2" && m["B"] == "x=y" && m.len() == 2, "{m:?}");
    assert_eq!(env_list(&m), vec!["A=2", "B=x=y"]);
    assert!(process_env().contains_key("PATH"));
}

#[test]
fn test_on_start_shares_id() {
    let started = Arc::new(Mutex::new(Vec::new()));
    let s2 = started.clone();
    let l = Local {
        on_start: Some(Arc::new(move |r: &Run| s2.lock().unwrap().push(r.clone()))),
        ..Local::default()
    };
    let t = test_spec("onstart", "true");
    let r = l.run(&bg(), &t.spec, now());
    let started = started.lock().unwrap();
    assert!(
        started.len() == 1 && started[0].id == r.id && started[0].status == RunStatus::Started,
        "{started:?}"
    );
}

// ---- coverage_test.go ----

#[test]
fn test_accounts() {
    let cur = current_account();
    assert!(!cur.name.is_empty(), "current_account has no name");
    let got = lookup_account(&cur.name).unwrap();
    assert!(got.name == cur.name && !got.home.is_empty(), "{got:?}");
    assert!(lookup_account("no-such-user-tick-xyz").is_err());
}

#[test]
fn test_set_user() {
    let cur = current_account();
    for name in ["", cur.name.as_str()] {
        assert_eq!(
            proc::credential_for(name),
            Ok(None),
            "credential_for({name:?})"
        );
    }
    let err = proc::credential_for("no-such-user-tick-xyz").unwrap_err();
    assert!(err.contains("run as"), "unknown user: {err}");
    let other = if cur.name == "root" { "nobody" } else { "root" };
    if lookup_account(other).is_err() {
        return; // no second account to switch to
    }
    let res = proc::credential_for(other);
    if !is_root() {
        let err = res.unwrap_err();
        assert!(
            err.contains("must run as root"),
            "non-root switch to {other}: {err}"
        );
        return;
    }
    let cred = res.unwrap().expect("root switch has a credential");
    let mut cmd = Command::new("true");
    proc::apply_credential(&mut cmd, &cred);
}

#[test]
fn test_run_as_unknown_user_fails() {
    let mut t = test_spec("unknown-user", "echo never");
    t.spec.user = "no-such-user-tick-xyz".into();
    let r = Local::default().run(&bg(), &t.spec, now());
    check_filled(&r);
    assert!(
        r.status == RunStatus::Failed && r.exit_code == -1 && r.reason.contains("run as"),
        "got {:?} {} {:?}",
        r.status,
        r.exit_code,
        r.reason
    );
}

#[test]
fn test_with_defaults() {
    let s = with_defaults(Spec::default());
    assert_eq!(s.env.as_ref().unwrap()["PATH"], CRON_PATH);
    assert!(
        s.shell == CRON_SHELL && s.max_output == DEFAULT_MAX_OUTPUT && s.lock_dir.is_some(),
        "{s:?}"
    );
    // An env without SHELL or HOME falls back to /bin/sh and /.
    let bare: BTreeMap<String, String> = [("PATH".to_string(), CRON_PATH.to_string())]
        .into_iter()
        .collect();
    let s = with_defaults(Spec {
        env: Some(Arc::new(bare)),
        ..Spec::default()
    });
    assert!(s.shell == "/bin/sh" && s.dir == "/", "{s:?}");
    // Explicit values are kept.
    let env: BTreeMap<String, String> = [("SHELL", "/bin/bash"), ("HOME", "/tmp")]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let s = with_defaults(Spec {
        env: Some(Arc::new(env)),
        max_output: 7,
        lock_dir: Some(Path::new("/x").into()),
        ..Spec::default()
    });
    assert!(
        s.shell == "/bin/bash"
            && s.dir == "/tmp"
            && s.max_output == 7
            && s.lock_dir.as_deref() == Some(Path::new("/x")),
        "{s:?}"
    );
}

#[test]
fn test_run_with_bare_environment() {
    let dir = tempfile::tempdir().unwrap();
    let env: BTreeMap<String, String> = [("PATH".to_string(), CRON_PATH.to_string())]
        .into_iter()
        .collect();
    let s = Spec {
        job_id: "bare".into(),
        command: "pwd".into(),
        env: Some(Arc::new(env)),
        lock_dir: Some(dir.path().into()),
        ..Spec::default()
    };
    let r = Local::default().run(&bg(), &s, now());
    assert!(
        r.status == RunStatus::Succeeded && r.stdout_tail.trim() == "/",
        "got {:?} {:?} ({:?})",
        r.status,
        r.stdout_tail,
        r.reason
    );
}

#[test]
fn test_injected_clock() {
    let at: Timestamp = "2030-01-01T00:00:00Z".parse().unwrap();
    let l = Local {
        now: Some(Arc::new(move || at)),
        host: "h".into(),
        ..Local::default()
    };
    let t = test_spec("clock", "true");
    let r = l.run(&bg(), &t.spec, at);
    assert!(
        r.started == at && r.finished == Some(at) && r.host == "h",
        "{r:?}"
    );
}

#[test]
fn test_default_sleep() {
    let l = Local::default();
    assert_eq!(l.sleep(&bg(), Duration::from_millis(1)), Ok(()));
    assert_eq!(
        l.sleep(&Context::canceled(), Duration::from_secs(3600)),
        Err(ContextError::Canceled)
    );
}

#[test]
fn test_lock_dir_unusable() {
    let mut t = test_spec("lockdir", "true");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    fs::write(&file, b"").unwrap();
    t.spec.lock = true;
    t.spec.lock_dir = Some(file.join("locks").into()); // a path under a regular file
    let r = Local::default().run(&bg(), &t.spec, now());
    check_filled(&r);
    assert!(
        r.status == RunStatus::Failed && r.reason.starts_with("lock: "),
        "got {:?} {:?}",
        r.status,
        r.reason
    );
}

#[test]
fn test_lock_path_long_id() {
    let long = "a/b".repeat(50);
    let p = lock_path(Path::new("/d"), &long);
    let base = p.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        base.len() == 64 + 1 + 8 + ".lock".len() && !base[..64].contains('/'),
        "{p:?}"
    );
    assert_ne!(
        lock_path(Path::new("/d"), &(long.clone() + "x")),
        p,
        "distinct long IDs collide"
    );
}

#[test]
fn test_last_line() {
    let long = "x".repeat(300);
    for (input, want) in [
        (String::new(), String::new()),
        ("one\ntwo\n\n".to_string(), "two".to_string()),
        ("  solo  ".to_string(), "solo".to_string()),
        (format!("a\n{long}"), format!("{}…", "x".repeat(200))),
        (
            format!("{}é", "x".repeat(199)),
            format!("{}…", "x".repeat(199)),
        ),
    ] {
        assert_eq!(last_line(&input), want);
    }
}

#[test]
fn test_exit_info_without_process_state() {
    assert_eq!(
        proc::exit_info(None, Some(&WaitError::Other("boom".into()))),
        (-1, "boom".to_string())
    );
    assert_eq!(
        proc::exit_info(None, None),
        (-1, "no process state".to_string())
    );
    assert_eq!(proc::exit_info(None, Some(&WaitError::WaitDelay)).0, -1);
    proc::signal_group(None, true); // no process: must not panic
}

#[test]
fn test_exit_info_zero_with_error() {
    let ok = proc::exit_status_from_raw(0);
    assert_eq!(
        proc::exit_info(Some(ok), Some(&WaitError::Other("copy failed".into()))),
        (-1, "copy failed".into())
    );
    assert_eq!(
        proc::exit_info(Some(ok), Some(&WaitError::WaitDelay)),
        (0, String::new())
    );
    assert_eq!(
        proc::exit_info(Some(proc::exit_status_from_raw(3 << 8)), None),
        (3, "exit status 3".into())
    );
    assert_eq!(
        proc::exit_info(Some(proc::exit_status_from_raw(15)), None),
        (143, "killed by signal terminated".into())
    );
}

#[test]
fn test_new_tail_default() {
    let tl = Tail::new(0);
    tl.write(&vec![b'y'; DEFAULT_MAX_OUTPUT + 10]);
    assert!(tl.bytes().len() == DEFAULT_MAX_OUTPUT && tl.dropped() == 10);
}

// ---- Rust-only checks of helpers ----

#[test]
fn signal_names_and_ids() {
    assert_eq!(proc::signal_name(9), "killed");
    assert_eq!(proc::signal_name(1), "hangup");
    assert_eq!(proc::signal_name(999), "signal 999");
    let names: Vec<String> = (1..=31).map(proc::signal_name).collect();
    assert!(names.iter().all(|n| !n.is_empty()));
    let a = new_run_id(Timestamp::UNIX_EPOCH);
    let b = new_run_id(Timestamp::UNIX_EPOCH);
    assert!(
        a.starts_with("0-") && a != b && a.len() == 2 + 16,
        "{a} {b}"
    );
    assert!(
        new_run_id(Timestamp::UNIX_EPOCH - jiff::SignedDuration::from_secs(1))
            .starts_with("-3b9aca00-")
    );
    assert!(!hostname().is_empty());
    assert_eq!(hex(&[0, 255, 16]), "00ff10");
    assert_eq!(proc::io_error(&std::io::Error::other("plain")), "plain");
    assert_eq!(
        proc::io_error(&std::io::Error::from_raw_os_error(2)),
        "no such file or directory"
    );
    let r = blank_run("j", "h");
    assert!(r.job_id == "j" && r.host == "h" && r.id.is_empty());
}

#[test]
fn live_tee_failure_is_an_error() {
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(32))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut t = test_spec("tee", "echo hi");
    t.spec.stdout = Some(Output::new(Broken));
    let r = Local::default().run(&bg(), &t.spec, now());
    assert!(
        r.status == RunStatus::Failed && r.exit_code == -1,
        "{:?} {}",
        r.status,
        r.exit_code
    );
    assert!(r.reason.contains("broken pipe"), "{:?}", r.reason);
}

#[test]
fn lock_reports_held_to_a_second_locker() {
    let dir = tempfile::tempdir().unwrap();
    let p = lock_path(dir.path(), "j");
    let g = acquire_lock(&p).unwrap();
    assert!(matches!(acquire_lock(&p), Err(LockError::Held)));
    drop(g);
    assert!(acquire_lock(&p).is_ok());
}

#[test]
fn large_stdin_and_output_through_one_thread() {
    // 1 MiB of stdin (far over a pipe buffer) is fed while 1 MiB comes back on stdout and
    // 256 KiB on stderr: the single supervising loop must not deadlock on any of the pipes.
    let mut t = test_spec("bigio", "cat; head -c 262144 /dev/zero | tr '\\0' e >&2");
    t.spec.stdin = "x".repeat(1 << 20);
    t.spec.max_output = 1000;
    let live = SharedBuf::new();
    t.spec.stdout = Some(Output::new(live.clone()));
    let start = Instant::now();
    let r = Local::default().run(&bg(), &t.spec, now());
    assert_eq!(r.status, RunStatus::Succeeded, "{:?}", r.reason);
    assert_eq!(live.contents().len(), 1 << 20, "live tee got every byte");
    assert!(r.stdout_tail.ends_with(&"x".repeat(1000)), "stdout tail");
    assert!(r.stderr_tail.ends_with(&"e".repeat(1000)), "stderr tail");
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn job_that_ignores_stdin_and_closes_its_output() {
    // Closes stdout/stderr early and keeps running: the exit is still seen promptly, and
    // unread stdin does not hold the attempt open.
    let mut t = test_spec("closed", "exec >/dev/null 2>&1; sleep 0.3; exit 3");
    t.spec.stdin = "y".repeat(1 << 20);
    let start = Instant::now();
    let r = Local::default().run(&bg(), &t.spec, now());
    assert_eq!(r.exit_code, 3, "{:?}", r.reason);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

proptest::proptest! {
    #[test]
    fn tail_keeps_exactly_the_last_bytes(
        max in 1usize..64,
        chunks in proptest::collection::vec(proptest::collection::vec(proptest::num::u8::ANY, 0..100), 0..20),
    ) {
        let t = Tail::new(max);
        let mut all = Vec::new();
        for c in &chunks {
            t.write(c);
            all.extend_from_slice(c);
        }
        let keep = all.len().min(max);
        proptest::prop_assert_eq!(t.bytes(), all[all.len() - keep..].to_vec());
        proptest::prop_assert_eq!(t.total(), all.len() as u64);
        proptest::prop_assert_eq!(t.dropped(), (all.len() - keep) as u64);
    }
}

#[test]
fn clean_file_mappings_picks_only_untouched_read_only_files() {
    let smaps = "\
aaaa0000-aaaa4000 r-xp 00000000 00:2a 12 /usr/bin/tick
Rss: 16 kB
Anonymous: 0 kB
aaaa4000-aaaa6000 r--p 00004000 00:2a 12 /usr/bin/tick
Anonymous: 8 kB
aaaa6000-aaaa7000 rw-p 00006000 00:2a 12 /usr/bin/tick
Anonymous: 0 kB
bbbb0000-bbbb1000 r--p 00000000 00:00 0 [vvar]
Anonymous: 0 kB
cccc0000-cccc2000 r--p 00000000 00:00 0
Anonymous: 0 kB
dddd0000-dddd3000 r--p 00000000 00:2a 99 /usr/lib/libc.so.6
Anonymous: 0 kB
";
    assert_eq!(
        clean_file_mappings(smaps),
        vec![(0xaaaa0000, 0x4000), (0xdddd0000, 0x3000)]
    );
    assert!(clean_file_mappings("").is_empty());
    release_free_memory(); // must be harmless here too
    assert_eq!(
        Local::default()
            .run(&bg(), &test_spec("after", "echo ok").spec, now())
            .exit_code,
        0
    );
}

/// A job leads its own process group, and its own session when tick has a terminal.
#[cfg(target_os = "linux")]
#[test]
fn jobs_run_in_their_own_session() {
    // /proc/self/stat fields 5 and 6 are the pgid and session id; $$ is the shell's pid.
    let t = test_spec(
        "session",
        r#"set -- $(cut -d')' -f2 /proc/$$/stat); echo "pid=$$ pgid=$3 sid=$4""#,
    );
    let r = Local::default().run(&bg(), &t.spec, now());
    let out = r.stdout_tail.trim().to_string();
    let pid = out.split(' ').next().unwrap().trim_start_matches("pid=");
    assert!(out.starts_with(&format!("pid={pid} pgid={pid} ")), "{r:?}");
    // A new session only when there is a terminal to leave (see privdrop::new_session).
    let sid = out.rsplit("sid=").next().unwrap();
    assert_eq!(
        sid == pid,
        crate::privdrop::has_controlling_terminal(),
        "{r:?}"
    );
}

/// Root enters the job's directory as the job's user: a HOME the user cannot enter fails the
/// job, as under cron, instead of starting it in a directory only root can reach.
#[cfg(target_os = "linux")]
#[test]
fn root_enters_the_directory_as_the_user() {
    if !is_root() || proc::credential_for("nobody").ok().flatten().is_none() {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let private = d.path().join("private");
    fs::create_dir(&private).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(d.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let mut t = test_spec("chdir", "pwd");
    t.spec.user = "nobody".into();
    t.spec.lock_dir = None;
    t.spec.dir = private.to_string_lossy().into_owned();
    let r = Local::default().run(&bg(), &t.spec, now());
    assert_eq!(r.status, RunStatus::Failed, "{r:?}");
    assert!(r.reason.contains("permission denied"), "{r:?}");
    t.spec.dir = "/".into();
    let r = Local::default().run(&bg(), &t.spec, now());
    assert_eq!(r.status, RunStatus::Succeeded, "{r:?}");
    assert_eq!(r.stdout_tail, "/\n");
}

#[test]
fn lock_files_never_follow_symlinks() {
    let d = tempfile::tempdir().unwrap();
    let target = d.path().join("target");
    let path = lock_path(d.path(), "job");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(matches!(acquire_lock(&path), Err(LockError::Io(_))));
    assert!(!target.exists(), "the symlink was followed");
}

/// Whether `pid` is gone: no process, or (on Linux, where an orphan may wait for a reaper) at
/// most a zombie.
fn process_gone(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        return stat
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z');
    }
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err()
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(10), "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The shell exits on SIGTERM; a grandchild that ignores it and holds no pipe is killed by the
/// final SIGKILL, which (on Linux and macOS) is sent while the shell is still an unreaped
/// zombie, so its process group id cannot have been reused. The run reports the shell's own status.
#[test]
fn final_kill_reaches_stragglers_after_the_shell_exited() {
    let dir = tempfile::tempdir().unwrap();
    let pidf = dir.path().join("pid");
    let mut t = test_spec(
        "straggler",
        &format!(
            "(trap '' TERM; exec sleep 30) >/dev/null 2>&1 </dev/null & echo $! > {}; sleep 30",
            pidf.display()
        ),
    );
    t.spec.timeout = Duration::from_millis(300);
    let start = Instant::now();
    let r = Local {
        kill_grace: Duration::from_secs(20),
        ..Local::default()
    }
    .run(&bg(), &t.spec, now());
    assert_eq!(r.status, RunStatus::TimedOut, "{r:?}");
    assert!(r.reason.contains("killed by signal terminated"), "{r:?}");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "waited for the kill grace: {:?}",
        start.elapsed()
    );
    let pid: i32 = fs::read_to_string(&pidf).unwrap().trim().parse().unwrap();
    wait_until("the straggler survived the final SIGKILL", || {
        process_gone(pid)
    });
}

/// The supervisor sees the exit without reaping: the status is still there for `wait` (the
/// orphan reaper's bookkeeping exists on Linux only).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn exit_is_seen_without_reaping() {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg("read x");
    cmd.stdin(std::process::Stdio::piped());
    let mut child = supervise::spawn(&mut cmd).unwrap();
    let pid = child.id();
    assert_eq!(supervise::exited(pid), Some(false), "running");
    drop(child.child().stdin.take()); // EOF: `read` fails, the shell exits 1
    wait_until("exit not seen", || supervise::exited(pid) == Some(true));
    assert_eq!(child.try_wait().unwrap().unwrap().code(), Some(1));
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg("exit 7");
    let mut child = supervise::spawn(&mut cmd).unwrap();
    let pid = child.id();
    #[cfg(target_os = "linux")]
    assert!(supervise::orphans::is_managed(pid));
    wait_until("exit not seen", || supervise::exited(pid) == Some(true));
    assert_eq!(supervise::exited(pid), Some(true), "seen twice: not reaped");
    #[cfg(target_os = "linux")]
    assert!(supervise::orphans::is_managed(pid), "managed until reaped");
    let st = child.try_wait().unwrap().expect("still waitable");
    assert_eq!(st.code(), Some(7));
    #[cfg(target_os = "linux")]
    assert!(!supervise::orphans::is_managed(pid), "released by the reap");
    // Waiting again answers from the record: nothing is released twice (the pid may belong
    // to a newer managed child by now).
    assert_eq!(child.wait().unwrap().code(), Some(7));
    assert_eq!(child.try_wait().unwrap().unwrap().code(), Some(7));
    // A running child stays managed through a try_wait that finds it running.
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg("read x");
    cmd.stdin(std::process::Stdio::piped());
    let mut child = supervise::spawn(&mut cmd).unwrap();
    let pid = child.id();
    assert_eq!(child.try_wait().unwrap(), None);
    #[cfg(target_os = "linux")]
    assert!(supervise::orphans::is_managed(pid));
    // Dropped unreaped: handed to the reaper.
    drop(child);
    #[cfg(target_os = "linux")]
    assert!(!supervise::orphans::is_managed(pid));
    let _ = pid;
}

/// With `adopt_orphans`, a job's background process that outlives it is reparented to tick and
/// reaped when it exits, instead of staying a zombie.
#[cfg(target_os = "linux")]
#[test]
fn orphans_of_jobs_are_reaped() {
    adopt_orphans().unwrap();
    adopt_orphans().unwrap(); // idempotent
    let t = test_spec("orphan", "(sleep 1 >/dev/null 2>&1 </dev/null & echo $!)");
    let r = Local::default().run(&bg(), &t.spec, now());
    assert_eq!(r.status, RunStatus::Succeeded, "{r:?}");
    let pid: i32 = r.stdout_tail.trim().parse().unwrap();
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    if let Some(rest) = stat.rsplit(')').next() {
        let ppid: u32 = rest.split_whitespace().nth(1).unwrap().parse().unwrap();
        assert_eq!(ppid, std::process::id(), "not adopted: {stat}");
    }
    // Gone entirely, not a zombie.
    wait_until("the orphan was not reaped", || {
        !Path::new(&format!("/proc/{pid}")).exists()
    });
}

/// Orphans left in tick's own session (a grandchild of one of tick's helpers, not of a job)
/// are reaped too.
#[cfg(target_os = "linux")]
#[test]
fn orphans_in_ticks_own_session_are_reaped() {
    adopt_orphans().unwrap();
    let o = supervise::output(
        Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 0.3 >/dev/null 2>&1 </dev/null & echo $!")
            .stdin(std::process::Stdio::null()),
    )
    .unwrap();
    assert!(o.status.success());
    let pid: i32 = String::from_utf8_lossy(&o.stdout).trim().parse().unwrap();
    let sid = |p: i32| {
        fs::read_to_string(format!("/proc/{p}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit(')')
                    .next()?
                    .split_whitespace()
                    .nth(4)?
                    .parse::<i32>()
                    .ok()
            })
    };
    if let Some(s) = sid(pid) {
        assert_eq!(
            Some(s),
            sid(std::process::id() as i32),
            "not in tick's session"
        );
    }
    wait_until("the orphan in tick's session was not reaped", || {
        !Path::new(&format!("/proc/{pid}")).exists()
    });
}

/// The reaper never takes the exit status of a child someone waits for (managed: jobs, and
/// tick's other children, whatever their session), even while it sweeps non-stop, and with
/// pids freed and reused all the while.
#[cfg(target_os = "linux")]
#[test]
fn reaper_never_steals_a_waited_childs_status() {
    adopt_orphans().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sweeper = {
        let stop = stop.clone();
        thread::spawn(move || {
            let mut n = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                n += supervise::orphans::sweep();
            }
            n
        })
    };
    let jobs: Vec<_> = (0..8)
        .map(|i| {
            thread::spawn(move || {
                let t = test_spec(&format!("steal{i}"), "exit 3");
                for _ in 0..5 {
                    let r = Local::default().run(&bg(), &t.spec, now());
                    assert_eq!((r.status, r.exit_code), (RunStatus::Failed, 3), "{r:?}");
                }
                for _ in 0..5 {
                    let st = supervise::status(Command::new("/bin/sh").arg("-c").arg("exit 5"));
                    assert_eq!(st.unwrap().code(), Some(5));
                    // A child of tick's own that starts a session of its own.
                    let mut cmd = Command::new("/bin/sh");
                    cmd.arg("-c").arg("echo out; exit 6");
                    proc::set_process_group(&mut cmd);
                    let o = supervise::output(&mut cmd).unwrap();
                    assert_eq!((o.status.code(), &o.stdout[..]), (Some(6), &b"out\n"[..]));
                    // Polled, as the file check and sendmail wait.
                    let mut c =
                        supervise::spawn(Command::new("/bin/sh").arg("-c").arg("exit 4")).unwrap();
                    let st = loop {
                        if let Some(st) = c.try_wait().unwrap() {
                            break st;
                        }
                        thread::sleep(Duration::from_millis(1));
                    };
                    assert_eq!(st.code(), Some(4));
                }
            })
        })
        .collect();
    for j in jobs {
        j.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sweeper.join().unwrap();
}

/// Job cgroups, once per test process: root, a writable cgroup v2 hierarchy (a privileged
/// container, or a delegated systemd unit) and a `nobody` account; otherwise the tests skip.
#[cfg(target_os = "linux")]
fn job_cgroups() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if !is_root() || proc::credential_for("nobody").ok().flatten().is_none() {
            return false;
        }
        let msg = crate::cgroup::init(40);
        eprintln!("{msg}");
        msg.starts_with("other users' jobs run in their own cgroup")
    })
}

/// A job that leaves its process group (`setsid`) does not outlive its timeout: the run's
/// cgroup is killed with the group (a process group kill alone misses it, as under cron).
#[cfg(target_os = "linux")]
#[test]
fn a_timeout_kills_what_left_the_process_group() {
    if !job_cgroups() {
        return;
    }
    let mut t = test_spec(
        "escape",
        "setsid sh -c 'sleep 311' </dev/null >/dev/null 2>&1 & echo $!; sleep 311",
    );
    t.spec.user = "nobody".into();
    t.spec.lock_dir = None;
    t.spec.dir = "/".into();
    t.spec.timeout = Duration::from_secs(1);
    let r = Local::default().run(&bg(), &t.spec, now());
    assert_eq!(r.status, RunStatus::TimedOut, "{r:?}");
    let pid: i32 = r.stdout_tail.trim().parse().expect("pid");
    wait_until("the detached process was killed", || process_gone(pid));
}

/// One user's jobs together cannot start more processes than the cap (pids.max on the
/// user's cgroup, or RLIMIT_NPROC without the pids controller), and the timeout still cleans
/// up all of them.
#[cfg(target_os = "linux")]
#[test]
fn one_users_jobs_cannot_exceed_the_process_cap() {
    if !job_cgroups() {
        return;
    }
    let mut t = test_spec(
        "forks",
        "i=0; while [ $i -lt 100 ]; do sleep 312 & i=$((i+1)); done; \
         cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/../pids.current; sleep 312",
    );
    t.spec.user = "nobody".into();
    t.spec.lock_dir = None;
    t.spec.dir = "/".into();
    t.spec.timeout = Duration::from_secs(2);
    let r = Local::default().run(&bg(), &t.spec, now());
    assert_eq!(r.status, RunStatus::TimedOut, "{r:?}");
    assert!(r.stderr_tail.to_lowercase().contains("fork"), "{r:?}");
    // With the pids controller (without it the cap is RLIMIT_NPROC, which has no counter).
    if let Ok(n) = r.stdout_tail.trim().parse::<u64>() {
        assert!(n <= 40, "{n} processes under a cap of 40");
    }
}
