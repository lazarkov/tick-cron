//! Port of cmd/tick/cmd_core_test.go, plus flag-parsing and error-path cases.

use super::*;
use crate::tests::fixture_path;

fn fixture(name: &str) -> String {
    fixture_path(name).to_string_lossy().into_owned()
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn run_validate(args: &[String], stdin: &str) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = validate_main(args, &mut out, &mut err, &mut stdin.as_bytes());
    (
        exit,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn fixed_now() -> Timestamp {
    "2026-12-03T10:00:00Z".parse().unwrap()
}

fn run_next(args: &[String]) -> (i32, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = next_main(args, &mut out, &mut err, fixed_now());
    (
        exit,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn test_validate() {
    struct Case {
        name: &'static str,
        args: Vec<String>,
        stdin: &'static str,
        exit: i32,
        stdout: &'static [&'static str], // substrings, in order
        no_stdout: bool,
    }
    let cases = [
        Case {
            name: "clean user file",
            args: vec![fixture("system.crontab"), "--system".into()],
            stdin: "",
            exit: 0,
            stdout: &[],
            no_stdout: true,
        },
        Case {
            name: "warnings only",
            args: vec![fixture("user.crontab")],
            stdin: "",
            exit: 0,
            stdout: &["user.crontab:17: warning: unescaped %"],
            no_stdout: false,
        },
        Case {
            name: "errors exit 1",
            args: vec![fixture("invalid.crontab")],
            stdin: "",
            exit: 1,
            stdout: &[
                "invalid.crontab:2: error: invalid schedule: minute field",
                "invalid.crontab:5: error: not a job or environment line",
                "invalid.crontab:10: warning: tick annotation: unknown key \"retires\"",
            ],
            no_stdout: false,
        },
        Case {
            name: "missing newline",
            args: vec!["-q".into(), fixture("no-newline.crontab")],
            stdin: "",
            exit: 0,
            stdout: &["no-newline.crontab:2: warning: missing newline"],
            no_stdout: false,
        },
        Case {
            name: "stdin",
            args: vec![],
            stdin: "0 0 * * * root /x\n",
            exit: 0,
            stdout: &["<stdin>:1: warning: command starts with \"root\""],
            no_stdout: false,
        },
        Case {
            name: "stdin system",
            args: strings(&["--system", "-"]),
            stdin: "0 0 * * * root /x\n",
            exit: 0,
            stdout: &[],
            no_stdout: true,
        },
        Case {
            name: "missing file",
            args: strings(&["/nonexistent/crontab"]),
            stdin: "",
            exit: 1,
            stdout: &[],
            no_stdout: true,
        },
        Case {
            name: "conflicting flags",
            args: strings(&["--system", "--user"]),
            stdin: "",
            exit: 2,
            stdout: &[],
            no_stdout: true,
        },
        Case {
            name: "bad flag",
            args: strings(&["--nope"]),
            stdin: "",
            exit: 2,
            stdout: &[],
            no_stdout: true,
        },
    ];
    for tc in cases {
        let (exit, out, err) = run_validate(&tc.args, tc.stdin);
        assert_eq!(exit, tc.exit, "{}: stdout:\n{out}\nstderr:\n{err}", tc.name);
        if tc.no_stdout {
            assert!(out.is_empty(), "{}: unexpected stdout:\n{out}", tc.name);
        }
        let mut rest = out.as_str();
        for want in tc.stdout {
            let i = rest.find(want).unwrap_or_else(|| {
                panic!(
                    "{}: stdout missing {want:?} (in order); got:\n{out}",
                    tc.name
                )
            });
            rest = &rest[i + want.len()..];
        }
    }
}

#[test]
fn validate_exact_output() {
    let (exit, out, err) = run_validate(&[], "0 0 * * * root /x\n# tick: a=1\n");
    assert_eq!(exit, 0);
    assert_eq!(
        out,
        "<stdin>:1: warning: command starts with \"root\": is this a system crontab line (user column)? Use --system for /etc/crontab-style files\n\
         <stdin>:2: warning: tick annotation: unknown key \"a\" (kept)\n\
         <stdin>:2: warning: tick annotation is not followed by a job line\n"
    );
    assert_eq!(
        err,
        "<stdin>: user crontab, 1 entry, 0 errors, 3 warnings\n"
    );
    let (exit, _, err) = run_validate(&strings(&["/nonexistent/crontab"]), "");
    assert_eq!(exit, 1);
    assert_eq!(
        err,
        "tick validate: open /nonexistent/crontab: no such file or directory\n"
    );
    let (exit, _, err) = run_validate(&strings(&["--system", "--user"]), "");
    assert_eq!(
        (exit, err.as_str()),
        (
            2,
            "tick validate: --system and --user are mutually exclusive\n"
        )
    );
    let (_, _, err) = run_validate(
        &strings(&["--user", "-q=false", "-", "--", "-"]),
        "* * * * * a\n* * * * * b\n",
    );
    assert_eq!(
        err,
        "<stdin>: user crontab, 2 entries, 0 errors, 0 warnings\n<stdin>: user crontab, 0 entries, 0 errors, 0 warnings\n"
    );
}

#[test]
fn validate_usage() {
    let want_usage = "usage: tick validate [--system|--user] [-q] [file…]\n\n\
        Parses crontab files (\"-\" or no file: stdin) and prints file:line: severity: message.\n\
        /etc/crontab and /etc/cron.d/* are read in system format automatically. Exits 1 on any error.\n\nflags:\n  \
        -q\tno per-file summary\n  \
        -system\n    \tsystem crontab format (user column after the schedule)\n  \
        -user\n    \tuser crontab format, even for /etc/crontab and /etc/cron.d/* paths\n";
    let (exit, out, err) = run_validate(&strings(&["-h"]), "");
    assert_eq!((exit, out.as_str(), err.as_str()), (2, "", want_usage));
    let (exit, _, err) = run_validate(&strings(&["--nope"]), "");
    assert_eq!(
        (exit, err),
        (
            2,
            format!("flag provided but not defined: -nope\n{want_usage}")
        )
    );
    let (_, _, err) = run_validate(&strings(&["-q=maybe"]), "");
    assert_eq!(
        err,
        format!("invalid boolean value \"maybe\" for -q: parse error\n{want_usage}")
    );
    let (_, _, err) = run_validate(&strings(&["---q"]), "");
    assert_eq!(err, format!("bad flag syntax: ---q\n{want_usage}"));
    let (_, _, err) = run_validate(&strings(&["-=q"]), "");
    assert_eq!(err, format!("bad flag syntax: -=q\n{want_usage}"));
}

#[test]
fn validate_read_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_string_lossy().into_owned();
    let (exit, out, err) = run_validate(std::slice::from_ref(&path), "");
    assert_eq!((exit, out.as_str()), (1, ""));
    assert_eq!(
        err,
        format!(
            "tick validate: {path}: read {path}: is a directory\n{path}: user crontab, 0 entries, 0 errors, 0 warnings\n"
        )
    );

    struct Failing;
    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(5))
        }
    }
    let (mut o, mut e) = (Vec::new(), Vec::new());
    let exit = validate_main(&strings(&["-q"]), &mut o, &mut e, &mut Failing);
    assert_eq!(exit, 1);
    assert_eq!(
        String::from_utf8(e).unwrap(),
        "tick validate: <stdin>: read /dev/stdin: input/output error\n"
    );
    let other = std::io::Error::other("Weird");
    assert_eq!(path_error("read", "x", &other), "read x: weird");
}

