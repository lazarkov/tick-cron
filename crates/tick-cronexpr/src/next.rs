//! Next and Prev, with cronie's DST rules. All arithmetic is on whole seconds: instants are
//! Unix seconds, and wall-clock readings are "UTC-represented" seconds (the instant plus
//! the UTC offset), so that calendar arithmetic is free of DST.

use jiff::Timestamp;

use crate::{Expression, has};

/// Bounds the search for the next fire time. The longest legitimate gap is 8 years
/// ("0 0 29 2 *" across a non-leap century year such as 2100).
const SEARCH_YEARS: i64 = 10;
/// The largest UTC-offset change treated as a DST transition.
const MAX_DST_SHIFT: i64 = 3 * 60 * 60;

/// The whole seconds of `t`, rounded down (also for instants before 1970).
pub(crate) fn floor_secs(t: Timestamp) -> i64 {
    t.as_second() - i64::from(t.subsec_nanosecond() < 0)
}

fn ts(s: i64) -> Option<Timestamp> {
    Timestamp::from_second(s).ok()
}

fn min_secs() -> i64 {
    Timestamp::MIN.as_second() + 1
}

fn max_secs() -> i64 {
    Timestamp::MAX.as_second()
}

/// A broken-down UTC-represented wall time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Civil {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub min: u32,
    pub sec: u32,
    /// 0 = Sunday.
    pub weekday: u32,
}

impl Civil {
    pub(crate) fn from_secs(w: i64) -> Civil {
        let days = w.div_euclid(86400);
        let sod = w.rem_euclid(86400) as u32;
        let (year, month, day) = civil_from_days(days);
        Civil {
            year,
            month,
            day,
            hour: sod / 3600,
            min: sod / 60 % 60,
            sec: sod % 60,
            weekday: (days + 4).rem_euclid(7) as u32,
        }
    }
}

