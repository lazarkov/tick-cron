//! Go-compatible duration syntax and formatting.
//!
//! Annotations (`late=`, `timeout=`) and tickd flags use Go's `time.ParseDuration` syntax plus a
//! whole-day suffix, and alert messages render durations the way Go's `Duration.String` does
//! (`10m0s`, `1h30m0s`, `1.5s`), so the messages operators see are unchanged by the port.
use jiff::SignedDuration;

const NS: u128 = 1;
const US: u128 = 1_000;
const MS: u128 = 1_000_000;
const SEC: u128 = 1_000_000_000;
const MIN: u128 = 60 * SEC;
const HOUR: u128 = 60 * MIN;

/// Error from [`parse_go_duration`] or [`parse_duration`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DurationError(String);

fn invalid(orig: &str) -> DurationError {
    DurationError(format!("time: invalid duration {}", go_quote(orig)))
}

fn unit_nanos(u: &str) -> Option<u128> {
    Some(match u {
        "ns" => NS,
        "us" | "\u{b5}s" | "\u{3bc}s" => US,
        "ms" => MS,
        "s" => SEC,
        "m" => MIN,
        "h" => HOUR,
        _ => return None,
    })
}

/// Parses Go `time.ParseDuration` syntax: `[-+]?([0-9]*(\.[0-9]*)?[a-z]+)+`, e.g. `90s`, `1h30m`, `1.5h`.
pub fn parse_go_duration(orig: &str) -> Result<SignedDuration, DurationError> {
    let mut s = orig;
    let mut neg = false;
    if let Some(c) = s.chars().next()
        && (c == '-' || c == '+')
    {
        neg = c == '-';
        s = &s[1..];
    }
    if s == "0" {
        return Ok(SignedDuration::ZERO);
    }
    if s.is_empty() {
        return Err(invalid(orig));
    }
    let limit: u128 = if neg { 1 << 63 } else { (1 << 63) - 1 };
    let mut total: u128 = 0;
    while !s.is_empty() {
        let b = s.as_bytes();
        if !(b[0] == b'.' || b[0].is_ascii_digit()) {
            return Err(invalid(orig));
        }
        // Integer part.
        let int_len = b.iter().take_while(|c| c.is_ascii_digit()).count();
        let mut v: u128 = 0;
        for &c in &b[..int_len] {
            v = v * 10 + u128::from(c - b'0');
            if v > limit {
                return Err(invalid(orig));
            }
        }
        s = &s[int_len..];
        // Fraction.
        let (mut frac, mut scale, mut frac_len) = (0u128, 1u128, 0usize);
        if s.starts_with('.') {
            s = &s[1..];
            for &c in s.as_bytes().iter().take_while(|c| c.is_ascii_digit()) {
                // 19 digits: frac · unit (an hour is 3.6e12 ns) must stay within u128.
                if scale < 10u128.pow(19) {
                    frac = frac * 10 + u128::from(c - b'0');
                    scale *= 10;
                }
                frac_len += 1;
            }
            s = &s[frac_len..];
        }
        if int_len == 0 && frac_len == 0 {
            return Err(invalid(orig));
        }
        let unit_len = s
            .char_indices()
            .find(|(_, c)| *c == '.' || c.is_ascii_digit())
            .map_or(s.len(), |(i, _)| i);
        if unit_len == 0 {
            return Err(DurationError(format!(
                "time: missing unit in duration {}",
                go_quote(orig)
            )));
        }
        let unit = unit_nanos(&s[..unit_len]).ok_or_else(|| {
            DurationError(format!(
                "time: unknown unit {} in duration {}",
                go_quote(&s[..unit_len]),
                go_quote(orig)
            ))
        })?;
        s = &s[unit_len..];
        let mut part = v * unit;
        if frac > 0 {
            part += frac * unit / scale;
        }
        total += part;
        if total > limit {
            return Err(invalid(orig));
        }
    }
    let n = total as i128;
    let n = if neg { -n } else { n };
    Ok(SignedDuration::from_nanos(n as i64))
}