#[test]
fn test_next_command() {
    let cases: Vec<(&str, Vec<String>, i32, String, bool)> = vec![
        (
            "expression",
            strings(&["-n", "3", "--tz", "UTC", "*/15 * * * *"]),
            0,
            "2026-12-03 10:15:00 +00:00 UTC Thu\n2026-12-03 10:30:00 +00:00 UTC Thu\n2026-12-03 10:45:00 +00:00 UTC Thu\n".into(),
            false,
        ),
        (
            "split args and flags after",
            strings(&["0", "2", "*", "*", "*", "--tz", "Europe/Berlin", "--n", "2"]),
            0,
            "2026-12-04 02:00:00 +01:00 CET Fri\n2026-12-05 02:00:00 +01:00 CET Sat\n".into(),
            false,
        ),
        (
            "DST from flag",
            strings(&["--from", "2026-03-07T12:00:00-05:00", "--tz", "America/New_York", "-n", "2", "30 2 * * *"]),
            0,
            "2026-03-08 03:00:00 -04:00 EDT Sun\n2026-03-09 02:30:00 -04:00 EDT Mon\n".into(),
            false,
        ),
        ("never", strings(&["--tz", "UTC", "0 0 30 2 *"]), 0, "never (no matching time within 10 years)\n".into(), false),
        ("reboot", strings(&["@reboot"]), 0, "@reboot: runs once".into(), true),
        ("invalid", strings(&["61 * * * *"]), 1, String::new(), false),
        ("no args", vec![], 2, String::new(), false),
        ("bad tz", strings(&["--tz", "Nope/Zone", "* * * * *"]), 2, String::new(), false),
        ("file", vec!["--tz".into(), "UTC".into(), "-n".into(), "1".into(), fixture("user.crontab")], 0, "user.crontab:16: 30 8 * * mon-fri".into(), true),
        (
            "file default count",
            vec!["--tz".into(), "UTC".into(), fixture("no-newline.crontab")],
            0,
            "  2026-12-03 11:00:00 +00:00 UTC Thu\n  2026-12-03 12:00:00 +00:00 UTC Thu\n  2026-12-03 13:00:00 +00:00 UTC Thu\n  2026-12-03 14:00:00 +00:00 UTC Thu\n  2026-12-03 15:00:00 +00:00 UTC Thu\n\n".into(),
            true,
        ),
        ("file with errors exits 1", vec![fixture("invalid.crontab")], 1, "/bin/ok-but-annotated".into(), true),
        (
            "system file",
            vec!["--system".into(), "--tz".into(), "UTC".into(), "-n".into(), "1".into(), fixture("system.crontab")],
            0,
            "system.crontab:6: 17 * * * * root cd /".into(),
            true,
        ),
    ];
    for (name, args, want_exit, want, sub) in cases {
        let (exit, out, err) = run_next(&args);
        assert_eq!(exit, want_exit, "{name}: stdout:\n{out}\nstderr:\n{err}");
        if sub {
            assert!(
                out.contains(&want),
                "{name}: stdout missing {want:?}; got:\n{out}"
            );
        } else {
            assert_eq!(out, want, "{name} (stderr {err:?})");
        }
    }
}

