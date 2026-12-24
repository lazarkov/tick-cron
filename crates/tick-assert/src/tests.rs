use super::*;
use jiff::ToSpan;
use std::fs;
use std::path::Path;

fn write_file(path: &Path, size: usize, mtime: Timestamp) {
    fs::write(path, vec![0u8; size]).unwrap();
    let f = fs::File::options().write(true).open(path).unwrap();
    f.set_modified(SystemTime::from(mtime)).unwrap();
}

fn run(status: RunStatus) -> Run {
    Run {
        id: String::new(),
        job_id: String::new(),
        host: String::new(),
        scheduled: None,
        started: Timestamp::UNIX_EPOCH,
        finished: None,
        status,
        exit_code: 0,
        attempt: 0,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    }
}

fn m(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn test_apply() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let now: Timestamp = "2026-12-03T03:00:00Z".parse().unwrap();
    write_file(&d.join("db-old.sql.gz"), 5_000_000, now - 48.hours());
    write_file(&d.join("db-new.sql.gz"), 0, now - 1.hour()); // exit-0 but empty
    write_file(&d.join("good.tar"), 2_000_000, now - 1.hour());
    let p = |s: &str| d.join(s).to_string_lossy().into_owned();
    let glob = p("db-*.sql.gz");

    let mut ok = run(RunStatus::Succeeded);
    ok.stdout_tail = "dump done: OK\n".into();
    let mut exit1 = run(RunStatus::Failed);
    exit1.exit_code = 1;
    exit1.reason = "exit status 1".into();
    let mut timed_out = run(RunStatus::TimedOut);
    timed_out.reason = "timed out".into();
    let mut start_fail = run(RunStatus::Failed);
    start_fail.reason = "start: no such file".into();

    struct Case {
        name: &'static str,
        run: Run,
        expect: BTreeMap<String, String>,
        want_status: RunStatus,
        want_reason: &'static str,
        want_n: usize,
    }
    let c = |name, run: &Run, expect, want_status, want_reason, want_n| Case {
        name,
        run: run.clone(),
        expect,
        want_status,
        want_reason,
        want_n,
    };
    use RunStatus::*;
    let cases = vec![
        c("no assertions", &ok, m(&[]), Succeeded, "", 0),
        c(
            "empty backup fails minsize",
            &ok,
            m(&[("expect.file", &glob), ("expect.minsize", "1MB")]),
            Failed,
            "expect.minsize",
            2,
        ),
        c(
            "newest is fresh",
            &ok,
            m(&[("expect.file", &glob), ("expect.newer", "25h")]),
            Succeeded,
            "",
            2,
        ),
        c(
            "good file all ok",
            &ok,
            m(&[
                ("expect.file", &p("*.tar")),
                ("expect.newer", "2h"),
                ("expect.minsize", "1MiB"),
            ]),
            Succeeded,
            "",
            3,
        ),
        c(
            "stale file",
            &ok,
            m(&[("expect.file", &p("db-old*")), ("expect.newer", "1d")]),
            Failed,
            "expect.newer",
            2,
        ),
        c(
            "missing file",
            &ok,
            m(&[("expect.file", &p("nope-*")), ("expect.minsize", "1")]),
            Failed,
            "no file matches",
            2,
        ),
        c(
            "stdout match quoted",
            &ok,
            m(&[("expect.stdout~", "\"OK\"")]),
            Succeeded,
            "",
            1,
        ),
        c(
            "stdout key with =",
            &ok,
            m(&[("expect.stdout~=", "done: (OK|WARN)")]),
            Succeeded,
            "",
            1,
        ),
        c(
            "stdout mismatch",
            &ok,
            m(&[("expect.stdout~", "SUCCESS")]),
            Failed,
            "does not match",
            1,
        ),
        c(
            "bad regex",
            &ok,
            m(&[("expect.stdout~", "(")]),
            Failed,
            "bad regex",
            1,
        ),
        c(
            "expect.exit makes 1 ok",
            &exit1,
            m(&[("expect.exit", "0,1")]),
            Succeeded,
            "",
            1,
        ),
        c(
            "expect.exit mismatch on 0",
            &ok,
            m(&[("expect.exit", "3")]),
            Failed,
            "expected 3",
            1,
        ),
        c(
            "exit failure keeps reason",
            &exit1,
            m(&[("expect.stdout~", "x")]),
            Failed,
            "exit status 1; assertion failed",
            1,
        ),
        c(
            "newer without file",
            &ok,
            m(&[("expect.newer", "1h")]),
            Failed,
            "needs expect.file",
            1,
        ),
        c(
            "timed out untouched",
            &timed_out,
            m(&[("expect.exit", "0")]),
            TimedOut,
            "timed out",
            0,
        ),
        c(
            "start failure untouched",
            &start_fail,
            m(&[("expect.exit", "0")]),
            Failed,
            "start:",
            0,
        ),
        c(
            "unknown key ignored",
            &ok,
            m(&[("expect.colour", "blue"), ("name", "x")]),
            Succeeded,
            "",
            0,
        ),
    ];
    for tc in cases {
        let mut r = tc.run.clone();
        apply(&mut r, &tc.expect, now);
        assert_eq!(
            r.status, tc.want_status,
            "{}: reason {:?}",
            tc.name, r.reason
        );
        assert!(
            r.reason.contains(tc.want_reason),
            "{}: reason {:?} lacks {:?}",
            tc.name,
            r.reason,
            tc.want_reason
        );
        if tc.want_reason.is_empty() {
            assert!(
                r.reason.is_empty(),
                "{}: unexpected reason {:?}",
                tc.name,
                r.reason
            );
        }
        assert_eq!(
            r.assertions.len(),
            tc.want_n,
            "{}: {:?}",
            tc.name,
            r.assertions
        );
    }
}

