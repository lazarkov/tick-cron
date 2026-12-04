//! Ports of Go's TestValidate and TestNextCommand (cmd/tick/cmd_core_test.go), run through
//! the built `tick` binary.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/crontab")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

struct Out {
    exit: i32,
    stdout: String,
    stderr: String,
}

fn tick(args: &[&str], stdin: &str) -> Out {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tick"))
        .args(args)
        .env("TZ", "UTC")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run tick");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    Out {
        exit: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

#[test]
fn validate() {
    struct Case {
        name: &'static str,
        args: Vec<String>,
        stdin: &'static str,
        exit: i32,
        /// Substrings of stdout, in order.
        stdout: &'static [&'static str],
        no_stdout: bool,
    }
    let c = |name, args: &[&str], stdin, exit, stdout, no_stdout| Case {
        name,
        args: args.iter().map(|s| s.to_string()).collect(),
        stdin,
        exit,
        stdout,
        no_stdout,
    };
    let (system, user, invalid, no_newline) = (
        fixture("system.crontab"),
        fixture("user.crontab"),
        fixture("invalid.crontab"),
        fixture("no-newline.crontab"),
    );
    let cases = [
        c(
            "clean system file",
            &[&system, "--system"],
            "",
            0,
            &[],
            true,
        ),
        c(
            "warnings only",
            &[&user],
            "",
            0,
            &["user.crontab:17: warning: unescaped %"],
            false,
        ),
        c(
            "errors exit 1",
            &[&invalid],
            "",
            1,
            &[
                "invalid.crontab:2: error: invalid schedule: minute field",
                "invalid.crontab:5: error: not a job or environment line",
                "invalid.crontab:10: warning: tick annotation: unknown key \"retires\"",
            ],
            false,
        ),
        c(
            "missing newline",
            &["-q", &no_newline],
            "",
            0,
            &["no-newline.crontab:2: warning: missing newline"],
            false,
        ),
        c(
            "stdin",
            &[],
            "0 0 * * * root /x\n",
            0,
            &["<stdin>:1: warning: command starts with \"root\""],
            false,
        ),
        c(
            "stdin system",
            &["--system", "-"],
            "0 0 * * * root /x\n",
            0,
            &[],
            true,
        ),
        c("missing file", &["/nonexistent/crontab"], "", 1, &[], true),
        c(
            "conflicting flags",
            &["--system", "--user"],
            "",
            2,
            &[],
            true,
        ),
        c("bad flag", &["--nope"], "", 2, &[], true),
    ];
    for tc in cases {
        let mut args = vec!["validate"];
        args.extend(tc.args.iter().map(String::as_str));
        let o = tick(&args, tc.stdin);
        assert_eq!(
            o.exit, tc.exit,
            "{}: stdout:\n{}\nstderr:\n{}",
            tc.name, o.stdout, o.stderr
        );
        if tc.no_stdout {
            assert!(o.stdout.is_empty(), "{}: stdout:\n{}", tc.name, o.stdout);
        }
        let mut rest = o.stdout.as_str();
        for want in tc.stdout {
            let i = rest.find(want).unwrap_or_else(|| {
                panic!(
                    "{}: stdout lacks {want:?} (in order):\n{}",
                    tc.name, o.stdout
                )
            });
            rest = &rest[i + want.len()..];
        }
    }
}

