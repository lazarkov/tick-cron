//! Go-compatible formatting and parsing helpers.
//!
//! Tick's messages (run reasons, warnings, CLI output) were defined by the Go implementation,
//! which prints durations with `time.Duration.String`, quotes with `%q` and times as RFC 3339.
//! These helpers reproduce those formats exactly so journals and logs read the same.
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::time::Duration;

/// Nanoseconds per unit, as in Go's `time` package.
pub const NANOSECOND: i64 = 1;
pub const MICROSECOND: i64 = 1_000;
pub const MILLISECOND: i64 = 1_000_000;
pub const SECOND: i64 = 1_000_000_000;
pub const MINUTE: i64 = 60 * SECOND;
pub const HOUR: i64 = 60 * MINUTE;

/// Quotes `s` like Go's `strconv.Quote` (`%q`): double quotes, backslash escapes for `"`, `\`
/// and non-printable characters.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{b}' => out.push_str("\\v"),
            c if c == ' ' || !(c.is_control() || c.is_whitespace()) => out.push(c),
            c if (c as u32) < 0x80 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

/// Formats a duration in nanoseconds like Go's `time.Duration.String` ("1h2m3.5s", "150ms", "0s").
pub fn format_nanos(d: i64) -> String {
    let neg = d < 0;
    let mut u = d.unsigned_abs();
    let mut s = String::new();
    if u < SECOND as u64 {
        let (unit, prec) = match u {
            0 => return "0s".to_string(),
            u if u < MICROSECOND as u64 => ("ns", 0),
            u if u < MILLISECOND as u64 => ("µs", 3),
            _ => ("ms", 6),
        };
        let (frac, rest) = fmt_frac(u, prec);
        s.push_str(&rest.to_string());
        s.push_str(&frac);
        s.push_str(unit);
    } else {
        let (frac, rest) = fmt_frac(u, 9);
        u = rest;
        let secs = u % 60;
        u /= 60;
        if u > 0 {
            let mins = u % 60;
            u /= 60;
            if u > 0 {
                s.push_str(&format!("{u}h"));
            }
            s.push_str(&format!("{mins}m"));
        }
        s.push_str(&format!("{secs}{frac}s"));
    }
    if neg {
        s.insert(0, '-');
    }
    s
}

/// The fraction of `v / 10^prec` (".12345", trailing zeros and the point omitted when zero)
/// and the integer part.
fn fmt_frac(v: u64, prec: u32) -> (String, u64) {
    let mut digits = Vec::new();
    let mut v = v;
    let mut print = false;
    for _ in 0..prec {
        let digit = v % 10;
        print = print || digit != 0;
        if print {
            digits.push(char::from(b'0' + digit as u8));
        }
        v /= 10;
    }
    if !print {
        return (String::new(), v);
    }
    digits.push('.');
    (digits.into_iter().rev().collect(), v)
}

