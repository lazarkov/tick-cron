//! Ports of shadow_test.go, plus extra edge cases.
use super::*;
use crate::parse::{base, unescape};
use jiff::civil::date;
use jiff::tz::TimeZone;
use jiff::{ToSpan, Zoned};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tick_api::RunStatus;

fn utc(y: i16, mo: i8, d: i8, h: i8, mi: i8, s: i8) -> Timestamp {
    date(y, mo, d)
        .at(h, mi, s, 0)
        .to_zoned(TimeZone::UTC)
        .unwrap()
        .timestamp()
}

fn reference() -> Timestamp {
    utc(2026, 12, 3, 12, 0, 0)
}

const DEBIAN_SYSLOG: &str = "Dec  3 01:59:58 web1 systemd[1]: Starting Daily apt upgrade...
Dec  3 02:00:01 web1 CRON[1234]: pam_unix(cron:session): session opened for user root(uid=0) by (uid=0)
Dec  3 02:00:01 web1 CRON[1234]: (root) CMD (/usr/local/bin/backup.sh)
Dec  3 02:00:01 web1 CRON[1235]: (www-data) CMD (cd /srv/app && php artisan schedule:run >> /dev/null 2>&1)
Dec  3 02:00:02 web1 CRON[1235]: pam_unix(cron:session): session closed for user www-data
Dec  3 02:03:17 web1 CRON[1234]: (CRON) info (No MTA installed, discarding output)
Dec  3 02:03:17 web1 CRON[1234]: (CRON) error (grandchild #1236 failed with exit status 2)
Dec  3 02:03:17 web1 CRON[1234]: pam_unix(cron:session): session closed for user root
Dec  3 02:05:01 web1 CRON[1300]: (root) CMD (command -v debian-sa1 > /dev/null && debian-sa1 1 1)
Dec  3 02:05:01 web1 sshd[999]: (root) CMD (not cron)
garbage line
Dec 13 02:00:01 web1 CRON[1400]: (root) CMD (/usr/local/bin/backup.sh)
";

const RHEL_CRON: &str = r"Dec  3 04:01:01 db1 CROND[5001]: (root) CMD (run-parts /etc/cron.hourly)
Dec  3 04:01:01 db1 crond[5002]: (postgres) CMD (pg_dump -Fc app > /backups/app-$(date +\%F).dump)
Dec  3 04:01:44 db1 CROND[5002]: (postgres) CMDEND (pg_dump -Fc app > /backups/app-$(date +\%F).dump)
Dec  3 04:01:01 db1 /USR/SBIN/CRON[5003]: (root) CMD (echo old debian)
";

const MODERN: &str =
    "2026-12-03T06:00:01.123456+00:00 web2 CRON[42]: (deploy) CMD (/opt/app/bin/report --daily)
2026-12-03T06:00:01+0000 web2 CRON[43]: (root) CMD (certbot renew -q)
Dec 03 06:00:01 web2 CRON[44]: (root) CMD (journalctl style)
2026-12-03T06:00:01 web2 crond[7]: USER root pid  99 cmd /usr/bin/busybox-job
2026-12-03T06:00:01+00:00 web2 CRON[45]: (root) CMD (printf 'a#011b')
";

fn parse(log: &str) -> Vec<Observed> {
    parse_log(log.as_bytes(), Some(reference()), Some(TimeZone::UTC)).unwrap()
}

#[test]
fn test_parse_debian() {
    let obs = parse(DEBIAN_SYSLOG);
    assert_eq!(obs.len(), 4, "{obs:?}");
    let b = &obs[0];
    assert!(
        b.user == "root"
            && b.command == "/usr/local/bin/backup.sh"
            && b.pid == 1234
            && b.host == "web1"
            && b.time == utc(2026, 12, 3, 2, 0, 1),
        "backup: {b:?}"
    );
    assert!(
        b.exit_known
            && b.exit_code == 2
            && b.failed()
            && b.ended == Some(utc(2026, 12, 3, 2, 3, 17)),
        "{b:?}"
    );
    assert!(
        b.notes.len() == 1 && b.notes[0].contains("output discarded"),
        "{:?}",
        b.notes
    );
    let a = &obs[1];
    assert!(
        a.user == "www-data"
            && a.command == "cd /srv/app && php artisan schedule:run >> /dev/null 2>&1"
            && !a.exit_known
            && a.ended.is_some(),
        "artisan: {a:?}"
    );
    // Dec 13 is after the reference (Dec 3) by more than a day: it must be last year's line.
    assert_eq!(obs[3].time.to_zoned(TimeZone::UTC).year(), 2025);
}

#[test]
fn test_parse_rhel_and_old_debian() {
    let obs = parse(RHEL_CRON);
    assert_eq!(obs.len(), 3, "{obs:?}");
    assert!(
        obs[1].user == "postgres"
            && obs[1].command.contains(r"+\%F")
            && obs[1].ended == Some(utc(2026, 12, 3, 4, 1, 44)),
        "cronie: {:?}",
        obs[1]
    );
    assert_eq!(obs[2].command, "echo old debian");
}

#[test]
fn test_parse_modern_formats() {
    let obs = parse(MODERN);
    assert_eq!(obs.len(), 5, "{obs:?}");
    let want = utc(2026, 12, 3, 6, 0, 1);
    for (i, o) in obs.iter().enumerate() {
        assert_eq!(truncate(o.time, 1_000_000_000), want, "line {i}");
    }
    assert_eq!(obs[0].time.subsec_nanosecond(), 123_456_000);
    assert!(
        obs[0].user == "deploy" && obs[0].host == "web2",
        "{:?}",
        obs[0]
    );
    assert!(
        obs[3].user == "root" && obs[3].pid == 99 && obs[3].command == "/usr/bin/busybox-job",
        "{:?}",
        obs[3]
    );
    assert_eq!(obs[4].command, "printf 'a\tb'");
}

/// Port of FuzzFeed: feeding any line (twice) never panics.
fn fuzz_feed(line: &str) {
    let mut p = Parser::new(Some(reference()), Some(TimeZone::UTC));
    p.feed(line);
    p.feed(line);
    let _ = p.observed();
}

#[test]
fn fuzz_feed_seeds() {
    for l in format!("{DEBIAN_SYSLOG}{RHEL_CRON}{MODERN}").split('\n') {
        fuzz_feed(l);
        for cut in 0..=l.len() {
            if l.is_char_boundary(cut) {
                fuzz_feed(&l[..cut]);
            }
        }
    }
}

proptest! {
    #[test]
    fn fuzz_feed_any(line in any::<String>()) {
        fuzz_feed(&line);
    }

    #[test]
    fn fuzz_feed_structured(
        stamp in prop_oneof![
            "[A-Z][a-z]{2} [ 0-3][0-9] [0-9]{2}:[0-9]{2}:[0-9]{2}",
            "[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{1,2}:[0-9]{2}:[0-9]{2}([.,][0-9]{0,12})?(Z|[+-][0-9]{2}:?[0-9]{2}|\\PC{0,3})?",
        ],
        host in "\\PC{0,4}",
        prog in "(cron|CROND|/usr/sbin/cron|cron/|\\PC{0,4})",
        pid in "[0-9]{0,25}",
        msg in "(\\(\\PC{0,4}\\) (CMD|CMDEND|error|info|MAIL|\\PC{0,3}) \\(\\PC{0,20}\\)|USER \\PC{0,3} pid +[0-9]{0,22} cmd \\PC{0,10}|pam_unix\\(cron:session\\): session closed|\\PC{0,10})",
    ) {
        fuzz_feed(&format!("{stamp} {host} {prog}[{pid}]: {msg}"));
    }
}

struct EveryMin;

impl Schedule for EveryMin {
    fn next(&self, t: Timestamp) -> Option<Timestamp> {
        Some(truncate(t, 60_000_000_000) + 1.minute())
    }
}

struct DailyAt(i8, i8);

impl Schedule for DailyAt {
    fn next(&self, t: Timestamp) -> Option<Timestamp> {
        let z = t.to_zoned(TimeZone::UTC);
        let mut c: Zoned = z
            .date()
            .at(self.0, self.1, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap();
        if c.timestamp() <= t {
            c = c.checked_add(1.day()).unwrap();
        }
        Some(c.timestamp())
    }
}

struct Never;

impl Schedule for Never {
    fn next(&self, _: Timestamp) -> Option<Timestamp> {
        None
    }
}

fn job(id: &str, user: &str, command: &str, schedule: Option<Arc<dyn Schedule>>) -> Job {
    Job {
        id: id.into(),
        user: user.into(),
        command: command.into(),
        stdin: String::new(),
        schedule,
    }
}

fn counts(m: &BTreeMap<String, Vec<Observed>>) -> BTreeMap<String, usize> {
    m.iter().map(|(k, v)| (k.clone(), v.len())).collect()
}

#[test]
fn test_match() {
    let obs = parse(&format!("{DEBIAN_SYSLOG}{RHEL_CRON}"));
    let jobs = vec![
        job(
            "backup",
            "root",
            "/usr/local/bin/backup.sh",
            Some(Arc::new(DailyAt(2, 0))),
        ),
        job(
            "artisan",
            "www-data",
            "cd  /srv/app &&  php artisan schedule:run >> /dev/null 2>&1",
            None,
        ),
        job(
            "artisan-as-root",
            "root",
            "cd /srv/app && php artisan schedule:run >> /dev/null 2>&1",
            None,
        ),
        // The crontab parser has already split at % and unescaped \%.
        job(
            "pgdump",
            "postgres",
            "pg_dump -Fc app > /backups/app-$(date +%F).dump",
            None,
        ),
    ];
    let (by_job, unmatched) = match_runs(&obs, &jobs);
    let c = counts(&by_job);
    let n = |k: &str| c.get(k).copied().unwrap_or(0);
    assert!(
        n("backup") == 2 && n("artisan") == 1 && n("artisan-as-root") == 0 && n("pgdump") == 1,
        "{c:?}"
    );
    assert_eq!(unmatched.len(), 3, "{unmatched:?}"); // debian-sa1, run-parts, old debian echo
}

#[test]
fn test_match_disambiguates_by_schedule() {
    let obs = parse("Dec  3 14:30:01 h CRON[1]: (root) CMD (/opt/sync)\n");
    let jobs = vec![
        job(
            "morning",
            "root",
            "/opt/sync",
            Some(Arc::new(DailyAt(9, 30))),
        ),
        job(
            "afternoon",
            "root",
            "/opt/sync",
            Some(Arc::new(DailyAt(14, 30))),
        ),
    ];
    let (by_job, _) = match_runs(&obs, &jobs);
    assert_eq!(
        by_job.get("afternoon").map(Vec::len),
        Some(1),
        "{:?}",
        counts(&by_job)
    );
}

#[test]
fn test_match_stdin_and_truncation() {
    let long = format!(
        "/usr/bin/rsync -az --delete --exclude=.cache --exclude=node_modules /home/app/ backup@nas:/volume1/backups/app/ {}",
        "--x ".repeat(40)
    );
    let log = format!(
        "Dec  3 03:00:01 h CRON[1]: (u) CMD (mail -s hi root%body line%)\nDec  3 03:00:01 h CRON[2]: (u) CMD ({})\n",
        &long[..150]
    );
    let obs = parse(&log);
    let mut mail = job("mail", "", "mail -s hi root", None);
    mail.stdin = "body line\n".into();
    let jobs = vec![mail, job("rsync", "", &long, None)];
    let (by_job, unmatched) = match_runs(&obs, &jobs);
    let c = counts(&by_job);
    assert!(
        c.get("mail") == Some(&1) && c.get("rsync") == Some(&1) && unmatched.is_empty(),
        "{c:?} {unmatched:?}"
    );
}

#[test]
fn test_missed_fires() {
    let from = utc(2026, 12, 3, 10, 0, 0);
    let to = from + 10.minutes();
    let seen: Vec<Timestamp> = [1, 2, 3, 5, 6, 9]
        .iter()
        .map(|m| from + (*m as i64).minutes() + 1.second())
        .collect();
    let got = missed_fires(&EveryMin, &seen, from, to, Duration::from_secs(30));
    let mins: Vec<i8> = got
        .iter()
        .map(|g| g.to_zoned(TimeZone::UTC).minute())
        .collect();
    assert_eq!(mins, vec![4, 7, 8]); // to-grace = 10:09:30
    assert!(missed_fires(&Never, &seen, from, to, Duration::ZERO).is_empty());
}

#[test]
fn test_analyze_and_to_run() {
    let obs = parse(DEBIAN_SYSLOG);
    let jobs = vec![
        job(
            "backup",
            "root",
            "/usr/local/bin/backup.sh",
            Some(Arc::new(DailyAt(2, 0))),
        ),
        job(
            "never-ran",
            "root",
            "/opt/never",
            Some(Arc::new(DailyAt(3, 0))),
        ),
    ];
    let (from, to) = (utc(2026, 12, 1, 0, 0, 0), reference());
    let (reps, _) = analyze(&jobs, &obs, from, to, Duration::from_secs(120));
    let day = |t: &Timestamp| t.to_zoned(TimeZone::UTC).day();
    assert!(
        reps[0].failures == 1
            && reps[0].missed.len() == 2
            && day(&reps[0].missed[0]) == 1
            && day(&reps[0].missed[1]) == 2,
        "backup report: failures {} missed {:?}",
        reps[0].failures,
        reps[0].missed
    );
    assert!(
        reps[1].runs.is_empty() && reps[1].missed.len() == 3 && reps[1].last.is_none(),
        "{:?}",
        reps[1]
    );

    let r = to_run(&obs[0], "backup");
    assert!(
        r.status == RunStatus::Failed
            && r.exit_code == 2
            && r.reason.contains("exit status 2")
            && r.reason.contains("output discarded")
            && r.finished.is_some()
            && r.host == "web1"
            && !r.id.is_empty(),
        "{r:?}"
    );
    assert_eq!(
        to_run(&parse(DEBIAN_SYSLOG)[0], "backup").id,
        r.id,
        "observed run IDs are not stable across re-reads"
    );
    let r2 = to_run(&obs[2], "x");
    assert!(
        r2.status == RunStatus::Observed && r2.exit_code == 0,
        "{r2:?}"
    );
    let m = missed_run("never-ran", "web1", reps[1].missed[0], reference());
    assert!(
        m.status == RunStatus::Skipped
            && m.id != missed_run("never-ran", "web1", reps[1].missed[1], reference()).id
    );
}

// ---- Rust-only checks ----

#[test]
fn ids_match_go() {
    // sha1("web1|1234|1795831201000000000|/usr/local/bin/backup.sh")[:10], as Go computes it.
    let o = &parse(DEBIAN_SYSLOG)[0];
    let r = to_run(o, "backup");
    let key = format!(
        "web1|1234|{}|/usr/local/bin/backup.sh",
        o.time.as_nanosecond()
    );
    let sum = <sha1::Sha1 as sha1::Digest>::digest(key.as_bytes());
    let hex: String = sum[..10].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(r.id, format!("obs-{hex}"));
    assert_eq!(r.id.len(), 4 + 20);
    assert_eq!(r.scheduled, Some(utc(2026, 12, 3, 2, 0, 0)));
    assert_eq!(r.attempt, 1);
    let m = missed_run("j", "h", utc(2026, 12, 3, 2, 0, 0), reference());
    assert!(
        m.reason.starts_with("missed: no CRON line")
            && m.finished == Some(reference())
            && m.attempt == 0
    );
}

#[test]
fn exit_zero_notes_and_mail() {
    let log = "Dec  3 02:00:01 h CRON[7]: (root) CMD (/x)
Dec  3 02:00:02 h CRON[7]: (CRON) error (something odd)
Dec  3 02:00:02 h CRON[7]: (root) MAIL (mailed 10 bytes of output but got status 0x004b)
Dec  3 02:00:02 h CRON[7]: (root) MAIL (mailed fine)
Dec  3 02:00:02 h CRON[7]: (CRON) info (other info)
Dec  3 02:00:03 h CRON[7]: (CRON) error (grandchild #8 failed with exit status 0)
Dec  3 02:00:04 h CRON[9]: (CRON) error (no open run)
Dec  3 02:00:04 h CRON[9]: (root) CMDEND (nothing open)
Dec  3 02:00:04 h CRON[9]: pam_unix(crond:session): session closed for user root
Dec  3 02:00:04 h CRON[7]: (root) WHATEVER (x)
";
    let obs = parse(log);
    assert_eq!(obs.len(), 1);
    let o = &obs[0];
    assert!(o.exit_known && o.exit_code == 0 && !o.failed());
    assert_eq!(
        o.notes,
        vec![
            "cron error: something odd",
            "mailing output failed: mailed 10 bytes of output but got status 0x004b"
        ]
    );
    let r = to_run(o, "x");
    assert_eq!(r.status, RunStatus::Observed);
    assert_eq!(
        r.reason,
        "observed in the cron log; cron error: something odd; mailing output failed: mailed 10 bytes of output but got status 0x004b"
    );
    assert!(r.finished.is_none());
}

#[test]
fn timestamps_edge_cases() {
    let one = |l: &str| parse(&format!("{l} h CRON[1]: (u) CMD (c)\n"));
    // Invalid fields are not cron lines.
    for bad in [
        "Foo  3 02:00:01",
        "Dec 32 02:00:01",
        "Dec  0 02:00:01",
        "Dec  3 24:00:01",
        "Dec  3 02:60:01",
        "Dec  3 02:00:60",
        "2026-13-03T02:00:01Z",
        "2026-02-30T02:00:01Z",
        "2026-12-03T24:00:01Z",
        "2026-12-03T02:00:01+25:00",
        "2026-12-03T02:00:01+0",
        "2026-12-03T02:00:01Zjunk",
        "2026-12-03X02:00:01Z",
        "20x6-12-03T02:00:01Z",
    ] {
        assert!(one(bad).is_empty(), "{bad} accepted");
    }
    let t = |l: &str| one(l)[0].time;
    assert_eq!(t("2026-12-03T02:00:01-05:00"), utc(2026, 12, 3, 7, 0, 1));
    assert_eq!(t("2026-12-03T02:00:01-0530"), utc(2026, 12, 3, 7, 30, 1));
    assert_eq!(t("2026-12-03T2:00:01Z"), utc(2026, 12, 3, 2, 0, 1));
    assert_eq!(t("2026-12-03T02:00:01,5Z").subsec_nanosecond(), 500_000_000);
    assert_eq!(
        t("2026-12-03T02:00:01.1234567891234Z").subsec_nanosecond(),
        123_456_789
    );
    // Feb 29 without a year is normalized like Go's time.Date (2026 is not a leap year).
    assert_eq!(t("Feb 29 02:00:01"), utc(2026, 3, 1, 2, 0, 1));
    // A line with a timestamp but nothing after the host is ignored.
    assert!(parse("Dec  3 02:00:01 hostonly\n").is_empty());
    assert!(parse("Dec  3 02:00:01 h notaproc\n").is_empty());
    assert!(parse("2026-12-03T02:00:01Z\n").is_empty());
    // Local zone layout uses the parser's zone.
    let ny = TimeZone::get("America/New_York").unwrap();
    let obs = parse_log(
        "2026-12-03T02:00:01 h CRON[1]: (u) CMD (c)\n".as_bytes(),
        Some(reference()),
        Some(ny),
    )
    .unwrap();
    assert_eq!(obs[0].time, utc(2026, 12, 3, 7, 0, 1));
    // Default reference and zone work.
    let obs = parse_log(
        "2026-12-03T02:00:01Z h CRON[1]: (u) CMD (c)\r\n".as_bytes(),
        None,
        None,
    )
    .unwrap();
    assert_eq!(obs.len(), 1);
    let mut p = Parser::new(None, None);
    p.feed("Jan  1 00:00:00 h CRON[1]: (u) CMD (c)");
    assert_eq!(p.observed().len(), 1);
    // Huge PIDs clamp like Go's Atoi.
    assert_eq!(
        parse("Dec  3 02:00:01 h CRON[99999999999999999999999]: (u) CMD (c)\n")[0].pid,
        i64::MAX
    );
}

#[test]
fn helpers() {
    assert_eq!(base(""), ".");
    assert_eq!(base("///"), "/");
    assert_eq!(base("cron/"), "cron");
    assert_eq!(base("/usr/sbin/cron"), "cron");
    assert_eq!(unescape("plain"), "plain");
    assert_eq!(unescape("a#011b#0"), "a\tb#0");
    assert_eq!(unescape("#0777"), "?7");
    assert_eq!(unescape("#0x#777"), "#0x\u{fffd}");
    assert_eq!(unescape("#08x#012"), "#08x\n");
    let j = job("a", "u", "c", Some(Arc::new(Never)));
    assert!(format!("{j:?}").contains("<schedule>"));
    let r = JobReport {
        job: j,
        runs: vec![],
        last: None,
        failures: 0,
        missed: vec![],
    };
    assert!(format!("{r:?}").contains("JobReport"));
}

#[test]
fn parse_log_propagates_read_errors() {
    struct Bad;
    impl std::io::Read for Bad {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("boom"))
        }
    }
    assert!(parse_log(std::io::BufReader::new(Bad), None, None).is_err());
    // Invalid UTF-8 is decoded lossily.
    let mut bytes = b"Dec  3 02:00:01 h CRON[1]: (u) CMD (a".to_vec();
    bytes.extend_from_slice(&[0xff, b')', b'\n']);
    let obs = parse_log(&bytes[..], Some(reference()), Some(TimeZone::UTC)).unwrap();
    assert_eq!(obs[0].command, "a\u{fffd}");
}
