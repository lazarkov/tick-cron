//! Port of internal/crontab/corpus_test.go: parses every public crontab sample in the
//! corpus ($TICK_CORPUS, default planning/corpus/crontab of the main checkout) and skips
//! when it is absent. Many samples are tutorials or prose, so the goal is no panics and
//! sensible classification, not full acceptance. On the 775-file corpus the numbers must
//! equal the Go implementation's.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use regex::Regex;
use tick_crontab::{Kind, Severity, parse};

fn normalize_reason(msg: &str, quoted: &Regex, digits: &Regex) -> String {
    digits
        .replace_all(&quoted.replace_all(msg, "\"…\""), "N")
        .into_owned()
}

fn top(m: &BTreeMap<String, usize>, n: usize) -> Vec<(usize, String)> {
    let mut list: Vec<(usize, String)> = m.iter().map(|(k, v)| (*v, k.clone())).collect();
    list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    list.truncate(n);
    list
}

#[test]
fn corpus() {
    let Some(dir) = common::corpus_dir() else {
        eprintln!("skipped: no corpus (set TICK_CORPUS)");
        return;
    };
    let files = common::corpus_files(&dir);
    if files.is_empty() {
        eprintln!("skipped: no corpus in {} (set TICK_CORPUS)", dir.display());
        return;
    }
    let quoted = Regex::new(r#""(?:[^"\\]|\\.)*""#).unwrap();
    let digits = Regex::new("[0-9]+").unwrap();
    let (mut files_with_entries, mut entries, mut five, mut six, mut keyword, mut reboot) =
        (0, 0, 0, 0, 0, 0);
    let (mut with_ann, mut with_tz, mut with_stdin, mut errors, mut warnings, mut root_hint) =
        (0, 0, 0, 0, 0, 0);
    let mut reasons = BTreeMap::new();
    let mut warn_reasons = BTreeMap::new();
    let mut six_files = BTreeSet::new();
    let mut failures = Vec::new();
    let start: Timestamp = "2026-12-03T00:00:00Z".parse().unwrap();
    for path in &files {
        let fh = std::fs::File::open(path).unwrap();
        let f = parse(fh, &path.to_string_lossy(), Kind::User);
        assert!(
            f.read_error.is_none(),
            "{}: {:?}",
            path.display(),
            f.read_error
        );
        if !f.entries.is_empty() {
            files_with_entries += 1;
        }
        for e in &f.entries {
            entries += 1;
            if e.reboot {
                reboot += 1;
            } else if e.schedule.starts_with('@') {
                keyword += 1;
            } else if e.seconds {
                six += 1;
                six_files.insert(path.clone());
            } else {
                five += 1;
            }
            with_ann += usize::from(e.annotations.is_some());
            with_tz += usize::from(!e.timezone.is_empty());
            with_stdin += usize::from(!e.stdin.is_empty());
            root_hint += usize::from(
                e.command
                    .trim_start_matches([' ', '\t'])
                    .split([' ', '\t'])
                    .next()
                    == Some("root"),
            );
            match e.expr(&TimeZone::UTC) {
                Err(err) if err.is_reboot() => {}
                Err(_) if !e.timezone.is_empty() => {} // unknown CRON_TZ, already diagnosed
                Err(err) => failures.push(format!(
                    "{}:{}: accepted schedule {:?} does not parse: {err}",
                    path.display(),
                    e.line,
                    e.schedule
                )),
                Ok(s) => {
                    if s.next(start).is_some_and(|n| n <= start) {
                        failures.push(format!(
                            "{}:{}: next not after start",
                            path.display(),
                            e.line
                        ));
                    }
                }
            }
        }
        for d in &f.diagnostics {
            let target = if d.severity == Severity::Error {
                errors += 1;
                &mut reasons
            } else {
                warnings += 1;
                &mut warn_reasons
            };
            *target
                .entry(normalize_reason(&d.message, &quoted, &digits))
                .or_insert(0) += 1;
        }
    }
    eprintln!(
        "corpus {}: {} files, {files_with_entries} with at least one entry",
        dir.display(),
        files.len()
    );
    eprintln!(
        "entries parsed: {entries} (5-field {five}, 6-field {six} in {} files, @keyword {keyword}, @reboot {reboot})",
        six_files.len()
    );
    eprintln!(
        "entries with annotations {with_ann}, CRON_TZ/TZ {with_tz}, %-stdin {with_stdin}, command starting with \"root\" (system format) {root_hint}"
    );
    eprintln!("diagnostics: {errors} errors, {warnings} warnings");
    let top_errors = top(&reasons, 15);
    let top_warnings = top(&warn_reasons, 8);
    eprintln!("top rejection reasons:");
    for (n, r) in &top_errors {
        eprintln!("  {n:6}  {r}");
    }
    eprintln!("top warnings:");
    for (n, r) in &top_warnings {
        eprintln!("  {n:6}  {r}");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // 06-evidence.md measured ~1,901 standard job lines; a big drop means a regression.
    assert!(
        five + keyword + reboot >= 1500,
        "only {} 5-field/@keyword entries parsed; expected roughly 1,900",
        five + keyword + reboot
    );

    if files.len() == 775 {
        // The numbers of the Go implementation (go test ./internal/crontab -run TestCorpus -v).
        assert_eq!(
            (
                files_with_entries,
                entries,
                five,
                six,
                six_files.len(),
                keyword,
                reboot
            ),
            (364, 1888, 1825, 0, 0, 39, 24)
        );
        assert_eq!((with_ann, with_tz, with_stdin, root_hint), (0, 42, 8, 146));
        assert_eq!((errors, warnings), (34288, 1111));
        let want_errors: &[(usize, &str)] = &[
            (32869, "not a job or environment line"),
            (
                678,
                "incomplete schedule: expected N time fields and a command, got N field(s)",
            ),
            (
                359,
                "invalid schedule: hour field \"…\": invalid value \"…\"",
            ),
            (169, "invalid schedule: unknown keyword \"…\""),
            (
                134,
                "invalid schedule: minute field \"…\": invalid number \"…\"",
            ),
            (34, "invalid schedule: hour field \"…\": missing value"),
            (
                14,
                "invalid schedule: minute field \"…\": invalid value \"…\"",
            ),
            (
                12,
                "invalid schedule: hour field \"…\": range N-N is reversed: cron does not wrap ranges (write N-N,N-N)",
            ),
            (11, "missing command"),
            (
                5,
                "incomplete schedule: field N \"…\" looks like the start of the command (expected N time fields)",
            ),
            (
                1,
                "invalid schedule: minute field \"…\": '?' is only allowed in the day-of-month and day-of-week fields",
            ),
            (
                1,
                "invalid schedule: minute field \"…\": value N out of range N-N",
            ),
            (
                1,
                "missing command: the command starts with an unescaped % (cron reads the rest as stdin)",
            ),
        ];
        let got: Vec<(usize, &str)> = top_errors.iter().map(|(n, r)| (*n, r.as_str())).collect();
        assert_eq!(got, want_errors);
        let want_warnings: &[(usize, &str)] = &[
            (
                177,
                "missing newline at end of file: classic cron ignores this last line",
            ),
            (
                146,
                "command starts with \"…\": is this a system crontab line (user column)? Use --system for /etc/crontab-style files",
            ),
            (
                19,
                "CRLF (DOS) line endings: classic cron keeps the \\r as part of commands and values",
            ),
            (
                11,
                "$response contains \"…\": cron does not expand variables in environment lines",
            ),
            (
                10,
                "$id contains \"…\": cron does not expand variables in environment lines",
            ),
            (
                10,
                "IFS contains \"…\": cron does not expand variables in environment lines",
            ),
            (
                8,
                "unescaped % in command: cron ends the command there and sends the rest as stdin (write \\% for a literal %)",
            ),
            (
                7,
                "$crontab contains \"…\": cron does not expand variables in environment lines",
            ),
        ];
        let got: Vec<(usize, &str)> = top_warnings.iter().map(|(n, r)| (*n, r.as_str())).collect();
        assert_eq!(got, want_warnings);
    }
}
