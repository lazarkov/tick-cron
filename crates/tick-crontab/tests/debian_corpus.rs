//! Every cron file shipped by a Debian bookworm package (testdata/corpus/debian, see its
//! README): each /etc/cron.d file and /etc/crontab must parse as a system crontab with no
//! errors, and every schedule must compile and have a next fire time. Warnings are printed
//! (and pinned, so a new one is noticed). Run-parts scripts must have names run-parts runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use tick_cronexpr::load_location;
use tick_crontab::{Kind, Severity, parse};

const PERIODIC: &[&str] = &["cron.hourly", "cron.daily", "cron.weekly", "cron.monthly"];

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus/debian")
}

/// Debian cron (and run-parts without --lsbsysinit) only use names made of letters, digits,
/// `_` and `-`; other files in /etc/cron.d are ignored.
fn debian_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// The skip rule of tick-cli's `jobs::dir_sources` (cronie's): dotfiles, editor backups and
/// package-manager leftovers. Copied here because tick-crontab cannot depend on tick-cli.
fn tick_skips(name: &str) -> bool {
    name.starts_with('.')
        || name.ends_with('~')
        || name.contains(".dpkg-")
        || name.ends_with(".rpmsave")
        || name.ends_with(".rpmnew")
}

/// (crontab files, run-parts scripts), sorted.
fn files() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut tabs, mut scripts) = (Vec::new(), Vec::new());
    for pkg in std::fs::read_dir(corpus()).expect("testdata/corpus/debian") {
        let pkg = pkg.unwrap().path();
        if !pkg.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(&pkg).unwrap() {
            let f = f.unwrap().path();
            let name = f.file_name().unwrap().to_str().unwrap().to_string();
            if f.is_dir() {
                assert!(PERIODIC.contains(&name.as_str()), "unexpected dir {f:?}");
                for s in std::fs::read_dir(&f).unwrap() {
                    scripts.push(s.unwrap().path());
                }
            } else {
                tabs.push(f);
            }
        }
    }
    tabs.sort();
    scripts.sort();
    (tabs, scripts)
}

fn rel(p: &Path) -> String {
    p.strip_prefix(corpus()).unwrap().display().to_string()
}

#[test]
fn debian_bookworm_corpus() {
    let (tabs, scripts) = files();
    assert!(tabs.len() >= 50, "corpus too small: {} files", tabs.len());
    let start: Timestamp = "2026-12-24T12:00:00Z".parse().unwrap();
    let zones = [
        jiff::tz::TimeZone::UTC,
        load_location("Europe/Berlin").unwrap(),
    ];
    let (mut parsed, mut entries, mut reboot, mut keyword) = (0, 0, 0, 0);
    let mut warnings: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut failures = Vec::new();
    for path in &tabs {
        let name = path.file_name().unwrap().to_str().unwrap();
        let is_crontab =
            name == "crontab" && path.parent().unwrap().ends_with("cron-daemon-common");
        if !is_crontab {
            // Which /etc/cron.d names each daemon reads.
            let debian = debian_name_ok(name);
            let tick = !tick_skips(name);
            if debian != tick {
                failures.push(format!(
                    "{}: Debian cron {} it, tick {} it",
                    rel(path),
                    if debian { "reads" } else { "ignores" },
                    if tick { "reads" } else { "ignores" }
                ));
            }
            if !debian {
                continue; // .placeholder: neither daemon reads it
            }
        }
        parsed += 1;
        let f = parse(std::fs::File::open(path).unwrap(), &rel(path), Kind::System);
        assert!(f.read_error.is_none(), "{}: {:?}", rel(path), f.read_error);
        for d in &f.diagnostics {
            let msg = format!("{}:{}: {}", rel(path), d.line, d.message);
            if d.severity == Severity::Error {
                failures.push(msg);
            } else {
                warnings.entry(rel(path)).or_default().push(msg);
            }
        }
        if f.entries.is_empty() {
            // Some packages ship a cron.d file with every line commented out (opt-in jobs).
            eprintln!("note: {} has no active entries", rel(path));
        }
        for e in &f.entries {
            entries += 1;
            // Every % in the corpus is escaped (\%): none feeds stdin, and the backslash is dropped.
            if !e.stdin.is_empty() || e.command.contains("\\%") {
                failures.push(format!(
                    "{}:{}: % not unescaped: {:?}",
                    rel(path),
                    e.line,
                    e.command
                ));
            }
            if rel(path) == "mdadm/mdadm" {
                assert!(
                    e.command.contains("[ $(date +%d) -le 7 ]"),
                    "{:?}",
                    e.command
                );
            }
            assert!(!e.user.is_empty(), "{}:{}: no user", rel(path), e.line);
            if e.reboot {
                reboot += 1;
                continue;
            }
            keyword += usize::from(e.schedule.starts_with('@'));
            for tz in &zones {
                match e.expr(tz) {
                    Ok(x) => match x.next(start) {
                        Some(n) if n > start => {}
                        other => failures.push(format!(
                            "{}:{}: {:?} next = {other:?}",
                            rel(path),
                            e.line,
                            e.schedule
                        )),
                    },
                    Err(err) => {
                        failures.push(format!("{}:{}: {:?}: {err}", rel(path), e.line, e.schedule))
                    }
                }
            }
        }
        if is_crontab {
            // /etc/crontab drives the periodic directories through run-parts.
            for dir in PERIODIC {
                assert!(
                    f.entries
                        .iter()
                        .any(|e| e.user == "root" && e.command.contains(&format!("/etc/{dir}"))),
                    "/etc/crontab does not run /etc/{dir}"
                );
            }
        }
    }
    for s in &scripts {
        let name = s.file_name().unwrap().to_str().unwrap();
        if !debian_name_ok(name) {
            failures.push(format!("{}: run-parts would skip this name", rel(s)));
        }
    }
    let warned: usize = warnings.values().map(Vec::len).sum();
    eprintln!(
        "debian corpus: {} crontab files ({parsed} read by cron), {entries} entries \
         ({keyword} @keyword, {reboot} @reboot), {} run-parts scripts, {warned} warning(s)",
        tabs.len(),
        scripts.len()
    );
    for msg in warnings.values().flatten() {
        eprintln!("warning: {msg}");
    }
    assert!(failures.is_empty(), "failures:\n{}", failures.join("\n"));
    assert!(entries >= 100, "only {entries} entries");
    // The one warning: ikiwiki-hosting-web sets AGGREGATE="$NICE ..." (cron keeps $NICE literal;
    // the job's `sh -c "$AGGREGATE"` expands it at run time, so the file works as intended).
    assert_eq!(warned, 1, "new warnings: {warnings:?}");
}
