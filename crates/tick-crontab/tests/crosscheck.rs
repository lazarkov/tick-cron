//! Parity with the Go implementation: runs the Go `tick validate` and `tick next` (built
//! once from ./cmd/tick, the same code `go run ./cmd/tick` runs) on every testdata
//! fixture, the corpus, flag and error cases and 200 random expressions, and compares exit
//! code, stdout and stderr byte for byte with validate_main / next_main. Skipped when `go`
//! or the Go sources are not available. Takes about a minute, so it is #[ignore]d: run
//! `cargo test -p tick-crontab --test crosscheck -- --ignored`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jiff::Timestamp;
use tick_crontab::{next_main, validate_main};

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    exit: i32,
    stdout: String,
    stderr: String,
}

fn build_go(root: &Path, dir: &Path) -> Option<PathBuf> {
    if !root.join("cmd/tick/cmd_next.go").exists() {
        eprintln!("skipped: Go sources not found");
        return None;
    }
    let bin = dir.join("tick-go");
    match Command::new("go")
        .args(["build", "-o"])
        .arg(&bin)
        .arg("./cmd/tick")
        .current_dir(root)
        .status()
    {
        Ok(s) if s.success() => Some(bin),
        Ok(s) => panic!("go build failed: {s}"),
        Err(e) => {
            eprintln!("skipped: go not available: {e}");
            None
        }
    }
}

