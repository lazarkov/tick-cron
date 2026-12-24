//! The Tick control plane (`tickd`) as a library: ingest, heartbeats, the expected-schedule
//! engine, alert routing and delivery, the audit log, and the [`Store`] boundary with an
//! in-memory and a SQLite implementation. Port of the Go package `tick/controlplane`.
//!
//! Integration points:
//! - [`server::router`] builds the axum router for the HTTP JSON API.
//! - [`Engine::evaluate`] must be driven periodically by the caller (tickd's eval loop).
//! - [`cron_adapter::CronNextFire`] is where `tick-cronexpr` plugs in.
#![forbid(unsafe_code)]

pub mod cron_adapter;
pub mod destinations;
pub mod duration;
pub mod email;
pub mod engine;
pub mod memstore;
pub mod notify;
pub mod pagerduty;
pub mod schedule;
pub mod server;
pub mod sqlite;
pub mod store;
pub mod storetest;
#[cfg(test)]
mod testutil;
pub mod ui;

pub use cron_adapter::CronNextFire;
pub use destinations::Destinations;
pub use email::{EmailConfig, EmailNotifier, SmtpSecurity};
pub use engine::{Engine, EngineConfig, EngineError};
pub use memstore::MemStore;
pub use notify::{
    AsyncNotifier, DestinationList, Event, NamedDestination, NopNotifier, Notification, Notifier,
    NotifyError, Retry, RouteInfo, RoutePlan, Router, SlackNotifier, WebhookNotifier,
};
pub use pagerduty::PagerDutyNotifier;
pub use schedule::{NextFire, ScheduleError};
pub use server::{ServerConfig, router};
pub use sqlite::SqliteStore;
pub use store::{JobChange, JobDiff, JobRecord, Store, StoreError};

use jiff::Timestamp;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tick_api::{AlertKind, RunStatus};

/// An injectable time source.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// The wall clock.
pub fn system_clock() -> Clock {
    Arc::new(Timestamp::now)
}

/// A clock that always returns `t`.
pub fn fixed_clock(t: Timestamp) -> Clock {
    Arc::new(move || t)
}

/// The hex SHA-256 under which host tokens are stored.
pub fn hash_token(tok: &str) -> String {
    hex(&Sha256::digest(tok.as_bytes()))
}

/// A random token: `prefix` + 48 hex characters (24 bytes from the OS-seeded CSPRNG).
pub fn new_token(prefix: &str) -> String {
    let b: [u8; 24] = rand::random();
    format!("{prefix}{}", hex(&b))
}

/// `s` made safe for one log line or audit message: control characters (newline, CR, ESC,
/// DEL, C1 ...), Unicode line separators and bidirectional overrides are written as escapes
/// (`\n`, `\x1b`, `\u{202e}`), so text from agents (job names, annotations, IDs) can neither
/// start a forged log line nor carry terminal escape sequences.
pub fn log_safe(s: &str) -> std::borrow::Cow<'_, str> {
    fn bad(c: char) -> bool {
        c.is_control()
            || matches!(
                c,
                '\u{2028}' | '\u{2029}' | '\u{200e}' | '\u{200f}' | '\u{061c}'
            )
            || ('\u{202a}'..='\u{202e}').contains(&c)
            || ('\u{2066}'..='\u{2069}').contains(&c)
    }
    if !s.chars().any(bad) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x80 && bad(c) => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if bad(c) => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// RFC 3339 in UTC with whole seconds, like Go's `time.RFC3339` on a UTC time.
pub fn rfc3339(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// The wire name of a run status.
pub fn status_str(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Started => "started",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::TimedOut => "timed_out",
        RunStatus::Skipped => "skipped",
        RunStatus::Observed => "observed",
    }
}

/// The wire name of an alert kind.
pub fn kind_str(k: AlertKind) -> &'static str {
    match k {
        AlertKind::Failed => "failed",
        AlertKind::Missed => "missed",
        AlertKind::Late => "late",
        AlertKind::TooLong => "too_long",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_hashes() {
        let t = new_token("tkh_");
        assert!(t.starts_with("tkh_") && t.len() == 4 + 48);
        assert_ne!(t, new_token("tkh_"));
        assert_eq!(
            hash_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            rfc3339("2026-03-01T04:00:00.5Z".parse().unwrap()),
            "2026-03-01T04:00:00Z"
        );
        for (s, w) in [
            (RunStatus::Started, "started"),
            (RunStatus::Succeeded, "succeeded"),
            (RunStatus::Failed, "failed"),
            (RunStatus::TimedOut, "timed_out"),
            (RunStatus::Skipped, "skipped"),
            (RunStatus::Observed, "observed"),
        ] {
            assert_eq!(serde_json::to_value(s).unwrap(), w);
            assert_eq!(status_str(s), w);
        }
        for k in [
            AlertKind::Failed,
            AlertKind::Missed,
            AlertKind::Late,
            AlertKind::TooLong,
        ] {
            assert_eq!(serde_json::to_value(k).unwrap(), kind_str(k));
        }
        assert_eq!(fixed_clock(Timestamp::UNIX_EPOCH)(), Timestamp::UNIX_EPOCH);
        assert!(matches!(
            log_safe("job web1:backup"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            log_safe("x\nFORGED level=INFO\r\x1b[31mred\x7f\u{85}\u{202e}\\n\t"),
            "x\\nFORGED level=INFO\\r\\x1b[31mred\\x7f\\u{85}\\u{202e}\\n\\t"
        );
        assert!(system_clock()() > Timestamp::UNIX_EPOCH);
    }
}