/// Howard Hinnant's civil_from_days: days since 1970-01-01 to (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// days_from_civil for a valid month (1-12) and day 1.
fn days_from_civil(y: i64, m: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Like Go's time.Date in UTC: out-of-range months, days, hours, minutes and seconds
/// are normalized (month 13 is January of the next year, day 32 rolls over, ...).
pub(crate) fn date(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    let y = y + (mo - 1).div_euclid(12);
    let mo = (mo - 1).rem_euclid(12) + 1;
    (days_from_civil(y, mo) + d - 1) * 86400 + h * 3600 + mi * 60 + s
}

/// Go's AddDate(years, 0, 0) on a UTC-represented time.
fn add_years(t: i64, years: i64) -> i64 {
    let c = Civil::from_secs(t);
    date(
        c.year + years,
        i64::from(c.month),
        i64::from(c.day),
        i64::from(c.hour),
        i64::from(c.min),
        i64::from(c.sec),
    )
}

/// The smallest set bit >= from, if any.
fn next_bit(set: u64, from: u32) -> Option<u32> {
    if from >= 64 {
        return None;
    }
    let rest = set >> from;
    (rest != 0).then(|| from + rest.trailing_zeros())
}

impl Expression {
    fn offset_at(&self, s: i64) -> i64 {
        ts(s).map_or(0, |t| i64::from(self.loc.to_offset(t).seconds()))
    }

    /// The zone period containing instant `s`: the last transition at or before `s` and
    /// the first transition after it (Go's Time.ZoneBounds).
    fn zone_bounds(&self, s: i64) -> (Option<i64>, Option<i64>) {
        let start = ts(s.saturating_add(1).min(max_secs()))
            .and_then(|t| self.loc.preceding(t).next())
            .map(|tr| tr.timestamp().as_second())
            .filter(|&st| st <= s);
        let end = ts(s)
            .and_then(|t| self.loc.following(t).next())
            .map(|tr| tr.timestamp().as_second());
        (start, end)
    }

    /// Returns the first fire time strictly after `after`, applying cronie's DST rules
    /// (see the crate documentation). It returns `None` if nothing matches within ten
    /// years.
    pub fn next(&self, after: Timestamp) -> Option<Timestamp> {
        self.next_secs(floor_secs(after)).and_then(ts)
    }

    fn next_secs(&self, after: i64) -> Option<i64> {
        let mut from = after.checked_add(1)?;
        if from > max_secs() {
            return None;
        }
        let deadline = add_years(from, SEARCH_YEARS).min(max_secs() + 1);
        let fixed = self.fixed_time();
        while from < deadline {
            let off = self.offset_at(from);
            let (seg_start, seg_end) = self.zone_bounds(from);
            let prev_off = seg_start.map(|st| self.offset_at(st - 1));

            if let (Some(st), Some(prev_off)) = (seg_start, prev_off) {
                // Spring forward: a fixed-time job scheduled inside the skipped wall-clock
                // interval fires once, at the instant of the jump.
                let gap = off - prev_off;
                if fixed
                    && st == from
                    && gap > 0
                    && gap <= MAX_DST_SHIFT
                    && self.civil_next(st + prev_off, st + off).is_some()
                {
                    return Some(st);
                }
            }

            // Fall back: wall times before dup_until already happened in the previous
            // segment; fixed-time jobs do not fire twice.
            let mut dup_until = i64::MIN;
            if let (true, Some(st), Some(prev_off)) = (fixed, seg_start, prev_off) {
                let shift = prev_off - off;
                if shift > 0 && shift <= MAX_DST_SHIFT {
                    dup_until = st + prev_off;
                }
            }

            let end = seg_end.map_or(deadline, |e| e.min(deadline));
            let (mut w_from, w_end) = (from + off, end + off);
            while let Some(w) = self.civil_next(w_from, w_end) {
                if w < dup_until {
                    w_from = dup_until;
                    continue;
                }
                return Some(w - off);
            }
            if end >= deadline {
                break;
            }
            from = end;
        }
        None
    }

    /// Returns the latest fire time strictly before `before` (`None` if there is none
    /// within about ten years). It is defined in terms of [`Expression::next`], so it
    /// agrees with its DST behaviour: `next(prev(t)) >= t` whenever `prev(t)` is some.
    pub fn prev(&self, before: Timestamp) -> Option<Timestamp> {
        // fires(s) reports whether some fire time lies in (s, before).
        let fires = |s: i64| self.next_secs(s).and_then(ts).is_some_and(|n| n < before);
        // fires(hi) is false: next(hi) > hi >= floor(before), and fires are whole seconds.
        let mut hi = floor_secs(before);
        if before.subsec_nanosecond() != 0 {
            hi += 1; // still false: next(ceil before) > before
        }
        let limit = SEARCH_YEARS * 366 * 24 * 3600;
        let mut w = 1i64;
        while w <= limit {
            let lo = hi - w;
            if lo < min_secs() {
                return None;
            }
            if !fires(lo) {
                hi = lo; // (lo, before) has no fire; keep searching further back
                w *= 4;
                continue;
            }
            // Invariant: fires(lo) && !fires(hi). Find the largest s with fires(s).
            let mut lo = lo;
            while hi - lo > 1 {
                let mid = lo + (hi - lo) / 2;
                if fires(mid) {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            return self.next_secs(lo).and_then(ts);
        }
        None
    }

    /// Finds the first wall-clock time in [from, limit) that matches every field. Both
    /// bounds are UTC-represented wall times.
    pub(crate) fn civil_next(&self, from: i64, limit: i64) -> Option<i64> {
        let mut t = from;
        while t < limit {
            let c = Civil::from_secs(t);
            let (y, mo, d) = (c.year, i64::from(c.month), i64::from(c.day));
            if !has(self.month, c.month) {
                t = date(y, mo + 1, 1, 0, 0, 0);
                continue;
            }
            if !self.day_match(c.day, c.weekday) {
                t = date(y, mo, d + 1, 0, 0, 0);
                continue;
            }
            let h = c.hour;
            let Some(nh) = next_bit(self.hour, h) else {
                t = date(y, mo, d + 1, 0, 0, 0);
                continue;
            };
            if nh != h {
                t = date(y, mo, d, i64::from(nh), 0, 0);
                continue;
            }
            let m = c.min;
            let Some(nm) = next_bit(self.min, m) else {
                t = date(y, mo, d, i64::from(h) + 1, 0, 0);
                continue;
            };
            if nm != m {
                t = date(y, mo, d, i64::from(h), i64::from(nm), 0);
                continue;
            }
            let Some(ns) = next_bit(self.sec, c.sec) else {
                t = date(y, mo, d, i64::from(h), i64::from(m) + 1, 0);
                continue;
            };
            t = date(y, mo, d, i64::from(h), i64::from(m), i64::from(ns));
            return (t < limit).then_some(t);
        }
        None
    }
}

/// The UTC-represented wall time of instant `t` in the expression's zone (for tests).
#[cfg(test)]
pub(crate) fn wall_of(e: &Expression, t: i64) -> i64 {
    t + e.offset_at(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for days in [
            -800_000i64,
            -719_468,
            -1,
            0,
            1,
            365,
            10_957,
            47_482,
            2_932_896,
        ] {
            let c = Civil::from_secs(days * 86400);
            assert_eq!(
                date(c.year, i64::from(c.month), i64::from(c.day), 0, 0, 0),
                days * 86400
            );
        }
        assert_eq!(Civil::from_secs(0).weekday, 4);
        assert_eq!(date(2026, 13, 1, 0, 0, 0), date(2027, 1, 1, 0, 0, 0));
        assert_eq!(date(2026, 0, 1, 0, 0, 0), date(2025, 12, 1, 0, 0, 0));
        assert_eq!(date(2026, 2, 29, 0, 0, 0), date(2026, 3, 1, 0, 0, 0));
        assert_eq!(
            add_years(date(2028, 2, 29, 1, 2, 3), 10),
            date(2038, 3, 1, 1, 2, 3)
        );
        assert_eq!(next_bit(u64::MAX, 64), None);
        assert_eq!(next_bit(0b1000, 1), Some(3));
    }

    #[test]
    fn floor_secs_rounds_down() {
        let t = Timestamp::new(-1, -500_000_000).unwrap();
        assert_eq!(floor_secs(t), -2);
        assert_eq!(floor_secs(Timestamp::new(1, 500_000_000).unwrap()), 1);
    }

    #[test]
    fn range_limits() {
        let e = crate::parse(
            "* * * * *",
            &crate::Options::in_zone(jiff::tz::TimeZone::UTC),
        )
        .unwrap();
        assert_eq!(e.next(Timestamp::MAX), None);
        assert_eq!(e.prev(Timestamp::MIN), None);
        let e = crate::parse(
            "0 0 1 1 *",
            &crate::Options::in_zone(jiff::tz::TimeZone::UTC),
        )
        .unwrap();
        let near_max = Timestamp::MAX.as_second() - 30;
        assert_eq!(e.next(Timestamp::from_second(near_max).unwrap()), None);
        assert_eq!(
            e.prev(Timestamp::from_second(Timestamp::MIN.as_second() + 86400).unwrap()),
            None
        );
    }
}
