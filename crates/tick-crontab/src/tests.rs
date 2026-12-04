//! Port of internal/crontab/crontab_test.go.

use std::collections::BTreeMap;
use std::path::PathBuf;

use jiff::tz::TimeZone;

use super::*;

pub(crate) fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/crontab")
        .join(name)
}

fn parse_fixture(name: &str, kind: Kind) -> File {
    let path = fixture_path(name);
    let fh = std::fs::File::open(&path).unwrap();
    let f = parse(fh, &path.to_string_lossy(), kind);
    assert!(f.read_error.is_none());
    f
}

fn parse_string(s: &str, kind: Kind) -> File {
    parse_str(s, "test", kind)
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[track_caller]
fn check_diags(got: &[Diagnostic], want: &[(usize, Severity, &str)]) {
    let shown: Vec<String> = got.iter().map(ToString::to_string).collect();
    assert_eq!(
        got.len(),
        want.len(),
        "got {} diagnostics, want {}:\n{}",
        got.len(),
        want.len(),
        shown.join("\n")
    );
    for (d, &(line, sev, sub)) in got.iter().zip(want) {
        assert!(
            d.line == line && d.severity == sev && d.message.contains(sub),
            "diag {d}, want line {line} {sev} containing {sub:?}"
        );
    }
}

#[test]
fn test_user_fixture() {
    let f = parse_fixture("user.crontab", Kind::User);
    check_diags(&f.diagnostics, &[(17, Severity::Warning, "unescaped %")]);
    let want_env = map(&[
        ("SHELL", "/bin/bash"),
        ("MAILTO", "ops@example.com"),
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ("CRON_TZ", "Europe/Berlin"),
    ]);
    assert_eq!(f.env, want_env);
    assert_eq!(f.entries.len(), 6);
    let backup = &f.entries[0];
    assert!(
        backup.line == 9
            && backup.schedule == "0 2 * * *"
            && backup.command == "/usr/local/bin/backup.sh"
            && backup.timezone.is_empty(),
        "backup entry = {backup:?}"
    );
    let want_ann = map(&[
        ("name", "nightly-db"),
        ("retries", "3"),
        ("backoff", "30s"),
        ("timeout", "2h"),
        ("lock", "true"),
        ("expect.file", "/backups/db-*.sql.gz"),
        ("expect.newer", "25h"),
        ("expect.minsize", "1MB"),
        ("expect.stdout~", "backup OK"),
        ("alert", "slack:#ops"),
        ("late", "15m"),
    ]);
    assert_eq!(backup.annotations.as_ref(), Some(&want_ann));
    assert!(
        backup.env.len() == 3 && !backup.env.contains_key("CRON_TZ"),
        "backup env = {:?}",
        backup.env
    );
    assert_eq!(
        f.entries[1].annotations, None,
        "annotations leaked to the following entry"
    );
    let r = &f.entries[2];
    assert!(
        r.reboot && r.schedule == "@reboot" && r.command == "/home/app/start.sh",
        "reboot entry = {r:?}"
    );
    let d = &f.entries[3];
    assert!(
        d.schedule == "@daily" && d.command == "find /tmp -mtime +7 -delete",
        "daily entry = {d:?}"
    );
    let rep = &f.entries[4];
    assert!(
        rep.timezone == "Europe/Berlin"
            && rep.stdin.is_empty()
            && rep.command == r#"echo "report for $(date +%Y-%m-%d)" | mail -s report boss"#,
        "report entry = {rep:?}"
    );
    let mail = &f.entries[5];
    assert_eq!(mail.command, r#"mail -s "monthly" boss"#);
    assert_eq!(mail.stdin, "Hello,\n\nThis is the monthly mail.\n");
    for e in &f.entries {
        match e.expr(&TimeZone::UTC) {
            Err(err) if !e.reboot => panic!("line {}: expr: {err}", e.line),
            _ => {}
        }
    }
    assert_eq!(
        rep.location().unwrap().unwrap().iana_name(),
        Some("Europe/Berlin")
    );
    assert_eq!(backup.location().unwrap(), None);
    assert_eq!(
        rep.expr(&TimeZone::UTC).unwrap().location().iana_name(),
        Some("Europe/Berlin")
    );
    assert!(r.expr(&TimeZone::UTC).unwrap_err().is_reboot());
}

#[test]
fn test_system_fixture() {
    let f = parse_fixture("system.crontab", Kind::System);
    check_diags(&f.diagnostics, &[]);
    assert_eq!(f.entries.len(), 5);
    let e = &f.entries[0];
    assert!(
        e.line == 6
            && e.schedule == "17 * * * *"
            && e.user == "root"
            && e.command == "cd / && run-parts --report /etc/cron.hourly",
        "first entry = {e:?}"
    );
    let r = &f.entries[4];
    assert!(
        r.user == "www-data" && r.reboot && r.command == "/usr/local/bin/warm-cache",
        "reboot entry = {r:?}"
    );
}

#[test]
fn test_system_fixture_as_user_warns() {
    let f = parse_fixture("system.crontab", Kind::User);
    let n = f
        .diagnostics
        .iter()
        .filter(|d| d.message.contains("system crontab"))
        .count();
    assert_eq!(
        n, 4,
        "the four root lines; www-data is not flagged: {:?}",
        f.diagnostics
    );
}

#[test]
fn test_invalid_fixture() {
    let f = parse_fixture("invalid.crontab", Kind::User);
    check_diags(
        &f.diagnostics,
        &[
            (
                2,
                Severity::Error,
                "minute field \"61\": value 61 out of range 0-59",
            ),
            (3, Severity::Error, "range 18-06 is reversed"),
            (
                4,
                Severity::Error,
                "field 5 \"/bin/too-few-fields\" looks like the start of the command",
            ),
            (5, Severity::Error, "not a job or environment line"),
            (6, Severity::Error, "unknown keyword \"@every5m\""),
            (7, Severity::Error, "missing command"),
            (
                9,
                Severity::Warning,
                "TZ=Not/AZone is not an IANA zone name",
            ),
            (10, Severity::Warning, "expected key=value, got \"colour\""),
            (10, Severity::Warning, "unknown key \"retires\""),
        ],
    );
    assert_eq!(f.entries.len(), 1);
    let e = &f.entries[0];
    assert!(
        e.line == 11
            && e.annotations == Some(map(&[("name", "orphan"), ("retires", "3")]))
            && e.timezone.is_empty()
            && e.env.get("TZ").map(String::as_str) == Some("Not/AZone"),
        "entry = {e:?}"
    );
    assert!(f.has_errors());
    assert!(has_errors(&f.diagnostics));
}

#[test]
fn test_no_trailing_newline() {
    let f = parse_fixture("no-newline.crontab", Kind::User);
    check_diags(
        &f.diagnostics,
        &[(2, Severity::Warning, "missing newline at end of file")],
    );
    assert!(
        f.entries.len() == 2 && f.entries[1].command == "/bin/last-line-no-newline",
        "entries = {:?}",
        f.entries
    );
    // A trailing comment without newline is harmless.
    let f = parse_string("* * * * * x\n# end", Kind::User);
    check_diags(&f.diagnostics, &[]);
}

#[test]
fn test_seconds_fixture() {
    let f = parse_fixture("seconds.crontab", Kind::User);
    check_diags(
        &f.diagnostics,
        &[
            (2, Severity::Warning, "6-field schedule"),
            (3, Severity::Warning, "6-field schedule"),
            (4, Severity::Warning, "6-field schedule"),
            (4, Severity::Warning, "command starts with \"root\""),
        ],
    );
    let want = ["*/10 * * * * *", "0 0 12 * * ?", "0 30 2 * * *"];
    assert_eq!(f.entries.len(), 3);
    for (e, w) in f.entries.iter().zip(want) {
        assert!(e.seconds && e.schedule == w, "entry = {e:?}");
    }
    // As a system crontab the third line's 6th token is a field and "root" the user.
    let f = parse_fixture("seconds.crontab", Kind::System);
    check_diags(
        &f.diagnostics,
        &[
            (2, Severity::Error, "invalid user \"*\""),
            (3, Severity::Error, "invalid user \"?\""),
            (4, Severity::Warning, "6-field schedule"),
        ],
    );
    assert!(
        f.entries.len() == 1
            && f.entries[0].user == "root"
            && f.entries[0].command == "/usr/bin/looks-like-system",
        "system entries = {:?}",
        f.entries
    );
}

type Check = fn(&File);

#[test]
fn test_lines() {
    let cases: &[(&str, &str, Kind, Check)] = &[
        (
            "leading blanks and tabs",
            "  \t*/5\t*  * * *\techo hi  \n",
            Kind::User,
            |f| {
                assert!(
                    f.entries[0].schedule == "*/5 * * * *" && f.entries[0].command == "echo hi  ",
                    "{:?}",
                    f.entries[0]
                );
            },
        ),
        ("no-log prefix", "-*/5 * * * * echo\n", Kind::User, |f| {
            assert!(
                f.entries[0].no_log && f.entries[0].schedule == "*/5 * * * *",
                "{:?}",
                f.entries[0]
            );
        }),
        ("CRLF", "A=1\r\n* * * * * x\r\n", Kind::User, |f| {
            check_diags(&f.diagnostics, &[(1, Severity::Warning, "CRLF")]);
            assert!(
                f.entries[0].command == "x" && f.env["A"] == "1",
                "{:?} {:?}",
                f.entries[0],
                f.env
            );
        }),
        (
            "env applies to later entries only",
            "* * * * * a\nX=1\n* * * * * b\nX=2\n",
            Kind::User,
            |f| {
                assert!(
                    !f.entries[0].env.contains_key("X")
                        && f.entries[1].env["X"] == "1"
                        && f.env["X"] == "2"
                );
            },
        ),
        (
            "CRON_TZ wins over TZ and can be reset",
            "TZ=Asia/Tokyo\n* * * * * a\nCRON_TZ=UTC\n* * * * * b\nCRON_TZ=\n* * * * * c\n",
            Kind::User,
            |f| {
                let got: Vec<&str> = f.entries.iter().map(|e| e.timezone.as_str()).collect();
                assert_eq!(got, ["Asia/Tokyo", "UTC", "Asia/Tokyo"]);
            },
        ),
        (
            "bad CRON_TZ is an error",
            "CRON_TZ=Mars/Olympus\n",
            Kind::User,
            |f| {
                check_diags(&f.diagnostics, &[(1, Severity::Error, "unknown time zone")]);
            },
        ),
        (
            "dollar in env warns",
            "PATH=$PATH:/opt/bin\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[(1, Severity::Warning, "does not expand variables")],
                );
                assert_eq!(f.env["PATH"], "$PATH:/opt/bin");
            },
        ),
        (
            "annotation survives blanks, comments and env",
            "# tick: name=a\n\n# plain\nX=1\n# tick: timeout=5m\n@hourly x\n",
            Kind::User,
            |f| {
                check_diags(&f.diagnostics, &[]);
                assert_eq!(
                    f.entries[0].annotations,
                    Some(map(&[("name", "a"), ("timeout", "5m")]))
                );
            },
        ),
        (
            "orphan annotation warns",
            "* * * * * x\n# tick: name=late\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[(2, Severity::Warning, "not followed by a job line")],
                );
            },
        ),
        (
            "invalid line consumes annotation",
            "# tick: name=a\n99 * * * * x\n* * * * * y\n",
            Kind::User,
            |f| {
                check_diags(&f.diagnostics, &[(2, Severity::Error, "out of range")]);
                assert_eq!(f.entries[0].annotations, None);
            },
        ),
        (
            "duplicate annotation key",
            "#tick: name=a name=b\n* * * * * x\n",
            Kind::User,
            |f| {
                check_diags(&f.diagnostics, &[(1, Severity::Warning, "duplicate key")]);
                assert_eq!(f.entries[0].annotations.as_ref().unwrap()["name"], "b");
            },
        ),
        ("system missing user", "* * * * *\n", Kind::System, |f| {
            check_diags(
                &f.diagnostics,
                &[(1, Severity::Error, "missing user and command")],
            );
        }),
        (
            "system missing command",
            "* * * * * root\n",
            Kind::System,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[(1, Severity::Error, "missing command after user \"root\"")],
                );
            },
        ),
        (
            "prose",
            "Run crontab -e to edit.\n1）脚本\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[
                        (1, Severity::Error, "not a job"),
                        (2, Severity::Error, "not a job"),
                    ],
                );
            },
        ),
        ("too few fields", "*/5 * *\n", Kind::User, |f| {
            check_diags(
                &f.diagnostics,
                &[(1, Severity::Error, "incomplete schedule")],
            );
        }),
        ("empty input", "", Kind::User, |f| {
            assert!(f.diagnostics.is_empty() && f.entries.is_empty() && f.env.is_empty());
        }),
        // Beyond the Go table.
        ("percent at start", "* * * * * %stdin\n", Kind::User, |f| {
            check_diags(
                &f.diagnostics,
                &[(1, Severity::Error, "the command starts with an unescaped %")],
            );
        }),
        (
            "invalid keyword",
            "@weekly2 x\n@Daily y\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[
                        (
                            1,
                            Severity::Error,
                            "invalid schedule: unknown keyword \"@weekly2\"",
                        ),
                        (2, Severity::Error, "keywords are lowercase"),
                    ],
                );
            },
        ),
        ("dash without schedule", "-x\n-\n", Kind::User, |f| {
            check_diags(
                &f.diagnostics,
                &[
                    (1, Severity::Error, "not a job"),
                    (2, Severity::Error, "not a job"),
                ],
            );
        }),
        (
            "6th token not a field",
            "* * * * * x y\n",
            Kind::User,
            |f| {
                check_diags(&f.diagnostics, &[]);
                assert!(!f.entries[0].seconds && f.entries[0].command == "x y");
            },
        ),
        (
            "6 fields without command",
            "*/10 * * * * *\n",
            Kind::User,
            |f| {
                check_diags(&f.diagnostics, &[]);
                assert!(!f.entries[0].seconds && f.entries[0].command == "*");
            },
        ),
        ("invalid user", "* * * * * a=b cmd\n", Kind::System, |f| {
            check_diags(
                &f.diagnostics,
                &[(1, Severity::Error, "invalid user \"a=b\"")],
            );
        }),
        (
            "quoted env name and value",
            "\"A B\" = 'x y'\n'C'=\"\"\n",
            Kind::User,
            |f| {
                assert_eq!(f.env, map(&[("A B", "x y"), ("C", "")]));
            },
        ),
        (
            "bad TZ is cleared but CRON_TZ= and TZ= are fine",
            "TZ=JST-9\n* * * * * a\nTZ=\nCRON_TZ=\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[(1, Severity::Warning, "TZ=JST-9 is not an IANA zone name")],
                );
                assert_eq!(f.entries[0].timezone, "");
                assert_eq!(f.entries[0].env["TZ"], "JST-9");
            },
        ),
        (
            "CRON_TZ with dollar does not warn",
            "CRON_TZ=$X\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[(1, Severity::Error, "CRON_TZ=$X: unknown time zone")],
                );
            },
        ),
        (
            "annotation without pairs",
            "# tick:\n# tick: =x\n* * * * * a\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[(2, Severity::Warning, "missing key before \"=\"")],
                );
                assert_eq!(f.entries[0].annotations, None);
            },
        ),
        ("CRLF warns once", "A=1\r\nB=2\r\n", Kind::User, |f| {
            check_diags(&f.diagnostics, &[(1, Severity::Warning, "CRLF")]);
        }),
        (
            "non-ASCII command",
            "* * * * * caf\u{e9} \u{1}\n",
            Kind::User,
            |f| {
                assert_eq!(f.entries[0].command, "caf\u{e9} \u{1}");
            },
        ),
        (
            "five fields with path",
            "0 1 * * ./run.sh\n",
            Kind::User,
            |f| {
                check_diags(
                    &f.diagnostics,
                    &[(
                        1,
                        Severity::Error,
                        "field 5 \"./run.sh\" looks like the start of the command",
                    )],
                );
            },
        ),
    ];
    for (name, input, kind, check) in cases {
        let f = parse_string(input, *kind);
        eprintln!("case {name:?}");
        check(&f);
    }
}

