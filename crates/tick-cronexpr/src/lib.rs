//! Cron schedule expressions compatible with cronie/vixie cron, plus the optional leading
//! seconds field used by app-level cron libraries. This is a port of tick's Go package
//! `internal/cronexpr`, and behaves identically.
//!
//! # Syntax
//!
//! An expression has five fields, "minute hour day-of-month month day-of-week", or six
//! with a leading seconds field. Each field is a comma-separated list of elements:
//!
//! | element | meaning                         |
//! |---------|---------------------------------|
//! | `*`     | every value                     |
//! | `a`     | a single value                  |
//! | `a-b`   | inclusive range                 |
//! | `*/n`   | every n-th value of the range   |
//! | `a-b/n` | every n-th value in a-b         |
//! | `a/n`   | every n-th value from a to the field maximum |
//!
//! Months (jan-dec) and days of the week (sun-sat) may be given as case-insensitive
//! three-letter names, also inside ranges. Day-of-week 0 and 7 are both Sunday. `?` is
//! accepted in the day-of-month and day-of-week fields as a synonym for `*`
//! (Spring/Quartz habit). The keywords in [`KEYWORDS`] are accepted (lowercase only, like
//! cronie); `@reboot` parses to [`ParseError::Reboot`] because it has no periodic fire
//! times.
//!
//! Rejected on purpose (with a descriptive [`ParseError`]): reversed ranges such as
//! "18-06" (cronie would silently never match some of them), step 0, cronie's random `~`
//! ranges, Quartz `L`, `W` and `#`, and full day names such as "monday" (cronie only knows
//! three-letter names).
//!
//! # Day matching
//!
//! Cronie's day rule applies: when either the day-of-month or the day-of-week field
//! starts with `*` (or `?`), a day must match both fields; when both are restricted, a day
//! matches if it matches either one. So "0 0 1-7 * 1" fires on the first seven days of the
//! month AND on every Monday, while "0 0 */2 * 1" fires only on Mondays that fall on odd
//! days.
//!
//! # Time zones and DST
//!
//! Schedules are evaluated against wall-clock time in [`Options::location`] (default:
//! [`local`], the equivalent of Go's `time.Local`), and follow cronie's daylight-saving behaviour. Cronie distinguishes
//! "wildcard" jobs, whose minute or hour field starts with `*`, from "fixed-time" jobs,
//! whose minute and hour fields are both explicit:
//!
//! - Skipped wall time (spring forward): a fixed-time job scheduled inside the gap fires
//!   once, at the instant of the jump (e.g. "30 2 * * *" in America/New_York on the
//!   spring-forward day fires at 03:00 EDT). Wildcard jobs do not catch up; they continue
//!   on their normal pattern after the jump ("30 * * * *" next fires at 03:30).
//! - Repeated wall time (fall back): a fixed-time job fires only in the first occurrence
//!   of the repeated hour. Wildcard jobs keep their interval and fire in both occurrences
//!   ("*/30 * * * *" fires at 01:00 and 01:30 EDT, then again at 01:00 and 01:30 EST).
//!
//! Cronie applies this special handling only to clock jumps of up to a few hours; tick
//! applies it to offset changes of at most 3 hours (every real DST rule is within that).
//! Larger offset changes (e.g. a zone switching sides of the date line) are treated as
//! plain wall-clock discontinuities: skipped times are skipped, repeated times repeat.
//! The seconds field does not affect the wildcard/fixed classification.
//!
//! [`Expression::next`] searches at most ten years ahead and returns `None` when nothing
//! matches in that span (for example "0 0 30 2 *").
#![forbid(unsafe_code)]

use std::fmt;

use jiff::tz::TimeZone;

mod describe;
#[doc(hidden)]
pub mod gofmt;
mod next;
mod tz;

pub use tz::{LocationError, load_location, local};

/// Parsing options.
#[derive(Debug, Clone)]
pub struct Options {
    /// The time zone the schedule is evaluated in. Default: [`local`].
    pub location: TimeZone,
    /// Accept an optional leading seconds field (6 fields). Default: true.
    pub seconds: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            location: local(),
            seconds: true,
        }
    }
}

impl Options {
    /// Options evaluating in `location`, with seconds allowed.
    pub fn in_zone(location: TimeZone) -> Self {
        Options {
            location,
            seconds: true,
        }
    }
}

/// Why an expression was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// "@reboot", which parses fine but has no periodic fire times.
    Reboot,
    /// The expression is invalid.
    Invalid {
        /// The whole expression as given.
        expr: String,
        /// "second", "minute", "hour", "day-of-month", "month" or "day-of-week";
        /// `None` when the problem is the expression as a whole.
        field: Option<&'static str>,
        /// The offending text (a field or list element); may be empty.
        value: String,
        /// Short human-readable reason, stable enough to group by.
        reason: String,
    },
}