/// Formats a std duration like Go's `time.Duration.String` (saturating at Go's maximum).
pub fn format_duration(d: Duration) -> String {
    format_nanos(i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Rounds `d` to the nearest multiple of `m` (halfway away from zero), like Go's `Duration.Round`.
pub fn round_nanos(d: i64, m: i64) -> i64 {
    if m <= 0 {
        return d;
    }
    let (d, m) = (i128::from(d), i128::from(m));
    let r = d % m;
    let out = if d < 0 {
        let r = -r;
        if r + r < m { d + r } else { d - m + r }
    } else if r + r < m {
        d - r
    } else {
        d + m - r
    };
    out.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Rounds a std duration to a multiple of `m`.
pub fn round_duration(d: Duration, m: Duration) -> Duration {
    let n = i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    let m = i64::try_from(m.as_nanos()).unwrap_or(i64::MAX);
    Duration::from_nanos(round_nanos(n, m).max(0) as u64)
}

/// Parses a duration like Go's `time.ParseDuration` ("300ms", "-1.5h", "2h45m") into signed
/// nanoseconds. Valid units are ns, us (or µs), ms, s, m, h.
pub fn parse_nanos(s: &str) -> Result<i64, String> {
    let orig = s;
    let invalid = || format!("time: invalid duration {}", quote(orig));
    let mut s = s;
    let mut neg = false;
    if let Some(c) = s.chars().next()
        && (c == '-' || c == '+')
    {
        neg = c == '-';
        s = &s[1..];
    }
    if s == "0" {
        return Ok(0);
    }
    if s.is_empty() {
        return Err(invalid());
    }
    const LIMIT: u128 = 1 << 63;
    let mut total: u128 = 0;
    while !s.is_empty() {
        let b = s.as_bytes();
        if !(b[0] == b'.' || b[0].is_ascii_digit()) {
            return Err(invalid());
        }
        // Integer part.
        let int_len = b.iter().take_while(|c| c.is_ascii_digit()).count();
        let pre = int_len > 0;
        let mut v: u128 = 0;
        for &c in &b[..int_len] {
            v = v * 10 + u128::from(c - b'0');
            if v > LIMIT {
                return Err(invalid());
            }
        }
        s = &s[int_len..];
        // Fraction.
        let mut f: u128 = 0;
        let mut scale: f64 = 1.0;
        let mut post = false;
        if s.starts_with('.') {
            s = &s[1..];
            let fb = s.as_bytes();
            let n = fb.iter().take_while(|c| c.is_ascii_digit()).count();
            let mut overflow = false;
            for &c in &fb[..n] {
                if overflow {
                    continue;
                }
                if f > (i64::MAX as u128 - 9) / 10 {
                    overflow = true;
                    continue;
                }
                f = f * 10 + u128::from(c - b'0');
                scale *= 10.0;
            }
            post = n > 0;
            s = &s[n..];
        }
        if !pre && !post {
            return Err(invalid());
        }
        // Unit.
        let unit_len = s
            .char_indices()
            .find(|(_, c)| *c == '.' || c.is_ascii_digit())
            .map_or(s.len(), |(i, _)| i);
        if unit_len == 0 {
            return Err(format!("time: missing unit in duration {}", quote(orig)));
        }
        let unit_str = &s[..unit_len];
        s = &s[unit_len..];
        let unit: u128 = match unit_str {
            "ns" => 1,
            "us" | "µs" | "μs" => MICROSECOND as u128,
            "ms" => MILLISECOND as u128,
            "s" => SECOND as u128,
            "m" => MINUTE as u128,
            "h" => HOUR as u128,
            _ => {
                return Err(format!(
                    "time: unknown unit {} in duration {}",
                    quote(unit_str),
                    quote(orig)
                ));
            }
        };
        if v > LIMIT / unit {
            return Err(invalid());
        }
        v *= unit;
        if f > 0 {
            v += (f as f64 * (unit as f64 / scale)) as u128;
            if v > LIMIT {
                return Err(invalid());
            }
        }
        total += v;
        if total > LIMIT {
            return Err(invalid());
        }
    }
    if neg {
        return Ok((-(total as i128)) as i64);
    }
    if total > LIMIT - 1 {
        return Err(invalid());
    }
    Ok(total as i64)
}

/// Parses a non-negative Go duration into a std duration.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let n = parse_nanos(s)?;
    if n < 0 {
        return Err(format!("negative duration {}", quote(s)));
    }
    Ok(Duration::from_nanos(n as u64))
}

/// Formats `t` in `tz` as RFC 3339 with whole seconds, like Go's `time.RFC3339` ("Z" for UTC).
pub fn rfc3339(t: Timestamp, tz: &TimeZone) -> String {
    let z = t.to_zoned(tz.clone());
    let off = z.offset().seconds();
    let base = z.strftime("%Y-%m-%dT%H:%M:%S").to_string();
    if off == 0 {
        return base + "Z";
    }
    let sign = if off < 0 { '-' } else { '+' };
    let a = off.unsigned_abs();
    format!("{base}{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60)
}

/// Signed nanoseconds from `a` to `b` (`b - a`), saturating.
pub fn nanos_between(a: Timestamp, b: Timestamp) -> i64 {
    let d = b.as_nanosecond() - a.as_nanosecond();
    d.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// `t + d` for signed nanoseconds, saturating at the timestamp range.
pub fn add_nanos(t: Timestamp, d: i64) -> Timestamp {
    let n = t.as_nanosecond() + i128::from(d);
    Timestamp::from_nanosecond(n).unwrap_or(if d < 0 {
        Timestamp::MIN
    } else {
        Timestamp::MAX
    })
}

/// Rounds `t` down to a multiple of `unit` nanoseconds since the Unix epoch, like Go's
/// `Time.Truncate` for units that divide a day (second, minute, hour).
pub fn truncate(t: Timestamp, unit: i64) -> Timestamp {
    if unit <= 0 {
        return t;
    }
    let n = t.as_nanosecond();
    let u = i128::from(unit);
    Timestamp::from_nanosecond(n - n.rem_euclid(u)).unwrap_or(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_format_like_go() {
        for (n, want) in [
            (0, "0s"),
            (1, "1ns"),
            (1_100, "1.1µs"),
            (2_200_000, "2.2ms"),
            (150 * MILLISECOND, "150ms"),
            (10 * SECOND, "10s"),
            (MINUTE, "1m0s"),
            (2 * HOUR, "2h0m0s"),
            (
                HOUR + 2 * MINUTE + 3 * SECOND + 500 * MILLISECOND,
                "1h2m3.5s",
            ),
            (-90 * SECOND, "-1m30s"),
            (i64::MAX, "2562047h47m16.854775807s"),
        ] {
            assert_eq!(format_nanos(n), want, "{n}");
        }
        assert_eq!(format_duration(Duration::from_secs(30)), "30s");
        assert_eq!(format_duration(Duration::MAX), "2562047h47m16.854775807s");
    }

    #[test]
    fn durations_parse_like_go() {
        for (s, want) in [
            ("0", 0),
            ("300ms", 300 * MILLISECOND),
            ("-1.5h", -(HOUR + 30 * MINUTE)),
            ("2h45m", 2 * HOUR + 45 * MINUTE),
            ("1us", 1_000),
            ("1µs", 1_000),
            ("1μs", 1_000),
            ("+5s", 5 * SECOND),
            (".5s", 500 * MILLISECOND),
            ("1.s", SECOND),
            ("7ns", 7),
            ("1.000000000000000000001s", SECOND),
        ] {
            assert_eq!(parse_nanos(s), Ok(want), "{s}");
        }
        for bad in [
            "",
            "-",
            "x",
            "5",
            "5x",
            ".s",
            "1h-",
            "9999999999999999999h",
            "9223372036854775808ns",
        ] {
            assert!(parse_nanos(bad).is_err(), "{bad} parsed");
        }
        assert_eq!(parse_nanos("-9223372036854775808ns"), Ok(i64::MIN));
        assert!(
            parse_nanos("5x")
                .unwrap_err()
                .contains("unknown unit \"x\"")
        );
        assert!(parse_nanos("5").unwrap_err().contains("missing unit"));
        assert_eq!(parse_duration("1m"), Ok(Duration::from_secs(60)));
        assert!(parse_duration("-1m").is_err());
    }

    #[test]
    fn rounding_matches_go() {
        assert_eq!(round_nanos(90 * SECOND, MINUTE), 2 * MINUTE);
        assert_eq!(round_nanos(89 * SECOND, MINUTE), MINUTE);
        assert_eq!(round_nanos(-90 * SECOND, MINUTE), -2 * MINUTE);
        assert_eq!(round_nanos(-89 * SECOND, MINUTE), -MINUTE);
        assert_eq!(round_nanos(5, 0), 5);
        assert_eq!(round_nanos(i64::MAX, HOUR), i64::MAX);
        assert_eq!(
            round_duration(Duration::from_millis(1499), Duration::from_secs(1)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn quote_and_time_helpers() {
        assert_eq!(
            quote("a\"b\\c\n\t\u{1}é\u{a0}\u{2028}"),
            "\"a\\\"b\\\\c\\n\\t\\x01é\\u00a0\\u2028\""
        );
        let t: Timestamp = "2026-12-03T02:00:00Z".parse().unwrap();
        assert_eq!(rfc3339(t, &TimeZone::UTC), "2026-12-03T02:00:00Z");
        let tz = TimeZone::fixed(jiff::tz::offset(-5));
        assert_eq!(rfc3339(t, &tz), "2026-12-02T21:00:00-05:00");
        let tz = TimeZone::fixed(jiff::tz::Offset::from_seconds(5 * 3600 + 1800).unwrap());
        assert_eq!(rfc3339(t, &tz), "2026-12-03T07:30:00+05:30");
        let later = add_nanos(t, MINUTE);
        assert_eq!(nanos_between(t, later), MINUTE);
        assert_eq!(add_nanos(Timestamp::MAX, HOUR), Timestamp::MAX);
        assert_eq!(add_nanos(Timestamp::MIN, -HOUR), Timestamp::MIN);
        let odd: Timestamp = "2026-12-03T02:07:59.9Z".parse().unwrap();
        assert_eq!(truncate(odd, MINUTE).to_string(), "2026-12-03T02:07:00Z");
        assert_eq!(truncate(odd, SECOND).to_string(), "2026-12-03T02:07:59Z");
        assert_eq!(truncate(odd, 0), odd);
        let before: Timestamp = "1969-12-31T23:59:59.5Z".parse().unwrap();
        assert_eq!(truncate(before, SECOND).to_string(), "1969-12-31T23:59:59Z");
    }
}