#[test]
fn next_exact_stderr() {
    let (_, _, err) = run_next(&strings(&["--tz", "UTC", "-n", "1", "0 9 * * 1-5"]));
    assert_eq!(
        err,
        "0 9 * * 1-5: at 09:00 on Monday through Friday (UTC)\n"
    );
    let (_, _, err) = run_next(&strings(&["61 * * * *"]));
    assert_eq!(
        err,
        "tick next: cronexpr: minute field \"61\": value 61 out of range 0-59\n"
    );
    let (_, _, err) = run_next(&strings(&["nonexistent-file"]));
    assert_eq!(
        err,
        "tick next: \"nonexistent-file\" is neither a readable file nor a schedule\n"
    );
    let (_, _, err) = run_next(&strings(&["@nope"]));
    assert_eq!(err, "tick next: cronexpr: unknown keyword \"@nope\"\n");
    let (_, _, err) = run_next(&strings(&["--tz", "Nope/Zone", "* * * * *"]));
    assert_eq!(err, "tick next: unknown time zone \"Nope/Zone\"\n");
    let (exit, _, err) = run_next(&strings(&["-n", "0", "* * * * *"]));
    assert_eq!(
        (exit, err.as_str()),
        (2, "tick next: -n must be at least 1\n")
    );
    let (exit, _, err) = run_next(&strings(&["--from", "yesterday", "* * * * *"]));
    assert_eq!(exit, 2);
    assert_eq!(
        err,
        "tick next: --from: parsing time \"yesterday\" as \"2006-01-02T15:04:05Z07:00\": cannot parse \"yesterday\" as \"2006\"\n"
    );
    let (exit, _, err) = run_next(&strings(&["-n", "x", "* * * * *"]));
    assert_eq!(exit, 2);
    assert!(
        err.starts_with("invalid value \"x\" for flag -n: parse error\nusage: tick next"),
        "{err}"
    );
    let (exit, _, err) = run_next(&strings(&["* * * * *", "--tz"]));
    assert_eq!(exit, 2);
    assert!(
        err.starts_with("flag needs an argument: -tz\nusage: tick next"),
        "{err}"
    );
}