impl ParseError {
    /// Reports whether this is [`ParseError::Reboot`].
    pub fn is_reboot(&self) -> bool {
        matches!(self, ParseError::Reboot)
    }
    /// The field the problem is in (`None` for the whole expression and for @reboot).
    pub fn field(&self) -> Option<&'static str> {
        match self {
            ParseError::Invalid { field, .. } => *field,
            ParseError::Reboot => None,
        }
    }
    /// The offending text ("" for @reboot).
    pub fn value(&self) -> &str {
        match self {
            ParseError::Invalid { value, .. } => value,
            ParseError::Reboot => "",
        }
    }
    /// The reason, without the "cronexpr: " prefix that [`fmt::Display`] adds.
    pub fn reason(&self) -> &str {
        match self {
            ParseError::Invalid { reason, .. } => reason,
            ParseError::Reboot => "@reboot has no periodic schedule",
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::Invalid {
                field: Some(field),
                value,
                reason,
                ..
            } => {
                write!(
                    f,
                    "cronexpr: {field} field {}: {reason}",
                    gofmt::quote(value)
                )
            }
            _ => write!(f, "cronexpr: {}", self.reason()),
        }
    }
}

impl std::error::Error for ParseError {}

/// Each periodic @keyword and its 5-field equivalent.
pub const KEYWORDS: &[(&str, &str)] = &[
    ("@yearly", "0 0 1 1 *"),
    ("@annually", "0 0 1 1 *"),
    ("@monthly", "0 0 1 * *"),
    ("@weekly", "0 0 * * 0"),
    ("@daily", "0 0 * * *"),
    ("@midnight", "0 0 * * *"),
    ("@hourly", "0 * * * *"),
];

fn keyword(s: &str) -> Option<&'static str> {
    KEYWORDS.iter().find(|(k, _)| *k == s).map(|(_, v)| *v)
}

/// A parsed schedule.
#[derive(Debug, Clone)]
pub struct Expression {
    src: String,
    has_seconds: bool,
    pub(crate) sec: u64,
    pub(crate) min: u64,
    pub(crate) hour: u64,
    pub(crate) dom: u64,
    pub(crate) month: u64,
    pub(crate) dow: u64,
    /// The field starts with * or ? (cronie DOM_STAR/DOW_STAR).
    dom_star: bool,
    dow_star: bool,
    /// cronie MIN_STAR/HR_STAR: decides DST handling.
    min_star: bool,
    hour_star: bool,
    pub(crate) loc: TimeZone,
}

/// Parses `expr` (5 or 6 fields, or an @keyword).
pub fn parse(expr: &str, opts: &Options) -> Result<Expression, ParseError> {
    parse_with(expr, opts, false)
}

fn perr(expr: &str, reason: String) -> ParseError {
    ParseError::Invalid {
        expr: expr.to_string(),
        field: None,
        value: String::new(),
        reason,
    }
}

pub(crate) fn parse_with(
    expr: &str,
    opts: &Options,
    require_seconds: bool,
) -> Result<Expression, ParseError> {
    let mut s = expr.trim_matches(gofmt::is_space);
    if s.is_empty() {
        return Err(perr(expr, "empty expression".into()));
    }
    let mut kw = None;
    if s.starts_with('@') {
        if s.contains([' ', '\t']) {
            let first = s
                .split(gofmt::is_space)
                .find(|f| !f.is_empty())
                .unwrap_or("");
            return Err(perr(
                expr,
                format!("unexpected text after keyword {}", gofmt::quote(first)),
            ));
        }
        if s == "@reboot" {
            return Err(ParseError::Reboot);
        }
        let Some(def) = keyword(s) else {
            let lower = gofmt::to_lower(s);
            if lower == "@reboot" || keyword(&lower).is_some() {
                return Err(perr(
                    expr,
                    format!(
                        "unknown keyword {} (keywords are lowercase)",
                        gofmt::quote(s)
                    ),
                ));
            }
            return Err(perr(expr, format!("unknown keyword {}", gofmt::quote(s))));
        };
        kw = Some(s);
        s = def;
    }
    let f: Vec<&str> = s.split(gofmt::is_space).filter(|f| !f.is_empty()).collect();
    let (raw, has_seconds): ([&str; 6], bool) = match f.len() {
        5 => {
            if require_seconds && kw.is_none() {
                return Err(perr(expr, "expected 6 fields (with seconds), got 5".into()));
            }
            (["0", f[0], f[1], f[2], f[3], f[4]], false)
        }
        6 => {
            if !opts.seconds {
                return Err(perr(
                    expr,
                    "expected 5 fields, got 6 (seconds field not allowed)".into(),
                ));
            }
            ([f[0], f[1], f[2], f[3], f[4], f[5]], true)
        }
        n if opts.seconds => {
            return Err(perr(
                expr,
                format!("expected 5 fields (or 6 with seconds), got {n}"),
            ));
        }
        n => return Err(perr(expr, format!("expected 5 fields, got {n}"))),
    };
    let (sec, _) = parse_field(expr, &SECOND, raw[0])?;
    let (min, min_star) = parse_field(expr, &MINUTE, raw[1])?;
    let (hour, hour_star) = parse_field(expr, &HOUR, raw[2])?;
    let (dom, dom_star) = parse_field(expr, &DOM, raw[3])?;
    let (month, _) = parse_field(expr, &MONTH, raw[4])?;
    let (dow, dow_star) = parse_field(expr, &DOW, raw[5])?;
    Ok(Expression {
        src: kw.map_or_else(|| f.join(" "), str::to_string),
        has_seconds,
        sec,
        min,
        hour,
        dom,
        month,
        dow,
        dom_star,
        dow_star,
        min_star,
        hour_star,
        loc: opts.location.clone(),
    })
}