/// Runs the Go binary; `None` if it does not finish within GO_TIMEOUT (see
/// KNOWN_GO_HANGS).
fn run_go(bin: &Path, args: &[String], stdin: &str) -> Option<Outcome> {
    use std::io::{Read, Write};
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let data = stdin.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(&data);
    });
    let mut out_pipe = child.stdout.take().unwrap();
    let mut err_pipe = child.stderr.take().unwrap();
    let out_reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err_reader = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });
    let deadline = std::time::Instant::now() + GO_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    writer.join().unwrap();
    let (stdout, stderr) = (out_reader.join().unwrap(), err_reader.join().unwrap());
    let status = status?;
    Some(Outcome {
        exit: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

const GO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Invocations on which the Go implementation never returns: Go's Time.ZoneBounds
/// returns an end equal to the instant itself at 2040-12-31T00:00:00Z in
/// America/New_York (a year boundary in the POSIX-rule part of the zone), so Go's
/// Expression.Next loops forever on any search that reaches that instant. The Rust port
/// (jiff transitions) continues correctly; its output is checked against the expected
/// fire times instead.
const KNOWN_GO_HANGS: &[(&str, &str)] = &[(
    "next -n 5 --from 2026-10-24T23:30:00Z --tz America/New_York 0 0 29 2 *",
    "2028-02-29 00:00:00 -05:00 EST Tue\n2032-02-29 00:00:00 -05:00 EST Sun\n2036-02-29 00:00:00 -05:00 EST Fri\n2040-02-29 00:00:00 -05:00 EST Wed\n2044-02-29 00:00:00 -05:00 EST Mon\n",
)];

fn run_rust(args: &[String], stdin: &str) -> Outcome {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exit = match args[0].as_str() {
        "validate" => validate_main(&args[1..], &mut out, &mut err, &mut stdin.as_bytes()),
        // --from is always given, so `now` is never used.
        _ => next_main(&args[1..], &mut out, &mut err, Timestamp::UNIX_EPOCH),
    };
    Outcome {
        exit,
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    }
}

/// A small deterministic PRNG (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

fn random_element(rng: &mut Rng, max: usize) -> String {
    let names = [
        "jan", "FEB", "Mar", "sun", "MON", "fri", "sat", "L", "15W", "5#2", "1~9", "monday", "x",
        "?", "",
    ];
    match rng.below(10) {
        0 | 1 => "*".into(),
        2 => format!("*/{}", rng.below(16)),
        3 => format!("{}", rng.below(max + 2)),
        4 => format!("{}-{}", rng.below(max + 1), rng.below(max + 1)),
        5 => format!(
            "{}-{}/{}",
            rng.below(max / 2 + 1),
            max / 2 + rng.below(max / 2 + 2),
            1 + rng.below(6)
        ),
        6 => format!("{}/{}", rng.below(max + 1), rng.below(20)),
        7 => rng.pick(&names).into(),
        _ => format!("{}", rng.below(max + 1)),
    }
}

fn random_field(rng: &mut Rng, max: usize) -> String {
    let n = 1 + rng.below(3).min(rng.below(3));
    (0..n)
        .map(|_| random_element(rng, max))
        .collect::<Vec<_>>()
        .join(",")
}

fn random_expr(rng: &mut Rng) -> String {
    match rng.below(20) {
        0 => {
            return rng
                .pick(&[
                    "@daily",
                    "@hourly",
                    "@weekly",
                    "@monthly",
                    "@yearly",
                    "@annually",
                    "@midnight",
                    "@reboot",
                    "@Daily",
                    "@every 5m",
                    "@fortnightly",
                ])
                .into();
        }
        1 => {
            return rng
                .pick(&[
                    "",
                    " ",
                    "* * * *",
                    "* * * * * * *",
                    "0 0 29 2 *",
                    "0 0 30 2 *",
                    "0 0 31 4,6 *",
                ])
                .into();
        }
        _ => {}
    }
    let six = rng.below(4) == 0;
    let mut fields = Vec::new();
    if six {
        fields.push(random_field(rng, 59));
    }
    for max in [59, 23, 31, 12, 7] {
        fields.push(random_field(rng, max));
    }
    // Mostly plausible schedules: pin a few fields to plain values.
    if rng.below(2) == 0 {
        let o = usize::from(six);
        fields[o] = format!("{}", rng.below(60));
        fields[o + 1] = format!("{}", rng.below(24));
    }
    fields.join(" ")
}

#[test]
#[ignore = "slow (about a minute): builds and runs the Go binary; run with --ignored"]
fn go_parity() {
    let root = common::repo_root();
    let tmp = tempfile::tempdir().unwrap();
    let Some(bin) = build_go(&root, tmp.path()) else {
        return;
    };
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
    let fixtures: Vec<String> = [
        "user.crontab",
        "system.crontab",
        "invalid.crontab",
        "no-newline.crontab",
        "seconds.crontab",
    ]
    .iter()
    .map(|n| {
        root.join("testdata/crontab")
            .join(n)
            .to_string_lossy()
            .into_owned()
    })
    .collect();

    let zones: Vec<&str> = [
        "UTC",
        "America/New_York",
        "Europe/Berlin",
        "Australia/Lord_Howe",
        "Asia/Tokyo",
        "Pacific/Apia",
        "Asia/Kolkata",
        "America/Sao_Paulo",
    ]
    .into_iter()
    .filter(|z| tick_cronexpr::load_location(z).is_ok())
    .collect();
    let froms = [
        "2026-03-07T12:00:00-05:00",
        "2026-10-24T23:30:00Z",
        "2026-12-03T10:00:00Z",
        "2026-03-28T20:00:00Z",
        "2026-04-04T14:00:00Z",
        "2011-12-29T00:00:00Z",
        "2096-03-01T00:00:00Z",
    ];

    let mut cases: Vec<(Vec<String>, String)> = Vec::new();
    let mut add = |args: Vec<String>, stdin: &str| cases.push((args, stdin.to_string()));

    // validate: fixtures in every mode, stdin, errors and flags.
    for f in &fixtures {
        for flags in [
            &[][..],
            &["--system"],
            &["--user"],
            &["-q"],
            &["--system", "-q"],
        ] {
            let mut a = s(&["validate"]);
            a.extend(s(flags));
            a.push(f.clone());
            add(a, "");
        }
    }
    let mut all = s(&["validate"]);
    all.extend(fixtures.iter().cloned());
    add(all, "");
    let stdin_tab = "SHELL=/bin/sh\r\n0 0 * * * root /x\r\n# tick: name=a bogus\n*/10 * * * * * poll\n@weekly2 y\n";
    for flags in [
        &["validate"][..],
        &["validate", "-"],
        &["validate", "--system", "-"],
        &["validate", "-q", "-", "--", "-"],
    ] {
        add(s(flags), stdin_tab);
    }
    for flags in [
        &["validate", "/nonexistent/crontab"][..],
        &["validate", "--system", "--user"],
        &["validate", "--nope"],
        &["validate", "-h"],
        &["validate", "-help"],
        &["validate", "-q=maybe"],
        &["validate", "---q"],
        &["validate", "-=x"],
        &["validate", "-system=false", "-user=1", "-"],
    ] {
        add(s(flags), "");
    }
    add(
        s(&["validate", root.join("testdata").to_str().unwrap()]),
        "",
    );

    // next: fixtures as files.
    for f in &fixtures {
        for z in &zones[..3] {
            add(s(&["next", "--from", froms[2], "--tz", z, f]), "");
            add(
                s(&[
                    "next", "--from", froms[0], "--tz", z, "-n", "3", "--system", f,
                ]),
                "",
            );
        }
        add(s(&["next", "--from", froms[2], f]), ""); // local zone
    }
    // next: flag and error paths.
    for flags in [
        &["next"][..],
        &["next", "-h"],
        &["next", "--from", froms[2]],
        &["next", "--from", froms[2], "-n", "0", "* * * * *"],
        &["next", "--from", froms[2], "-n", "x", "* * * * *"],
        &["next", "--from", froms[2], "-n", "0x3", "* * * * *"],
        &["next", "--from", froms[2], "-n", "1_0", "* * * * *"],
        &[
            "next",
            "--from",
            froms[2],
            "-n",
            "99999999999999999999",
            "* * * * *",
        ],
        &["next", "--from", froms[2], "--tz", "Nope/Zone", "* * * * *"],
        &["next", "--from", froms[2], "--tz", "../etc", "* * * * *"],
        &["next", "--from", froms[2], "* * * * *", "--tz"],
        &["next", "--from", froms[2], "--nope", "* * * * *"],
        &["next", "--from", froms[2], "--tz", "UTC", "61 * * * *"],
        &[
            "next",
            "--from",
            froms[2],
            "--tz",
            "UTC",
            "nonexistent-file",
        ],
        &["next", "--from", froms[2], "--tz", "UTC", "@reboot"],
        &["next", "--from", froms[2], "--tz", "UTC", "@nope"],
        &[
            "next", "--from", froms[2], "--tz", "UTC", "0", "2", "*", "*", "*", "-n", "2",
        ],
        &[
            "next", "--from", froms[2], "--tz", "UTC", "--", "-5", "*", "*", "*", "*",
        ],
        &[
            "next",
            "--from",
            froms[2],
            "--tz",
            "Local",
            "-n=2",
            "*/5 * * * *",
        ],
        &["next", "--from", froms[2], "-n", "2", "0 3 * * *"],
    ] {
        add(s(flags), "");
    }
    for bad in [
        "yesterday",
        "2026",
        "2026-1-01T00:00:00Z",
        "2026-13-01T00:00:00Z",
        "2026-02-30T00:00:00Z",
        "2026-02-01T24:00:00Z",
        "2026-02-01T23:60:00Z",
        "2026-02-01T23:00:60Z",
        "2026-02-01T23:00:00",
        "2026-02-01T23:00:00+0100",
        "2026-02-01T23:00:00+25:00",
        "2026-02-01T23:00:00+01:61",
        "2026-02-01T23:00:00Zjunk",
        "2026-02-01 23:00:00Z",
        "2026-02-01T23:00:00é",
        "2026-02-01T9:00:00+01:00",
        "2026-02-01T23:00:00,5Z",
        "2026-02-01T23:00:00.123456789012-03:30",
        "2024-02-29T00:00:00+24:00",
        "tomorrow\"",
    ] {
        add(
            s(&[
                "next",
                "--tz",
                "UTC",
                "-n",
                "2",
                "--from",
                bad,
                "*/7 * * * *",
            ]),
            "",
        );
    }
    // next: describe coverage and DST.
    for e in [
        "* * * * *",
        "*/5 * * * *",
        "30 2 * * *",
        "@daily",
        "@hourly",
        "0 9 * * 1-5",
        "0 0,12 * * *",
        "*/15 9-17 * * *",
        "0 0 1 * *",
        "0 0 13 * 5",
        "0 0 1 jan *",
        "*/10 * * * * *",
        "0 0 * * 7",
        "*/10 30 2 * * *",
        "15 30 2 * * *",
        "15 30 2,14 * * *",
        "0 0 1,2,3,4,5,6,7 * * *",
        "*/5 0 * * * *",
        "5-10/2 * * * *",
        "5/20 3 * * *",
        "0 0 */2 * *",
        "0 0 */2 * 1",
        "0 0 1/2 * *",
        "0 0 ? * mon-fri",
        "0 0 * feb-mar,dec *",
        "0 0 * */3 *",
        "0 0 * * */2",
        "0 0 * * 1-5/2",
        "0 0 * * Sat/1",
        "0 0 0 1 * 0",
        "* 1 * * *",
        "0 * * * * *",
        "0-30 * * * *",
        "0 0 1-5 * * *",
        "*/20 1 * * *",
        "15,45 * * * *",
        "0 2,3 * * *",
        "0 12 30 12 *",
    ] {
        for (i, z) in zones.iter().enumerate() {
            add(
                s(&[
                    "next",
                    "-n",
                    "4",
                    "--from",
                    froms[i % froms.len()],
                    "--tz",
                    z,
                    e,
                ]),
                "",
            );
        }
    }
    // The known Go hang, always.
    for (line, _) in KNOWN_GO_HANGS {
        add(
            line.split(' ')
                .take(7)
                .map(str::to_string)
                .chain(std::iter::once(
                    line.splitn(8, ' ').nth(7).unwrap().to_string(),
                ))
                .collect(),
            "",
        );
    }
    // 200 random expressions.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..200 {
        let e = random_expr(&mut rng);
        let z = zones[rng.below(zones.len())];
        let from = froms[rng.below(froms.len())];
        add(s(&["next", "-n", "5", "--from", from, "--tz", z, &e]), "");
    }
    // The corpus, in one validate run and as next files.
    if let Some(dir) = common::corpus_dir() {
        let files: Vec<String> = common::corpus_files(&dir)
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if !files.is_empty() {
            let mut a = s(&["validate"]);
            a.extend(files.iter().cloned());
            add(a, "");
            for f in files.iter().step_by(25) {
                add(
                    s(&["next", "-n", "2", "--from", froms[2], "--tz", "UTC", f]),
                    "",
                );
            }
        }
    }

    let mut diffs = Vec::new();
    let mut hangs = Vec::new();
    for (args, stdin) in &cases {
        let rust = run_rust(args, stdin);
        let Some(go) = run_go(&bin, args, stdin) else {
            let line = args.join(" ");
            match KNOWN_GO_HANGS.iter().find(|(a, _)| *a == line) {
                Some((_, want)) if rust.stdout == *want && rust.exit == 0 => hangs.push(line),
                _ => diffs.push(format!(
                    "tick {args:?}\n  go:   did not finish in {GO_TIMEOUT:?}\n  rust: {rust:?}"
                )),
            }
            continue;
        };
        if go != rust {
            diffs.push(format!("tick {args:?}\n  go:   {go:?}\n  rust: {rust:?}"));
        }
    }
    eprintln!(
        "compared {} invocations with Go: {} identical, {} differ, {} known Go hangs",
        cases.len(),
        cases.len() - diffs.len() - hangs.len(),
        diffs.len(),
        hangs.len()
    );
    assert!(
        diffs.is_empty(),
        "{} of {} invocations differ from Go:\n{}",
        diffs.len(),
        cases.len(),
        diffs
            .iter()
            .take(15)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