#[test]
fn next_usage() {
    let want = "usage: tick next [-n N] [--tz Zone] [--from TIME] [--system] <expr | crontab-file>\n\n\
        Prints the next fire times of a schedule expression (quote it: tick next '*/5 * * * *')\n\
        or of every entry in a crontab file.\n\nflags:\n  \
        -from string\n    \tstart time, RFC 3339 (default: now)\n  \
        -n int\n    \tnumber of fire times (default 10 for an expression, 5 per entry for a file) (default 10)\n  \
        -system\n    \tread the file in system format (user column)\n  \
        -tz string\n    \ttime zone for the schedule (default: local; CRON_TZ in a file wins)\n";
    let (exit, out, err) = run_next(&[]);
    assert_eq!((exit, out.as_str(), err.as_str()), (2, "", want));
    let (exit, _, err) = run_next(&strings(&["--help"]));
    assert_eq!((exit, err.as_str()), (2, want));
}

#[test]
fn next_default_count_and_local_zone() {
    let (exit, out, err) = run_next(&strings(&[
        "--tz", "Local", "--", "*/5", "*", "*", "*", "*",
    ]));
    assert_eq!(exit, 0, "{err}");
    assert_eq!(out.lines().count(), 10);
    assert_eq!(err, "*/5 * * * *: every 5 minutes\n");
    let (exit, out, _) = run_next(&strings(&["-n=2", "* * * * * *"]));
    assert_eq!((exit, out.lines().count()), (0, 2));
}

#[test]
fn next_file_cases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tab");
    std::fs::write(
        &path,
        "CRON_TZ=Mars/Olympus\n# tick: name=x\n@reboot /bin/boot\n* * * * * /bin/a\nCRON_TZ=\n# tick: name=\n0 0 30 2 * /bin/never\n@reboot /bin/b\n",
    )
    .unwrap();
    let p = path.to_string_lossy().into_owned();
    let (exit, out, err) = run_next(&strings(&["--tz", "UTC", "-n", "2", &p]));
    assert_eq!(exit, 1);
    assert_eq!(
        out,
        format!(
            "{p}:3: @reboot /bin/boot  [x]\n  cannot evaluate: unknown time zone Mars/Olympus\n\n\
             {p}:4: * * * * * /bin/a\n  cannot evaluate: unknown time zone Mars/Olympus\n\n\
             {p}:7: 0 0 30 2 * /bin/never\n  at 00:00 on day-of-month 30 in February (UTC)\n  never (no matching time within 10 years)\n\n\
             {p}:8: @reboot /bin/b\n  runs once when tick starts\n"
        )
    );
    assert_eq!(
        err,
        format!("{p}:1: error: CRON_TZ=Mars/Olympus: unknown time zone\n")
    );
    std::fs::write(&path, "# nothing\n").unwrap();
    let (exit, out, err) = run_next(std::slice::from_ref(&p));
    assert_eq!((exit, out.as_str()), (0, ""));
    assert_eq!(err, format!("{p}: no entries\n"));
}
