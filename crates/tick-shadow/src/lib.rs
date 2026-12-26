//! tick's zero-edit mode: reads the CRON lines that cron already writes to syslog or the
//! journal, turns them into observed runs, matches them to crontab entries, and finds fire
//! times that never ran, without executing anything or touching the crontab.
//! Port of the Go package `internal/shadow`.
//!
//! Recognized log formats:
//! - Debian/Ubuntu (vixie cron):  `Dec  3 02:00:01 web1 CRON[1234]: (root) CMD (/usr/local/bin/backup.sh)`
//! - RHEL/Fedora (cronie):        `Dec  3 02:00:01 web1 CROND[1234]: (root) CMD (/usr/local/bin/backup.sh)`
//! - old Debian:                  `... /USR/SBIN/CRON[1234]: (root) CMD (...)`
//! - rsyslog high precision:      `2026-12-03T02:00:01.123456+00:00 web1 CRON[1234]: ...`
//! - journalctl -o short-iso:     `2026-12-03T02:00:01+0000 web1 CRON[1234]: ...`
//! - journalctl (short):          `Dec 03 02:00:01 web1 CRON[1234]: ...`
//! - busybox crond:               `... crond[99]: USER root pid 1234 cmd /usr/bin/foo`
//!
//! Besides CMD lines, the parser uses what cron logs about the same child PID: Debian's
//! `(CRON) error (grandchild #N failed with exit status S)` gives the exit status,
//! `pam_unix(cron:session): session closed` and cronie's `CMDEND` give the end time, and
//! `(CRON) info (No MTA installed, discarding output)` notes that output was lost.
#![forbid(unsafe_code)]

mod matching;
mod parse;

pub use matching::{
    Job, JobReport, Schedule, analyze, match_runs, missed_fires, missed_run, to_run,
};
pub use parse::{Observed, Parser, parse_log};

use jiff::Timestamp;

/// Truncates `t` down to a multiple of `unit_nanos` since the Unix epoch (Go's `Time.Truncate`
/// for units that divide a minute).
pub(crate) fn truncate(t: Timestamp, unit_nanos: i128) -> Timestamp {
    let n = t.as_nanosecond();
    Timestamp::from_nanosecond(n - n.rem_euclid(unit_nanos)).unwrap_or(t)
}

#[cfg(test)]
mod tests;
