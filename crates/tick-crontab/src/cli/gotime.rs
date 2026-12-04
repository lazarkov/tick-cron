//! Go's time.Parse(time.RFC3339, …), with its error messages, and the output layout of
//! `tick next`.

use jiff::Timestamp;
use jiff::tz::TimeZone;

const LAYOUT: &str = "2006-01-02T15:04:05Z07:00";

/// time's own quote (not strconv's): bytes outside printable ASCII become \xNN.
fn tquote(s: &[u8]) -> String {
    let mut out = String::from("\"");
    for &c in s {
        if !(0x20..0x80).contains(&c) {
            out.push_str(&format!("\\x{c:02x}"));
        } else {
            if c == b'"' || c == b'\\' {
                out.push('\\');
            }
            out.push(c as char);
        }
    }
    out.push('"');
    out
}

/// getnum: one or two digits (`fixed`: exactly two).
fn getnum(s: &[u8], fixed: bool) -> Option<(i64, &[u8])> {
    let digit = |i: usize| s.get(i).is_some_and(u8::is_ascii_digit);
    if !digit(0) {
        return None;
    }
    if !digit(1) {
        return (!fixed).then(|| (i64::from(s[0] - b'0'), &s[1..]));
    }
    Some((
        i64::from(s[0] - b'0') * 10 + i64::from(s[1] - b'0'),
        &s[2..],
    ))
}

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in(month: i64, year: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

enum Std {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Zone,
}

/// Parses `value` like Go's time.Parse(time.RFC3339, value), returning Go's error text.
pub(crate) fn parse_rfc3339(avalue: &str) -> Result<Timestamp, String> {
    let chunks: [(&[u8], Std, &str); 7] = [
        (b"", Std::Year, "2006"),
        (b"-", Std::Month, "01"),
        (b"-", Std::Day, "02"),
        (b"T", Std::Hour, "15"),
        (b":", Std::Minute, "04"),
        (b":", Std::Second, "05"),
        (b"", Std::Zone, "Z07:00"),
    ];
    let cannot = |value: &[u8], elem: &[u8]| {
        format!(
            "parsing time {} as {}: cannot parse {} as {}",
            tquote(avalue.as_bytes()),
            tquote(LAYOUT.as_bytes()),
            tquote(value),
            tquote(elem)
        )
    };
    let message = |msg: &str| format!("parsing time {}{msg}", tquote(avalue.as_bytes()));
    let mut value = avalue.as_bytes();
    let (mut year, mut month, mut day, mut hour, mut min, mut sec, mut nsec) =
        (0i64, 0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    let mut zone_offset = 0i64;
    for (prefix, std, stdstr) in chunks {
        if !value.starts_with(prefix) {
            return Err(cannot(value, prefix));
        }
        value = &value[prefix.len()..];
        let hold = value;
        let mut range_err = "";
        let ok = match std {
            Std::Year => {
                if value.len() < 4
                    || !value[0].is_ascii_digit()
                    || !value[..4].iter().all(u8::is_ascii_digit)
                {
                    false
                } else {
                    year = value[..4]
                        .iter()
                        .fold(0, |n, &c| n * 10 + i64::from(c - b'0'));
                    value = &value[4..];
                    true
                }
            }
            Std::Month | Std::Day | Std::Hour | Std::Minute => {
                match getnum(value, !matches!(std, Std::Hour)) {
                    None => false,
                    Some((n, rest)) => {
                        value = rest;
                        match std {
                            Std::Month => {
                                month = n;
                                if !(1..=12).contains(&n) {
                                    range_err = "month";
                                }
                            }
                            Std::Day => day = n,
                            Std::Hour => {
                                hour = n;
                                if n >= 24 {
                                    range_err = "hour";
                                }
                            }
                            _ => {
                                min = n;
                                if n >= 60 {
                                    range_err = "minute";
                                }
                            }
                        }
                        true
                    }
                }
            }
            Std::Second => match getnum(value, true) {
                None => false,
                Some((n, rest)) => {
                    value = rest;
                    sec = n;
                    if n >= 60 {
                        range_err = "second";
                    } else if value.len() >= 2
                        && (value[0] == b'.' || value[0] == b',')
                        && value[1].is_ascii_digit()
                    {
                        // A fractional second the layout does not mention.
                        let mut n = 2;
                        while n < value.len() && value[n].is_ascii_digit() {
                            n += 1;
                        }
                        let digits = &value[1..n.min(10)];
                        nsec = digits
                            .iter()
                            .fold(0, |acc, &c| acc * 10 + i64::from(c - b'0'));
                        for _ in 0..(10 - n.min(10)) {
                            nsec *= 10;
                        }
                        value = &value[n..];
                    }
                    true
                }
            },
            Std::Zone => {
                if value.first() == Some(&b'Z') {
                    value = &value[1..];
                    true
                } else if value.len() < 6 || value[3] != b':' {
                    false
                } else {
                    let (sign, hh, mm) = (value[0], &value[1..3], &value[4..6]);
                    value = &value[6..];
                    let hr = getnum(hh, true);
                    let mi = hr.and_then(|_| getnum(mm, true));
                    let (h, m) = (hr.map_or(0, |x| x.0), mi.map_or(0, |x| x.0));
                    if h > 24 {
                        range_err = "time zone offset hour";
                    }
                    if m > 60 {
                        range_err = "time zone offset minute";
                    }
                    zone_offset = (h * 60 + m) * 60;
                    let sign_ok = match sign {
                        b'+' => true,
                        b'-' => {
                            zone_offset = -zone_offset;
                            true
                        }
                        _ => false,
                    };
                    hr.is_some() && mi.is_some() && sign_ok
                }
            }
        };
        if !range_err.is_empty() {
            return Err(message(&format!(": {range_err} out of range")));
        }
        if !ok {
            return Err(cannot(hold, stdstr.as_bytes()));
        }
    }
    if !value.is_empty() {
        return Err(message(&format!(": extra text: {}", tquote(value))));
    }
    if day < 1 || day > days_in(month, year) {
        return Err(message(": day out of range"));
    }
    let month_start = jiff::civil::Date::new(year as i16, month as i8, 1)
        .and_then(|d| d.at(0, 0, 0, 0).to_zoned(TimeZone::UTC))
        .map_err(|e| message(&format!(": {e}")))?
        .timestamp()
        .as_second();
    let secs = month_start + (day - 1) * 86400 + hour * 3600 + min * 60 + sec - zone_offset;
    Timestamp::new(secs, nsec as i32).map_err(|e| message(&format!(": {e}")))
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// Formats `t` in `tz` with Go's layout "2006-01-02 15:04:05 -07:00 MST Mon".
pub(crate) fn format_next(t: Timestamp, tz: &TimeZone) -> String {
    let info = tz.to_offset_info(t);
    let off = i64::from(info.offset().seconds());
    let z = t.to_zoned(tz.clone());
    let zone = off / 60;
    let sign = if zone < 0 { '-' } else { '+' };
    let (zh, zm) = (zone.abs() / 60, zone.abs() % 60);
    let abbrev = info.abbreviation();
    let name = if abbrev.is_empty() {
        format!("{sign}{zh:02}{zm:02}")
    } else {
        abbrev.to_string()
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {sign}{zh:02}:{zm:02} {name} {}",
        z.year(),
        z.month(),
        z.day(),
        z.hour(),
        z.minute(),
        z.second(),
        WEEKDAYS[z.weekday().to_sunday_zero_offset() as usize]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> String {
        parse_rfc3339(s)
            .unwrap_or_else(|e| panic!("{s}: {e}"))
            .to_string()
    }

    #[test]
    fn parses_like_go() {
        assert_eq!(ok("2026-03-07T12:00:00-05:00"), "2026-03-07T17:00:00Z");
        assert_eq!(ok("2026-03-07T12:00:00Z"), "2026-03-07T12:00:00Z");
        assert_eq!(ok("2026-03-07T2:00:00+01:00"), "2026-03-07T01:00:00Z");
        assert_eq!(ok("2026-03-07T12:00:00.5Z"), "2026-03-07T12:00:00.5Z");
        assert_eq!(
            ok("2026-03-07T12:00:00,123456789123Z"),
            "2026-03-07T12:00:00.123456789Z"
        );
        assert_eq!(ok("2024-02-29T00:00:00+24:00"), "2024-02-28T00:00:00Z");
        assert_eq!(ok("0001-01-01T00:00:00Z"), "0001-01-01T00:00:00Z");
    }

    #[test]
    fn errors_like_go() {
        let l = "\"2006-01-02T15:04:05Z07:00\"";
        let cases = [
            (
                "x",
                format!("parsing time \"x\" as {l}: cannot parse \"x\" as \"2006\""),
            ),
            (
                "2026",
                format!("parsing time \"2026\" as {l}: cannot parse \"\" as \"-\""),
            ),
            (
                "2026-1-01T00:00:00Z",
                format!(
                    "parsing time \"2026-1-01T00:00:00Z\" as {l}: cannot parse \"1-01T00:00:00Z\" as \"01\""
                ),
            ),
            (
                "2026-13-01T00:00:00Z",
                "parsing time \"2026-13-01T00:00:00Z\": month out of range".to_string(),
            ),
            (
                "2026-02-30T00:00:00Z",
                "parsing time \"2026-02-30T00:00:00Z\": day out of range".to_string(),
            ),
            (
                "2026-02-01T24:00:00Z",
                "parsing time \"2026-02-01T24:00:00Z\": hour out of range".to_string(),
            ),
            (
                "2026-02-01T23:60:00Z",
                "parsing time \"2026-02-01T23:60:00Z\": minute out of range".to_string(),
            ),
            (
                "2026-02-01T23:00:60Z",
                "parsing time \"2026-02-01T23:00:60Z\": second out of range".to_string(),
            ),
            (
                "2026-02-01T23:00:00",
                format!(
                    "parsing time \"2026-02-01T23:00:00\" as {l}: cannot parse \"\" as \"Z07:00\""
                ),
            ),
            (
                "2026-02-01T23:00:00+0100",
                format!(
                    "parsing time \"2026-02-01T23:00:00+0100\" as {l}: cannot parse \"+0100\" as \"Z07:00\""
                ),
            ),
            (
                "2026-02-01T23:00:00*01:00",
                format!(
                    "parsing time \"2026-02-01T23:00:00*01:00\" as {l}: cannot parse \"*01:00\" as \"Z07:00\""
                ),
            ),
            (
                "2026-02-01T23:00:00+25:00",
                "parsing time \"2026-02-01T23:00:00+25:00\": time zone offset hour out of range"
                    .to_string(),
            ),
            (
                "2026-02-01T23:00:00+01:61",
                "parsing time \"2026-02-01T23:00:00+01:61\": time zone offset minute out of range"
                    .to_string(),
            ),
            (
                "2026-02-01T23:00:00Zjunk",
                "parsing time \"2026-02-01T23:00:00Zjunk\": extra text: \"junk\"".to_string(),
            ),
            (
                "2026-02-01 23:00:00Z",
                format!(
                    "parsing time \"2026-02-01 23:00:00Z\" as {l}: cannot parse \" 23:00:00Z\" as \"T\""
                ),
            ),
            (
                "2026-02-01T23:00:00é",
                format!(
                    "parsing time \"2026-02-01T23:00:00\\xc3\\xa9\" as {l}: cannot parse \"\\xc3\\xa9\" as \"Z07:00\""
                ),
            ),
            (
                "tomorrow\"",
                format!(
                    "parsing time \"tomorrow\\\"\" as {l}: cannot parse \"tomorrow\\\"\" as \"2006\""
                ),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(parse_rfc3339(input).unwrap_err(), want, "{input}");
        }
    }

    #[test]
    fn formats_like_go() {
        let ny = tick_cronexpr::load_location("America/New_York").unwrap();
        let t: Timestamp = "2026-03-08T07:00:00Z".parse().unwrap();
        assert_eq!(format_next(t, &ny), "2026-03-08 03:00:00 -04:00 EDT Sun");
        assert_eq!(
            format_next(t, &TimeZone::UTC),
            "2026-03-08 07:00:00 +00:00 UTC Sun"
        );
        let fixed = TimeZone::fixed(jiff::tz::Offset::from_seconds(-(5 * 3600 + 30 * 60)).unwrap());
        let s = format_next(t, &fixed);
        assert!(s.starts_with("2026-03-08 01:30:00 -05:30 "), "{s}");
    }
}
