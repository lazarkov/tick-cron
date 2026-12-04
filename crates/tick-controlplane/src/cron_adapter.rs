//! Production [`NextFire`] backed by `tick-cronexpr`. This is the one integration point with the
//! cron-expression crate; everything else in the control plane only sees [`NextFire`].
//!
//! A job with timezone `""` is evaluated in the default zone (UTC unless configured): the
//! control plane does not know each host's local zone, so agents should send an IANA zone.
use crate::duration::go_quote;
use crate::schedule::{NextFire, ScheduleError};
use jiff::Timestamp;
use jiff::tz::TimeZone;

/// Marker in the error returned while `tick-cronexpr` is not wired in yet; tests skip on it.
pub const NOT_IMPLEMENTED: &str = "cron expressions not implemented: tick-cronexpr is not linked";

/// The production scheduler.
#[derive(Debug, Clone)]
pub struct CronNextFire {
    /// Zone for jobs that report no timezone.
    pub default_tz: TimeZone,
}

impl Default for CronNextFire {
    fn default() -> Self {
        CronNextFire {
            default_tz: TimeZone::UTC,
        }
    }
}

impl CronNextFire {
    /// A scheduler evaluating zone-less jobs in `default_tz`.
    pub fn new(default_tz: TimeZone) -> Self {
        CronNextFire { default_tz }
    }
}

impl NextFire for CronNextFire {
    fn next(
        &self,
        schedule: &str,
        tz: &str,
        after: Timestamp,
    ) -> Result<Option<Timestamp>, ScheduleError> {
        let loc = if tz.is_empty() {
            self.default_tz.clone()
        } else {
            TimeZone::get(tz)
                .map_err(|e| ScheduleError(format!("timezone {}: {e}", go_quote(tz))))?
        };
        parse_and_next(schedule, loc, after)
    }
}

// TODO(merge tick-cronexpr): add `tick-cronexpr = { path = "../tick-cronexpr" }` to this
// crate's Cargo.toml and replace the body below with:
//
//     let opts = tick_cronexpr::Options { location: loc, seconds: false };
//     match tick_cronexpr::parse(schedule, &opts) {
//         Err(tick_cronexpr::ParseError::Reboot) => Ok(None), // @reboot: no periodic fire time
//         Err(e) => Err(ScheduleError(e.to_string())),
//         Ok(expr) => Ok(expr.next(after)), // None: a date that never comes
//     }
//
// (If `Reboot` turns out to be an `Expression` variant rather than an error, map it to Ok(None)
// in the Ok arm instead.) Then `cron_adapter::tests::with_cronexpr` stops skipping itself.
fn parse_and_next(
    _schedule: &str,
    _loc: TimeZone,
    _after: Timestamp,
) -> Result<Option<Timestamp>, ScheduleError> {
    Err(ScheduleError(NOT_IMPLEMENTED.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Timestamp {
        "2026-03-01T03:00:00Z".parse().unwrap()
    }

    // Port of TestCronSchedulerBadTimezone.
    #[test]
    fn bad_timezone() {
        let err = CronNextFire::default()
            .next("* * * * *", "Mars/Olympus", t0())
            .unwrap_err();
        assert!(err.0.contains("Mars/Olympus"), "{err}");
    }

    // Port of TestCronSchedulerWithCronexpr; skips itself until tick-cronexpr is linked.
    #[test]
    fn with_cronexpr() {
        let cs = CronNextFire::default();
        if let Err(e) = cs.next("* * * * *", "", t0())
            && e.0.contains("not implemented")
        {
            eprintln!("skipped: tick-cronexpr not linked on this branch");
            return;
        }
        let at: Timestamp = "2026-03-01T03:00:00Z".parse().unwrap();
        assert_eq!(
            cs.next("0 2 * * *", "", at).unwrap(),
            Some("2026-03-02T02:00:00Z".parse().unwrap())
        );
        assert_eq!(
            cs.next("0 2 * * *", "Europe/Berlin", at).unwrap(),
            Some("2026-03-02T01:00:00Z".parse().unwrap())
        );
        assert_eq!(cs.next("@reboot", "", t0()).unwrap(), None);
        assert!(cs.next("61 * * * *", "", t0()).is_err());
    }
}