#[test]
fn test_evaluate_picks_newest_match() {
    let dir = tempfile::tempdir().unwrap();
    let now = Timestamp::now();
    write_file(&dir.path().join("a.log"), 10, now - 3.hours());
    write_file(&dir.path().join("b.log"), 20, now - 1.minute());
    let pattern = dir.path().join("*.log").to_string_lossy().into_owned();
    let res = evaluate(
        &m(&[("expect.file", &pattern)]),
        &run(RunStatus::Succeeded),
        now,
    );
    assert_eq!(res.len(), 1);
    assert!(res[0].ok && res[0].detail.contains("b.log"), "{res:?}");
}

#[test]
fn test_parse_size() {
    for (input, want) in [
        ("100", 100),
        ("1B", 1),
        ("1k", 1024),
        ("1KB", 1000),
        ("1KiB", 1024),
        ("1MB", 1_000_000),
        ("1M", 1 << 20),
        ("2mib", 2 << 20),
        ("1.5GB", 1_500_000_000),
        ("1 MB", 1_000_000),
    ] {
        assert_eq!(parse_size(input), Ok(want), "{input}");
    }
    for bad in ["", "MB", "1XB", "-1", "1.2.3"] {
        assert!(parse_size(bad).is_err(), "{bad} parsed");
    }
}

#[test]
fn test_parse_duration() {
    for (input, want) in [
        ("25h", 25 * 3600),
        ("90m", 90 * 60),
        ("2d", 48 * 3600),
        ("1d12h", 36 * 3600),
        ("30s", 30),
        ("2d-1h", 47 * 3600),
    ] {
        assert_eq!(
            parse_duration(input),
            Ok(Duration::from_secs(want)),
            "{input}"
        );
    }
    for bad in [
        "",
        "d",
        "xd",
        "5x",
        "-1h",
        "-1d",
        "1d-25h",
        "99999999999d1h",
    ] {
        assert!(parse_duration(bad).is_err(), "{bad} parsed");
    }
}

#[test]
fn test_validate() {
    let w = validate(&m(&[
        ("expect.newer", "soon"),
        ("expect.minsize", "1MB"),
        ("expect.colour", "x"),
        ("expect.stdout~", "ok"),
    ]));
    let joined = w.join("\n");
    for want in [
        "unknown assertion",
        "expect.newer=\"soon\"",
        "needs expect.file",
    ] {
        assert!(
            joined.contains(want),
            "warnings {joined:?} missing {want:?}"
        );
    }
    let w = validate(&m(&[("expect.file", "/x/*"), ("expect.minsize", "1MB")]));
    assert!(w.is_empty(), "unexpected warnings {w:?}");
    let w = validate(&m(&[
        ("expect.file", "[x"),
        ("expect.exit", "0,300"),
        ("expect.stdout", "("),
    ]));
    assert_eq!(w.len(), 3, "{w:?}");
}

#[test]
fn keys_and_bad_values_report_details() {
    assert_eq!(
        keys(),
        vec![KEY_EXIT, KEY_FILE, KEY_NEWER, KEY_MIN_SIZE, KEY_STDOUT]
    );
    let res = evaluate(
        &m(&[
            ("expect.exit", "x"),
            ("expect.file", "[bad"),
            ("expect.newer", "soon"),
            ("expect.minsize", "big"),
        ]),
        &run(RunStatus::Succeeded),
        Timestamp::now(),
    );
    let details: Vec<&str> = res.iter().map(|a| a.detail.as_str()).collect();
    assert!(
        details[0].starts_with("bad value: exit code \"x\""),
        "{details:?}"
    );
    assert!(details[1].starts_with("bad glob \"[bad\""), "{details:?}");
    assert!(
        details[2].starts_with("bad value: bad duration"),
        "{details:?}"
    );
    assert!(details[3].starts_with("bad value: bad size"), "{details:?}");
    // No file at all: newer/minsize point at the missing file.
    let res = evaluate(
        &m(&[
            ("expect.file", "/nonexistent-tick/*"),
            ("expect.newer", "1h"),
        ]),
        &run(RunStatus::Succeeded),
        Timestamp::now(),
    );
    assert!(
        res[1]
            .detail
            .starts_with("no file to check: no file matches"),
        "{res:?}"
    );
    assert_eq!(parse_go_int("+7"), Some(7));
    assert_eq!(parse_go_int("7x"), None);
    assert_eq!(parse_go_int("-"), None);
}

