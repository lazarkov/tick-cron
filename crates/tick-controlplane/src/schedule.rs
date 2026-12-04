//! The schedule boundary: how the engine learns a job's next fire time.
use jiff::Timestamp;

/// Why a schedule's next fire time could not be computed (bad expression or timezone).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ScheduleError(pub String);

/// Computes the next expected fire time of a schedule expression.
///
/// `next` returns the first fire time strictly after `after`. `tz` is an IANA zone name;
/// `""` means the implementation's default. `Ok(None)` marks a schedule without periodic fire
/// times (e.g. `@reboot`, or a date that never comes), which the engine silently skips.
pub trait NextFire: Send + Sync {
    fn next(
        &self,
        schedule: &str,
        tz: &str,
        after: Timestamp,
    ) -> Result<Option<Timestamp>, ScheduleError>;
}

impl<F> NextFire for F
where
    F: Fn(&str, &str, Timestamp) -> Result<Option<Timestamp>, ScheduleError> + Send + Sync,
{
    fn next(
        &self,
        schedule: &str,
        tz: &str,
        after: Timestamp,
    ) -> Result<Option<Timestamp>, ScheduleError> {
        self(schedule, tz, after)
    }
}

/// Test-only scheduler for simple expressions: `every <go duration>` fires on multiples of the
/// duration since the Unix epoch, `@reboot` has no fire time, anything else is an error.
#[cfg(test)]
pub(crate) fn every_sched(
    schedule: &str,
    _tz: &str,
    after: Timestamp,
) -> Result<Option<Timestamp>, ScheduleError> {
    if schedule == "@reboot" {
        return Ok(None);
    }
    let rest = schedule
        .strip_prefix("every ")
        .ok_or_else(|| ScheduleError(format!("fake: unsupported schedule {schedule}")))?;
    let d = crate::duration::parse_go_duration(rest).map_err(|e| ScheduleError(e.to_string()))?;
    let (n, step) = (after.as_nanosecond(), d.as_nanos());
    let next = n.div_euclid(step) * step + step;
    Ok(Some(Timestamp::from_nanosecond(next).unwrap()))
}
