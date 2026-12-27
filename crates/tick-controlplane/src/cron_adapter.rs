//! Production [`NextFire`] backed by `tick-cronexpr`, the only place the control plane uses
//! the cron-expression crate; everything else only sees [`NextFire`].
//!
//! A job with timezone `""` is evaluated in the default zone (UTC unless configured): the
//! control plane does not know each host's local zone, so agents should send an IANA zone.
use crate::duration::go_quote;
use crate::schedule::{NextFire, ScheduleError};
use jiff::Timestamp;
use jiff::tz::TimeZone;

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
        } else if tz == "UTC" || tz == "Etc/UTC" {
            // Needs no time zone database (Alpine and minimal containers ship none).
            TimeZone::UTC
        } else {
            TimeZone::get(tz)
                .map_err(|e| ScheduleError(format!("timezone {}: {e}", go_quote(tz))))?
        };
        parse_and_next(schedule, loc, after)
    }
}

fn parse_and_next(
    schedule: &str,
    loc: TimeZone,
    after: Timestamp,
) -> Result<Option<Timestamp>, ScheduleError> {
    // Go's default options: an optional seconds field is accepted.
    match tick_cronexpr::parse(schedule, &tick_cronexpr::Options::in_zone(loc)) {
        Err(e) if e.is_reboot() => Ok(None), // @reboot: no periodic fire time
        Err(e) => Err(ScheduleError(e.to_string())),
        Ok(expr) => Ok(expr.next(after)), // None: a date that never comes
    }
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

    // Port of TestCronSchedulerWithCronexpr.
    #[test]
    fn with_cronexpr() {
        let cs = CronNextFire::default();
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