#[test]
fn invalid_utf8_is_replaced() {
    let f = parse(
        &b"* * * * * caf\xe9\n# tick: k\xff=1\n@daily x\n"[..],
        "x",
        Kind::User,
    );
    assert_eq!(f.entries[0].command, "caf\u{fffd}");
    check_diags(
        &f.diagnostics,
        &[(2, Severity::Warning, "unknown key \"k\u{fffd}\"")],
    );
}

#[test]
fn read_errors_are_kept() {
    struct Failing(bool);
    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 {
                return Err(std::io::Error::other("boom"));
            }
            self.0 = true;
            let data = b"* * * * * a\n* * * * * b";
            buf[..data.len()].copy_from_slice(data);
            Ok(data.len())
        }
    }
    let f = parse(Failing(false), "x", Kind::User);
    assert_eq!(f.entries.len(), 2);
    assert_eq!(f.read_error.unwrap().to_string(), "boom");
}

#[test]
fn test_parse_env() {
    let cases: &[(&str, Option<(&str, &str)>)] = &[
        ("A=b", Some(("A", "b"))),
        ("A = b ", Some(("A", "b"))),
        ("A=", Some(("A", ""))),
        (r#"A="b c""#, Some(("A", "b c"))),
        ("A='b c'", Some(("A", "b c"))),
        (r#"A="b c"#, Some(("A", r#""b c"#))),
        (r#"A="x"y""#, Some(("A", r#"x"y"#))),
        (r#""A B"=c"#, Some(("A B", "c"))),
        (
            "MAILTO=a@b.c # comment",
            Some(("MAILTO", "a@b.c # comment")),
        ),
        ("* * * * * A=b cmd", None),
        ("0 * * * * x", None),
        ("@daily X=1 cmd", None),
        ("=x", None),
        ("novalue", None),
        // Beyond the Go table.
        ("\"unterminated=x", None),
        ("\"\"=x", None),
        ("A=\"é\"", Some(("A", "é"))),
        ("A=é\"", Some(("A", "é\""))),
    ];
    for (input, want) in cases {
        assert_eq!(parse_env(input), *want, "parse_env({input:?})");
    }
}

#[test]
fn test_split_percent() {
    let cases = [
        ("echo hi", "echo hi", "", false),
        (r"date +\%Y", "date +%Y", "", false),
        ("cat%line1%line2", "cat", "line1\nline2", true),
        ("cat%", "cat", "", true),
        (r"cat%a\%b%c", "cat", "a%b\nc", true),
        (r"echo \\%x", r"echo \\", "x", true), // the first backslash escapes the second, so % is live
        (r"echo \x", r"echo \x", "", false),
        (r"cat%a\b", "cat", r"a\b", true),
        (r"cat%a\", "cat", r"a\", true),
        (r"cat%a\\%b", "cat", r"a\%b", true), // cronie: the second backslash re-arms the escape
    ];
    for (input, cmd, stdin, has) in cases {
        assert_eq!(
            split_percent(input),
            (cmd.to_string(), stdin.to_string(), has),
            "split_percent({input:?})"
        );
    }
}

#[test]
fn test_parse_annotation() {
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], usize);
    let cases: &[Case] = &[
        (" name=a retries=3", &[("name", "a"), ("retries", "3")], 0),
        (
            r#" expect.stdout~="OK done" alert=slack:#ops"#,
            &[("expect.stdout~", "OK done"), ("alert", "slack:#ops")],
            0,
        ),
        (
            r#" msg="say \"hi\" \\o/""#,
            &[("msg", r#"say "hi" \o/"#)],
            0,
        ),
        (" a='x y'", &[("a", "x y")], 0),
        (r#" a="open"#, &[("a", "open")], 1),
        (" bare a=1 =2", &[("a", "1")], 2),
        (" k=", &[("k", "")], 0),
        ("", &[], 0),
        // Beyond the Go table.
        (r#" a='it\'s'"#, &[("a", r"it\")], 1),
        (r#" a="x\ny""#, &[("a", r"x\ny")], 0),
    ];
    for (input, pairs, problems) in cases {
        let (got, probs) = parse_annotation(input);
        let want: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(got, want, "parse_annotation({input:?})");
        assert_eq!(
            probs.len(),
            *problems,
            "parse_annotation({input:?}) problems {probs:?}"
        );
    }
}

#[test]
fn test_kind_for_path() {
    let cases = [
        ("/etc/crontab", Kind::System),
        ("/etc/cron.d/backup", Kind::System),
        ("/etc/cron.d/../crontab", Kind::System),
        ("/var/spool/cron/crontabs/alice", Kind::User),
        ("crontab", Kind::User),
        ("/etc/cron.d", Kind::User),
        ("/etc/cron.daily/x", Kind::User),
        // Beyond the Go table.
        ("//etc/./cron.d//x", Kind::System),
        ("/../etc/crontab", Kind::System),
        ("", Kind::User),
        ("../x/../../etc/crontab", Kind::User),
        ("/", Kind::User),
    ];
    for (p, want) in cases {
        assert_eq!(kind_for_path(p), want, "kind_for_path({p:?})");
    }
    assert_eq!(clean("a/../.."), "..");
    assert_eq!(clean("./"), ".");
    assert_eq!(clean("/a/b/../c/."), "/a/c");
    assert_eq!(Kind::System.to_string(), "system");
    assert_eq!(Kind::default().to_string(), "user");
}

#[test]
fn display_and_errors() {
    let d = Diagnostic {
        line: 3,
        severity: Severity::Error,
        message: "boom".into(),
    };
    assert_eq!(d.to_string(), "line 3: error: boom");
    assert_eq!(Severity::Warning.to_string(), "warning");
    let e = Entry {
        schedule: "* * * * *".into(),
        timezone: "Mars/Olympus".into(),
        ..Entry::default()
    };
    let err = e.expr(&TimeZone::UTC).unwrap_err();
    assert_eq!(err.to_string(), "unknown time zone Mars/Olympus");
    assert!(!err.is_reboot());
    let e = Entry {
        schedule: "61 * * * *".into(),
        ..Entry::default()
    };
    let err: Box<dyn std::error::Error> = Box::new(e.expr(&TimeZone::UTC).unwrap_err());
    assert_eq!(
        err.to_string(),
        "cronexpr: minute field \"61\": value 61 out of range 0-59"
    );
}

#[test]
fn known_keys_sorted_and_lookup() {
    assert!(
        KNOWN_ANNOTATION_KEYS.windows(2).all(|w| w[0] < w[1]),
        "KNOWN_ANNOTATION_KEYS must be sorted"
    );
    assert!(is_known_annotation_key("expect.stdout~=") && !is_known_annotation_key("grace"));
}

#[test]
fn token_helpers() {
    assert_eq!(token("  a\tb"), ("a", "\tb"));
    assert_eq!(token(" \t "), ("", ""));
    assert_eq!(count_tokens("a b c", 2), 2);
    assert_eq!(count_tokens(" ", 2), 0);
}