/// Go duration syntax plus whole days: `2d`, `1d12h`. Surrounding whitespace is ignored.
pub fn parse_duration(s: &str) -> Result<SignedDuration, DurationError> {
    let s = s.trim();
    if let Some(i) = s.find('d')
        && i > 0
    {
        let days: i64 = parse_go_atoi(&s[..i])
            .ok_or_else(|| DurationError(format!("invalid duration {}", go_quote(s))))?;
        let rest = &s[i + 1..];
        let rest = if rest.is_empty() {
            SignedDuration::ZERO
        } else {
            parse_go_duration(rest)?
        };
        let day_secs = days
            .checked_mul(86_400)
            .ok_or_else(|| DurationError(format!("invalid duration {}", go_quote(s))))?;
        return SignedDuration::from_secs(day_secs)
            .checked_add(rest)
            .ok_or_else(|| DurationError(format!("invalid duration {}", go_quote(s))));
    }
    parse_go_duration(s)
}

/// Go's `strconv.Atoi`: optional sign, then ASCII digits only.
pub(crate) fn parse_go_atoi(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Formats like Go's `time.Duration.String`.
pub fn format_go_duration(d: SignedDuration) -> String {
    let n = d.as_nanos();
    if n == 0 {
        return "0s".into();
    }
    let neg = n < 0;
    let mut u = n.unsigned_abs();
    let mut out = String::new();
    if u < SEC {
        let (prec, unit) = if u < US {
            (0, "ns")
        } else if u < MS {
            (3, "\u{b5}s")
        } else {
            (6, "ms")
        };
        let (frac, int) = frac_part(u, prec);
        out.push_str(&int.to_string());
        out.push_str(&frac);
        out.push_str(unit);
    } else {
        let (frac, secs) = frac_part(u, 9);
        u = secs;
        let s = u % 60;
        u /= 60;
        if u > 0 {
            let m = u % 60;
            u /= 60;
            if u > 0 {
                out.push_str(&format!("{u}h"));
            }
            out.push_str(&format!("{m}m"));
        }
        out.push_str(&format!("{s}{frac}s"));
    }
    if neg {
        out.insert(0, '-');
    }
    out
}

/// Splits v into (".fraction" without trailing zeros, v / 10^prec).
fn frac_part(v: u128, prec: u32) -> (String, u128) {
    if prec == 0 {
        return (String::new(), v);
    }
    let p = 10u128.pow(prec);
    let f = v % p;
    if f == 0 {
        return (String::new(), v / p);
    }
    let digits = format!("{f:0width$}", width = prec as usize);
    (format!(".{}", digits.trim_end_matches('0')), v / p)
}

/// Go's `Duration.Round(m)`: halfway values round away from zero.
pub fn round_go_duration(d: SignedDuration, m: SignedDuration) -> SignedDuration {
    let (d, m) = (d.as_nanos(), m.as_nanos());
    if m <= 0 {
        return SignedDuration::from_nanos(d as i64);
    }
    let r = (d % m).abs();
    let half = r + r < m;
    let out = if d < 0 {
        if half { d + r } else { d - m + r }
    } else if half {
        d - r
    } else {
        d + m - r
    };
    SignedDuration::from_nanos(out.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

/// Go's `%q` / `strconv.Quote` for the strings that appear in messages.
pub fn go_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if c.is_control() => {
                let n = c as u32;
                if n <= 0xffff {
                    out.push_str(&format!("\\u{n:04x}"));
                } else {
                    out.push_str(&format!("\\U{n:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: i64) -> SignedDuration {
        SignedDuration::from_secs(s)
    }

    /// Long fractions neither overflow (a panic in debug builds) nor wrap to a wrong value
    /// (0.999…h read as 0.15 s): fuzzer cases.
    #[test]
    fn long_fractions_do_not_overflow() {
        let h = parse_go_duration("0.999999999999999999999999999999h").unwrap();
        assert!((h.as_secs_f64() - 3600.0).abs() < 0.001, "{h:?}");
        let s = parse_go_duration("0.999999999999999999999999999999s").unwrap();
        assert!((s.as_secs_f64() - 1.0).abs() < 1e-6, "{s:?}");
        let _ = parse_go_duration("22.99999999999999999999999999999999999999999993303s0s");
    }

    // Port of TestParseDuration.
    #[test]
    fn parse_duration_with_days() {
        let cases: &[(&str, Option<SignedDuration>)] = &[
            ("15m", Some(d(15 * 60))),
            ("2h30m", Some(d(150 * 60))),
            ("1d", Some(d(86_400))),
            ("1d12h", Some(d(36 * 3600))),
            (" 25h ", Some(d(25 * 3600))),
            ("xd", None),
            ("1d1x", None),
            ("soon", None),
        ];
        for (input, want) in cases {
            let got = parse_duration(input).ok();
            assert_eq!(&got, want, "parse_duration({input:?})");
        }
    }

    #[test]
    fn go_syntax() {
        let ok: &[(&str, i64)] = &[
            ("0", 0),
            ("+5s", 5_000_000_000),
            ("-1.5h", -5_400_000_000_000),
            (".5s", 500_000_000),
            ("1.s", 1_000_000_000),
            ("1h2m3s4ms5us6ns", 3_723_004_005_006),
            ("3\u{b5}s", 3_000),
            ("3\u{3bc}s", 3_000),
            ("1.000000000001s", 1_000_000_000),
            ("9223372036854775807ns", i64::MAX),
            ("-9223372036854775808ns", i64::MIN),
        ];
        for (s, want) in ok {
            assert_eq!(
                parse_go_duration(s).unwrap().as_nanos(),
                i128::from(*want),
                "{s}"
            );
        }
        for bad in [
            "",
            "-",
            "1",
            "s",
            ".s",
            "1x",
            "1.2.3s",
            "9223372036854775808ns",
            "99999999999999999999h",
            "3000000h",
        ] {
            assert!(parse_go_duration(bad).is_err(), "{bad:?} accepted");
        }
        assert!(
            parse_go_duration("1")
                .unwrap_err()
                .to_string()
                .contains("missing unit")
        );
        assert!(
            parse_go_duration("1y")
                .unwrap_err()
                .to_string()
                .contains("unknown unit \"y\"")
        );
        assert!(parse_duration("9999999999999999d").is_err());
        assert!(parse_duration("106751d23h59m59s").is_ok());
        assert_eq!(parse_go_atoi("+3"), Some(3));
        assert_eq!(parse_go_atoi("-"), None);
    }

    #[test]
    fn format_like_go() {
        let cases: &[(i64, &str)] = &[
            (0, "0s"),
            (1, "1ns"),
            (1_100, "1.1\u{b5}s"),
            (2_200_000, "2.2ms"),
            (1_500_000_000, "1.5s"),
            (90_000_000_000, "1m30s"),
            (600_000_000_000, "10m0s"),
            (3_600_000_000_000, "1h0m0s"),
            (5_400_000_000_000, "1h30m0s"),
            (-5_000_000_000, "-5s"),
            (i64::MIN, "-2562047h47m16.854775808s"),
        ];
        for (n, want) in cases {
            assert_eq!(format_go_duration(SignedDuration::from_nanos(*n)), *want);
        }
    }

    #[test]
    fn round_like_go() {
        let s = SignedDuration::from_secs(1);
        let r = |n: i64| round_go_duration(SignedDuration::from_millis(n), s).as_millis();
        assert_eq!(r(1_499), 1_000);
        assert_eq!(r(1_500), 2_000);
        assert_eq!(r(-1_499), -1_000);
        assert_eq!(r(-1_500), -2_000);
        assert_eq!(
            round_go_duration(SignedDuration::from_millis(7), SignedDuration::ZERO).as_millis(),
            7
        );
    }

    #[test]
    fn quote_like_go() {
        assert_eq!(go_quote("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(go_quote("\x07\x08\x0c\n\r\t\x0b"), r#""\a\b\f\n\r\t\v""#);
        assert_eq!(go_quote("\x01\x7f"), r#""\x01\x7f""#);
        assert_eq!(go_quote("\u{85}é"), "\"\\u0085é\"");
    }
}