pub(crate) struct FieldSpec {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [(&'static str, u32)],
    allow_ques: bool,
}

const MONTH_NAMES: &[(&str, u32)] = &[
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];
const DAY_NAMES: &[(&str, u32)] = &[
    ("sun", 0),
    ("mon", 1),
    ("tue", 2),
    ("wed", 3),
    ("thu", 4),
    ("fri", 5),
    ("sat", 6),
];

const SECOND: FieldSpec = FieldSpec {
    name: "second",
    min: 0,
    max: 59,
    names: &[],
    allow_ques: false,
};
const MINUTE: FieldSpec = FieldSpec {
    name: "minute",
    min: 0,
    max: 59,
    names: &[],
    allow_ques: false,
};
const HOUR: FieldSpec = FieldSpec {
    name: "hour",
    min: 0,
    max: 23,
    names: &[],
    allow_ques: false,
};
const DOM: FieldSpec = FieldSpec {
    name: "day-of-month",
    min: 1,
    max: 31,
    names: &[],
    allow_ques: true,
};
const MONTH: FieldSpec = FieldSpec {
    name: "month",
    min: 1,
    max: 12,
    names: MONTH_NAMES,
    allow_ques: false,
};
const DOW: FieldSpec = FieldSpec {
    name: "day-of-week",
    min: 0,
    max: 7,
    names: DAY_NAMES,
    allow_ques: true,
};

pub(crate) fn lookup_name(names: &[(&str, u32)], s: &str) -> Option<u32> {
    let lower = gofmt::to_lower(s);
    names.iter().find(|(n, _)| *n == lower).map(|(_, v)| *v)
}

/// Returns the bit set for one field and whether it starts with "*" (or "?").
fn parse_field(expr: &str, spec: &FieldSpec, field: &str) -> Result<(u64, bool), ParseError> {
    let fail = |value: &str, reason: String| ParseError::Invalid {
        expr: expr.to_string(),
        field: Some(spec.name),
        value: value.to_string(),
        reason,
    };
    if field.contains('~') {
        return Err(fail(field, "random ranges (~) are not supported".into()));
    }
    if field.contains('#') {
        return Err(fail(
            field,
            "Quartz-style '#' (nth weekday) is not supported".into(),
        ));
    }
    let star = field.starts_with('*') || (spec.allow_ques && field.starts_with('?'));
    let mut set = 0u64;
    for part in field.split(',') {
        if part.is_empty() {
            return Err(fail(field, "empty list element".into()));
        }
        let (rng, step_str) = match part.split_once('/') {
            Some((r, s)) => (r, Some(s)),
            None => (part, None),
        };
        let (lo, hi) = if rng == "*" || (spec.allow_ques && rng == "?") {
            (spec.min, spec.max)
        } else if rng == "?" {
            return Err(fail(
                part,
                "'?' is only allowed in the day-of-month and day-of-week fields".into(),
            ));
        } else {
            let (a, b) = match rng.split_once('-') {
                Some((a, b)) => (a, Some(b)),
                None => (rng, None),
            };
            let lo = parse_value(spec, a).map_err(|r| fail(part, r))?;
            match b {
                Some(b) => {
                    let hi = parse_value(spec, b).map_err(|r| fail(part, r))?;
                    if lo > hi {
                        return Err(fail(
                            part,
                            format!(
                                "range {rng} is reversed: cron does not wrap ranges (write {lo}-{},{}-{hi})",
                                spec.max, spec.min
                            ),
                        ));
                    }
                    (lo, hi)
                }
                None if step_str.is_some() => (lo, spec.max),
                None => (lo, lo),
            }
        };
        let mut step = 1;
        if let Some(step_str) = step_str {
            let Some(n) = parse_digits(step_str) else {
                return Err(fail(
                    part,
                    format!("invalid step {}", gofmt::quote(step_str)),
                ));
            };
            if n == 0 {
                return Err(fail(part, "step must be at least 1".into()));
            }
            step = n;
        }
        let mut v = lo;
        while v <= hi {
            set |= 1 << v;
            v += step;
        }
    }
    if spec.name == DOW.name && set & (1 << 7) != 0 {
        set = set & !(1 << 7) | 1; // 7 is Sunday, like 0
    }
    Ok((set, star))
}

fn parse_value(spec: &FieldSpec, s: &str) -> Result<u32, String> {
    if s.is_empty() {
        return Err("missing value".into());
    }
    if let Some(n) = parse_digits(s) {
        if n < spec.min || n > spec.max {
            return Err(format!("value {s} out of range {}-{}", spec.min, spec.max));
        }
        return Ok(n);
    }
    if s.as_bytes()[0].is_ascii_digit() {
        if s.ends_with('W') || s.ends_with('L') {
            return Err("Quartz-style L/W is not supported".into());
        }
        return Err(format!("invalid number {}", gofmt::quote(s)));
    }
    if s == "L" || s == "LW" {
        return Err("Quartz-style L/W is not supported".into());
    }
    if spec.names.is_empty() {
        return Err(format!("invalid value {}", gofmt::quote(s)));
    }
    if let Some(v) = lookup_name(spec.names, s) {
        return Ok(v);
    }
    if s.len() > 3
        && let Some(prefix) = s.get(..3)
        && lookup_name(spec.names, prefix).is_some()
    {
        return Err(format!(
            "unknown name {} (use three-letter names such as {})",
            gofmt::quote(s),
            gofmt::quote(&gofmt::to_lower(prefix))
        ));
    }
    Err(format!("unknown name {}", gofmt::quote(s)))
}

/// Parses a non-empty run of at most six ASCII digits.
pub(crate) fn parse_digits(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 6 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

pub(crate) fn has(set: u64, v: u32) -> bool {
    set & (1 << v) != 0
}

impl fmt::Display for Expression {
    /// The normalized expression: the keyword as written, or the fields separated by
    /// single spaces (5 or 6 fields, as written).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.src)
    }
}

impl Expression {
    /// The normalized expression (same as [`fmt::Display`]).
    pub fn as_str(&self) -> &str {
        &self.src
    }

    /// Reports whether the expression was written with a seconds field.
    pub fn has_seconds(&self) -> bool {
        self.has_seconds
    }

    /// The time zone the schedule is evaluated in.
    pub fn location(&self) -> &TimeZone {
        &self.loc
    }

    /// Reports whether cronie would treat the job as fixed-time for DST purposes: both the
    /// minute and the hour field are explicit (neither starts with "*").
    pub fn fixed_time(&self) -> bool {
        !self.min_star && !self.hour_star
    }

    /// Reports whether the wall-clock time of `t` (in the schedule's location) matches
    /// every field. It ignores the DST rules that [`Expression::next`] applies.
    pub fn matches(&self, t: jiff::Timestamp) -> bool {
        let off = self.loc.to_offset(t).seconds() as i64;
        self.wall_matches(next::floor_secs(t) + off)
    }

    /// Matches a UTC-represented wall time (seconds).
    pub(crate) fn wall_matches(&self, w: i64) -> bool {
        let c = next::Civil::from_secs(w);
        has(self.sec, c.sec)
            && has(self.min, c.min)
            && has(self.hour, c.hour)
            && has(self.month, c.month)
            && self.day_match(c.day, c.weekday)
    }

    pub(crate) fn day_match(&self, dom: u32, dow: u32) -> bool {
        let (d, w) = (has(self.dom, dom), has(self.dow, dow));
        if self.dom_star || self.dow_star {
            d && w
        } else {
            d || w
        }
    }

    /// Field text: second, minute, hour, dom, month, dow. Derived from the source text rather
    /// than stored (a schedule is kept per job, so six strings each add up).
    pub(crate) fn raw(&self) -> [&str; 6] {
        let s = if self.src.starts_with('@') {
            keyword(&self.src).unwrap_or("")
        } else {
            &self.src
        };
        let mut f = s.split(gofmt::is_space).filter(|f| !f.is_empty());
        let mut out = [""; 6];
        let start = if self.has_seconds { 0 } else { 1 };
        if start == 1 {
            out[0] = "0";
        }
        for slot in &mut out[start..] {
            *slot = f.next().unwrap_or("");
        }
        out
    }

    pub(crate) fn dom_star(&self) -> bool {
        self.dom_star
    }

    pub(crate) fn dow_star(&self) -> bool {
        self.dow_star
    }
}

#[cfg(test)]
mod tests;
