//! Property tests for the crontab parser beyond "no panics" (see fuzz.rs):
//!
//! - generated valid crontabs (env lines in every quoting style, CRON_TZ, comments, `# tick:`
//!   annotations, `-` no-log prefixes, @keywords, `%`/`\%` in commands, a user column for
//!   system crontabs) parse back to exactly the entries, environments, zones and line numbers
//!   they were rendered from, with no errors;
//! - arbitrary bytes, invalid UTF-8, NULs, huge lines and very many lines never panic and
//!   parse in linear time.
//!
//! The case count is `TICK_FUZZ_CASES` (default 256).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use proptest::prelude::*;
use tick_crontab::{Kind, Severity, parse};

fn cases() -> u32 {
    std::env::var("TICK_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256)
}

#[derive(Debug, Clone)]
enum Item {
    Blank(&'static str),
    Comment(String),
    Env {
        name: String,
        value: String,
        style: u8,
    },
    CronTz(&'static str),
    Annotation(Vec<(&'static str, String)>),
    Job(Job),
}

#[derive(Debug, Clone)]
struct Job {
    no_log: bool,
    /// Schedule fields (or one @keyword) and the separators between them.
    sched: Vec<&'static str>,
    seps: Vec<&'static str>,
    user: &'static str,
    /// The command as Tick should report it (literal % allowed: rendered as \%).
    cmd: String,
    /// Lines of standard input (rendered after an unescaped %).
    stdin: Option<Vec<String>>,
}

const SEP: &[&str] = &[" ", "  ", "\t", " \t ", "\t\t"];

fn schedule() -> impl Strategy<Value = Vec<&'static str>> {
    let field = |v: Vec<&'static str>| prop::sample::select(v);
    prop_oneof![
        3 => (
            field(vec!["*", "0", "*/5", "17", "0-59/15", "5,35", "59"]),
            field(vec!["*", "0", "6", "*/2", "1-5", "23", "0,12"]),
            field(vec!["*", "1", "15", "1-7", "*/10", "?", "28"]),
            field(vec!["*", "1", "jan", "Jun-Aug", "*/3", "12", "FEB"]),
            field(vec!["*", "0", "7", "mon-fri", "sun", "1-5", "?", "6,0"]),
        )
            .prop_map(|(a, b, c, d, e)| vec![a, b, c, d, e]),
        1 => prop::sample::select(vec![
            "@reboot", "@yearly", "@annually", "@monthly", "@weekly", "@daily", "@midnight",
            "@hourly",
        ])
        .prop_map(|k| vec![k]),
    ]
}

/// Command text: the first word is a real-looking program (never something that could read
/// as a sixth time field), the rest mixes blanks, quotes, `%`, backslashes and Unicode.
fn command() -> impl Strategy<Value = String> {
    let first = prop::sample::select(vec![
        "/usr/bin/backup",
        "run-parts",
        "test",
        "[",
        "cd",
        "echo",
        "/bin/sh",
        "php",
        "flock",
        "./relative",
        "~/bin/x",
    ]);
    let word = prop_oneof![
        "[a-zA-Z0-9_./:=+-]{1,12}",
        Just("%".to_string()),
        Just("100%".to_string()),
        Just("date +%Y-%m-%d".to_string()),
        Just("'quoted arg'".to_string()),
        Just("\"$HOME\"".to_string()),
        Just("a\\b".to_string()),
        Just("\\n".to_string()),
        Just("#notacomment".to_string()),
        Just(">/dev/null 2>&1".to_string()),
        Just("||".to_string()),
        Just("é脚本".to_string()),
        Just("\u{1F600}".to_string()),
    ];
    (
        first,
        prop::collection::vec((word, prop::sample::select(SEP)), 0..5),
    )
        .prop_map(|(first, rest)| {
            let mut s = first.to_string();
            for (w, sep) in rest {
                s.push_str(sep);
                s.push_str(&w);
            }
            s
        })
}

fn job(system: bool) -> impl Strategy<Value = Job> {
    let users = if system {
        vec!["root", "www-data", "nobody", "_apt", "backup", "user1"]
    } else {
        vec![""]
    };
    (
        any::<bool>(),
        schedule(),
        prop::collection::vec(prop::sample::select(SEP), 6),
        prop::sample::select(users),
        command(),
        prop::option::weighted(
            0.3,
            prop::collection::vec("[a-zA-Z0-9 .,:;!?'\"#=*/é-]{0,10}", 1..4),
        ),
    )
        .prop_map(|(no_log, sched, seps, user, cmd, stdin)| Job {
            no_log,
            sched,
            seps,
            user,
            cmd,
            stdin,
        })
}

fn item(system: bool) -> impl Strategy<Value = Item> {
    let name =
        "[A-Za-z_][A-Za-z0-9_]{0,10}".prop_filter("reserved", |n| n != "CRON_TZ" && n != "TZ");
    // Values without leading/trailing blanks; they may contain = # % and blanks inside.
    let value = prop_oneof![
        Just(String::new()),
        "[a-zA-Z0-9/:._=#%@-]([a-zA-Z0-9/:._=#% @-]{0,20}[a-zA-Z0-9/:._=#%@-])?",
    ];
    prop_oneof![
        1 => prop::sample::select(vec!["", " ", "\t", "  \t"]).prop_map(Item::Blank),
        1 => "[ \t]{0,2}#[^\n\r]{0,30}"
            .prop_filter("annotation", |c| !c.trim_start_matches([' ', '\t', '#']).starts_with("tick:"))
            .prop_map(Item::Comment),
        2 => (name, value, 0u8..5).prop_map(|(name, value, style)| Item::Env { name, value, style }),
        1 => prop::sample::select(vec!["", "UTC", "Europe/Berlin", "America/New_York", "Asia/Kolkata"])
            .prop_map(Item::CronTz),
        1 => prop::collection::vec(
                (
                    prop::sample::select(vec!["name", "timeout", "retries", "catchup", "lock", "expect.exit"]),
                    "[a-z0-9]{1,6}( [a-z]{1,4})?",
                ),
                1..3,
            )
            .prop_map(Item::Annotation),
        5 => job(system).prop_map(Item::Job),
    ]
}

/// Escapes a literal for the command part: % becomes \%.
fn esc(s: &str) -> String {
    s.replace('%', "\\%")
}

fn render_job(j: &Job) -> String {
    let mut s = String::new();
    if j.no_log {
        s.push('-');
    }
    for (i, f) in j.sched.iter().enumerate() {
        if i > 0 {
            s.push_str(j.seps[i]);
        }
        s.push_str(f);
    }
    s.push_str(j.seps[5]);
    if !j.user.is_empty() {
        s.push_str(j.user);
        s.push_str(j.seps[0]);
    }
    s.push_str(&esc(&j.cmd));
    if let Some(lines) = &j.stdin {
        s.push('%');
        s.push_str(&lines.iter().map(|l| esc(l)).collect::<Vec<_>>().join("%"));
    }
    s
}

/// Renders the items and computes what the parser must report.
fn render(items: &[Item], crlf_free_eol: &[&str]) -> (String, Vec<tick_crontab::Entry>) {
    let mut text = String::new();
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut tz = String::new();
    let mut pending: Option<BTreeMap<String, String>> = None;
    let mut want = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let line = match it {
            Item::Blank(b) => b.to_string(),
            Item::Comment(c) => c.clone(),
            Item::Env { name, value, style } => {
                env.insert(name.clone(), value.clone());
                match style {
                    0 => format!("{name}={value}"),
                    1 => format!("{name} = {value}"),
                    2 => format!("{name}=\"{value}\""),
                    3 => format!("'{name}'\t=\t'{value}'"),
                    _ => format!("\"{name}\" ={value}   "),
                }
            }
            Item::CronTz(z) => {
                env.insert("CRON_TZ".into(), z.to_string());
                tz = z.to_string();
                format!("CRON_TZ={z}")
            }
            Item::Annotation(pairs) => {
                let p = pending.get_or_insert_with(BTreeMap::new);
                let mut s = "# tick:".to_string();
                for (k, v) in pairs {
                    p.insert(k.to_string(), v.clone());
                    if v.contains(' ') {
                        s.push_str(&format!(" {k}=\"{v}\""));
                    } else {
                        s.push_str(&format!(" {k}={v}"));
                    }
                }
                s
            }
            Item::Job(j) => {
                let raw = render_job(j);
                let reboot = j.sched == ["@reboot"];
                want.push(tick_crontab::Entry {
                    line: i + 1,
                    raw: raw.clone(),
                    schedule: j.sched.join(" "),
                    seconds: false,
                    reboot,
                    no_log: j.no_log,
                    user: j.user.to_string(),
                    command: j.cmd.clone(),
                    stdin: j.stdin.as_ref().map(|l| l.join("\n")).unwrap_or_default(),
                    env: env.clone().into(),
                    timezone: tz.clone(),
                    annotations: pending.take(),
                });
                raw
            }
        };
        text.push_str(&line);
        text.push_str(crlf_free_eol[i % crlf_free_eol.len()]);
    }
    (text, want)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    #[test]
    fn generated_crontabs_round_trip(
        (system, items) in any::<bool>()
            .prop_flat_map(|s| prop::collection::vec(item(s), 0..25).prop_map(move |v| (s, v))),
    ) {
        let kind = if system { Kind::System } else { Kind::User };
        let (text, want) = render(&items, &["\n"]);
        let f = parse(text.as_bytes(), "gen", kind);
        let errors: Vec<_> = f.diagnostics.iter().filter(|d| d.severity == Severity::Error).collect();
        prop_assert!(errors.is_empty(), "errors {errors:?} in\n{text}");
        prop_assert_eq!(f.entries.len(), want.len(), "entries of\n{}", text);
        for (got, want) in f.entries.iter().zip(&want) {
            prop_assert_eq!(got, want, "in\n{}", text);
        }
        let start: Timestamp = "2026-03-29T00:30:00Z".parse().unwrap();
        for e in &f.entries {
            match e.expr(&TimeZone::UTC) {
                Ok(x) => prop_assert!(x.next(start).is_some_and(|n| n > start), "{:?}", e.schedule),
                Err(err) => prop_assert!(e.reboot && err.is_reboot(), "{:?}: {err}", e.schedule),
            }
        }
        // Allowed warnings only: a "$" in a value, an unescaped % (stdin), annotation
        // bookkeeping; nothing else.
        for d in &f.diagnostics {
            prop_assert!(
                d.message.contains("does not expand variables")
                    || d.message.contains("unescaped % in command")
                    || d.message.contains("duplicate key")
                    || d.message.contains("not followed by a job line"),
                "unexpected warning {d} in\n{text}"
            );
        }
        // CRLF line endings: same entries (minus the \r, which is reported once).
        let (crlf, _) = render(&items, &["\r\n"]);
        let g = parse(crlf.as_bytes(), "gen", kind);
        prop_assert_eq!(g.entries.len(), want.len());
        for (got, want) in g.entries.iter().zip(&want) {
            prop_assert_eq!(&got.command, &want.command);
            prop_assert_eq!(&got.stdin, &want.stdin);
            prop_assert_eq!(&got.env, &want.env);
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic(
        // Bytes 0-255, with the bytes the parser cares about drawn far more often (cheap to
        // generate: one integer per byte).
        input in prop::collection::vec(0u16..400, 0..2000).prop_map(|v| {
            const SPECIAL: &[u8] = b"\0\n\r%\\* #=\"\xff\xc3@-\t";
            v.into_iter()
                .map(|x| if x < 256 { x as u8 } else { SPECIAL[x as usize % SPECIAL.len()] })
                .collect::<Vec<u8>>()
        }),
        system in any::<bool>(),
    ) {
        let f = parse(input.as_slice(), "bytes", if system { Kind::System } else { Kind::User });
        prop_assert!(f.read_error.is_none());
        for e in &f.entries {
            prop_assert!(e.line >= 1 && !e.command.is_empty());
        }
    }

    #[test]
    fn valid_lines_with_garbage_never_panic(
        lines in prop::collection::vec(
            prop_oneof![
                any::<bool>().prop_flat_map(job).prop_map(|j| render_job(&j).into_bytes()),
                prop::collection::vec(any::<u8>(), 0..80),
            ],
            0..30,
        ),
        system in any::<bool>(),
    ) {
        let input = lines.join(&b"\n"[..]);
        let f = parse(input.as_slice(), "mixed", if system { Kind::System } else { Kind::User });
        prop_assert!(f.read_error.is_none());
    }
}

#[test]
fn huge_and_hostile_inputs_parse_in_linear_time() {
    let start = Instant::now();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("1 MiB single line", {
            let mut v = b"* * * * * /bin/echo ".to_vec();
            v.extend(std::iter::repeat_n(b'a', 1 << 20));
            v.push(b'\n');
            v
        }),
        ("1 MiB of %", {
            let mut v = b"* * * * * x".to_vec();
            v.extend(std::iter::repeat_n(b'%', 1 << 20));
            v.push(b'\n');
            v
        }),
        ("1 MiB of backslash-percent", {
            let mut v = b"* * * * * x".to_vec();
            v.extend(b"\\%".repeat(1 << 19));
            v.push(b'\n');
            v
        }),
        ("1 MiB of blanks in the schedule", {
            let mut v = b"*".to_vec();
            v.extend(std::iter::repeat_n(b' ', 1 << 20));
            v.extend(b"* * * * x\n");
            v
        }),
        (
            "50k job lines",
            b"*/5 * * * * root /bin/true\n".repeat(50_000),
        ),
        ("50k env lines then a job", {
            let mut v = Vec::new();
            for i in 0..50_000 {
                v.extend(format!("V{i}=x\n").as_bytes());
            }
            v.extend(b"* * * * * root /bin/true\n");
            v
        }),
        ("1M newlines", vec![b'\n'; 1 << 20]),
        ("NULs", vec![0u8; 1 << 20]),
        ("invalid UTF-8", [0xffu8, 0xfe, 0xc3, b'\n'].repeat(1 << 18)),
        ("annotation spam", b"# tick: a=\"".repeat(100_000)),
        ("unterminated quoted env", b"\"NAME\n".repeat(100_000)),
    ];
    for (what, input) in cases {
        let t = Instant::now();
        for kind in [Kind::User, Kind::System] {
            let f = parse(input.as_slice(), what, kind);
            assert!(f.read_error.is_none(), "{what}");
        }
        let took = t.elapsed();
        eprintln!("{what}: {took:?}");
        // Generous: debug builds on a loaded machine. Quadratic behaviour would take minutes.
        assert!(took < Duration::from_secs(60), "{what} took {took:?}");
    }
    eprintln!("total {:?}", start.elapsed());
}

#[test]
fn invalid_utf8_is_replaced_not_fatal() {
    let f = parse(
        &b"* * * * * /bin/echo caf\xe9 \x00 end\n0 0 * * * \xff\xfe\n"[..],
        "x",
        Kind::User,
    );
    assert_eq!(f.entries.len(), 2, "{:?}", f.diagnostics);
    assert_eq!(f.entries[0].command, "/bin/echo caf\u{FFFD} \0 end");
    assert_eq!(f.entries[1].command, "\u{FFFD}\u{FFFD}");
}