#[test]
fn next_command() {
    const FROM: &str = "2026-12-03T10:00:00Z";
    let (user, invalid, no_newline, system) = (
        fixture("user.crontab"),
        fixture("invalid.crontab"),
        fixture("no-newline.crontab"),
        fixture("system.crontab"),
    );
    // (name, args, exit, stdout, substring match)
    let cases: Vec<(&str, Vec<&str>, i32, &str, bool)> = vec![
        (
            "expression",
            vec!["-n", "3", "--tz", "UTC", "*/15 * * * *"],
            0,
            "2026-12-03 10:15:00 +00:00 UTC Thu\n2026-12-03 10:30:00 +00:00 UTC Thu\n2026-12-03 10:45:00 +00:00 UTC Thu\n",
            false,
        ),
        (
            "split args and flags after",
            vec!["0", "2", "*", "*", "*", "--tz", "Europe/Berlin", "--n", "2"],
            0,
            "2026-12-04 02:00:00 +01:00 CET Fri\n2026-12-05 02:00:00 +01:00 CET Sat\n",
            false,
        ),
        (
            "DST from flag",
            vec![
                "--from",
                "2026-03-07T12:00:00-05:00",
                "--tz",
                "America/New_York",
                "-n",
                "2",
                "30 2 * * *",
            ],
            0,
            "2026-03-08 03:00:00 -04:00 EDT Sun\n2026-03-09 02:30:00 -04:00 EDT Mon\n",
            false,
        ),
        (
            // Go's Next never returned here (ZoneBounds at 2040-12-31 in New York).
            "leap day across the 2040 New York year boundary",
            vec![
                "-n",
                "5",
                "--from",
                "2026-10-24T23:30:00Z",
                "--tz",
                "America/New_York",
                "0 0 29 2 *",
            ],
            0,
            "2028-02-29 00:00:00 -05:00 EST Tue\n2032-02-29 00:00:00 -05:00 EST Sun\n2036-02-29 00:00:00 -05:00 EST Fri\n2040-02-29 00:00:00 -05:00 EST Wed\n2044-02-29 00:00:00 -05:00 EST Mon\n",
            false,
        ),
        (
            "never",
            vec!["--tz", "UTC", "0 0 30 2 *"],
            0,
            "never (no matching time within 10 years)\n",
            false,
        ),
        ("reboot", vec!["@reboot"], 0, "@reboot: runs once", true),
        ("invalid", vec!["61 * * * *"], 1, "", false),
        ("no args", vec![], 2, "", false),
        (
            "bad tz",
            vec!["--tz", "Nope/Zone", "* * * * *"],
            2,
            "",
            false,
        ),
        (
            "file",
            vec!["--tz", "UTC", "-n", "1", &user],
            0,
            "user.crontab:16: 30 8 * * mon-fri",
            true,
        ),
        (
            "file default count",
            vec!["--tz", "UTC", &no_newline],
            0,
            "  2026-12-03 11:00:00 +00:00 UTC Thu\n  2026-12-03 12:00:00 +00:00 UTC Thu\n  2026-12-03 13:00:00 +00:00 UTC Thu\n  2026-12-03 14:00:00 +00:00 UTC Thu\n  2026-12-03 15:00:00 +00:00 UTC Thu\n\n",
            true,
        ),
        (
            "file with errors exits 1",
            vec![&invalid],
            1,
            "/bin/ok-but-annotated",
            true,
        ),
        (
            "system file",
            vec!["--system", "--tz", "UTC", "-n", "1", &system],
            0,
            "system.crontab:6: 17 * * * * root cd /",
            true,
        ),
    ];
    for (name, args, exit, want, sub) in cases {
        let mut full = vec!["next"];
        if !args.contains(&"--from") {
            full.extend(["--from", FROM]);
        }
        full.extend(args);
        let o = tick(&full, "");
        assert_eq!(
            o.exit, exit,
            "{name}: stdout:\n{}\nstderr:\n{}",
            o.stdout, o.stderr
        );
        if sub {
            assert!(
                o.stdout.contains(want),
                "{name}: stdout lacks {want:?}:\n{}",
                o.stdout
            );
        } else {
            assert_eq!(o.stdout, want, "{name} (stderr {:?})", o.stderr);
        }
    }
}

/// Without --from, `tick next` starts now.
#[test]
fn next_defaults_to_now() {
    let o = tick(&["next", "--tz", "UTC", "-n", "1", "* * * * *"], "");
    assert_eq!(o.exit, 0, "{}", o.stderr);
    let first = o.stdout.lines().next().unwrap();
    let t: jiff::civil::DateTime = first[..19].parse().unwrap();
    let t = t.to_zoned(jiff::tz::TimeZone::UTC).unwrap().timestamp();
    let now = jiff::Timestamp::now();
    assert!(
        t > now && t <= now + jiff::SignedDuration::from_secs(61),
        "{first}"
    );
}