#[test]
fn round_age_uses_minutes_beyond_one() {
    assert_eq!(round_age(90 * go::SECOND + 1), 2 * go::MINUTE);
    assert_eq!(
        round_age(30 * go::SECOND + 400 * go::MILLISECOND),
        30 * go::SECOND
    );
}

// Port of FuzzParseSize: neither parser panics on arbitrary input.
proptest::proptest! {
    #[test]
    fn fuzz_parse_size(s in proptest::prelude::any::<String>()) {
        let _ = parse_size(&s);
        let _ = parse_duration(&s);
    }

    #[test]
    fn fuzz_parse_size_seeded(s in "[0-9.]{0,24}(d|h|m|s|ms|us|ns|MB|KiB|GiB|TB|k|x)?[0-9]{0,3}[hms]?") {
        let _ = parse_size(&s);
        let _ = parse_duration(&s);
        let _ = go::parse_nanos(&s);
    }
}

#[test]
fn file_patterns_cannot_walk_the_filesystem() {
    assert!(newest_match("/**/*").err().unwrap().contains("recursive"));
    let d = tempfile::tempdir().unwrap();
    for i in 0..(MAX_MATCHES + 1) {
        std::fs::write(d.path().join(format!("f{i}")), "").unwrap();
    }
    let e = newest_match(&format!("{}/*", d.path().display()))
        .err()
        .unwrap();
    assert!(e.contains("more than"), "{e}");
    std::fs::write(d.path().join("one.sql"), "x").unwrap();
    assert!(newest_match(&format!("{}/*.sql", d.path().display())).is_ok());
}

#[test]
fn match_replies_round_trip() {
    let a = Artifact {
        path: "/srv/back ups/a\nb.tar".to_string(),
        size: 42,
        modified: Timestamp::new(1_700_000_000, 123_456_789).unwrap(),
    };
    assert_eq!(decode_match(&encode_match(&Ok(a.clone()))), Ok(a));
    let e = Err("no file matches /x/*\nsecond line".to_string());
    assert_eq!(decode_match(&encode_match(&e)), e);
    for bad in [
        &b""[..],
        b"ok 1 2\n/x",
        b"ok a 1 2\n/x",
        b"nope\n",
        b"ok 1 2 3",
    ] {
        assert_eq!(
            decode_match(bad),
            Err("malformed reply from the file check".to_string()),
            "{bad:?}"
        );
    }
}

#[test]
fn apply_with_uses_the_given_search() {
    let mut r = run(RunStatus::Succeeded);
    let expect = m(&[(KEY_FILE, "/only/as/user/*")]);
    let seen = std::sync::Mutex::new(Vec::new());
    apply_with(&mut r, &expect, Timestamp::UNIX_EPOCH, &|p| {
        seen.lock().unwrap().push(p.to_string());
        Err("permission denied".to_string())
    });
    assert_eq!(*seen.lock().unwrap(), ["/only/as/user/*"]);
    assert_eq!(r.status, RunStatus::Failed);
    assert_eq!(r.reason, "assertion failed: expect.file: permission denied");
}

/// A user's `expect.stdout~` costs the root daemon one small, size-limited compile, not one
/// 10 MiB compile per run.
#[test]
fn costly_patterns_are_refused_and_compiled_once() {
    let bomb = "(abcdefghij){100}{100}{90}";
    let t = std::time::Instant::now();
    let e = stdout_regex(bomb).unwrap_err();
    assert!(e.contains("size limit"), "{e}");
    for _ in 0..1000 {
        assert!(stdout_regex(bomb).is_err());
    }
    assert!(
        t.elapsed() < std::time::Duration::from_secs(1),
        "{:?}",
        t.elapsed()
    );
    let mut m = BTreeMap::new();
    m.insert("expect.stdout~".to_string(), bomb.to_string());
    assert!(
        validate(&m).iter().any(|w| w.contains("size limit")),
        "{:?}",
        validate(&m)
    );
    assert!(stdout_regex(&"a".repeat(MAX_REGEX_LEN + 1)).is_err());
    let ok = stdout_regex("^backup (ok|done)$").unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &ok,
        &stdout_regex("^backup (ok|done)$").unwrap()
    ));
}
