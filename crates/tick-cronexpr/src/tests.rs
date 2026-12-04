//! Port of internal/cronexpr/cronexpr_test.go and model_test.go.

use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::*;

fn load_loc(name: &str) -> TimeZone {
    load_location(name).unwrap_or_else(|e| panic!("time zone {name} unavailable: {e}"))
}

fn must_parse(expr: &str, loc: &TimeZone) -> Expression {
    parse(expr, &Options::in_zone(loc.clone())).unwrap_or_else(|e| panic!("parse({expr:?}): {e}"))
}

fn must_time(s: &str) -> Timestamp {
    s.parse().unwrap_or_else(|e| panic!("bad time {s:?}: {e}"))
}

fn show(t: Option<Timestamp>, loc: &TimeZone) -> String {
    t.map_or_else(|| "never".into(), |t| t.to_zoned(loc.clone()).to_string())
}

struct NextCase {
    name: &'static str,
    expr: &'static str,
    tz: &'static str,
    from: &'static str,
    want: &'static [&'static str], // empty: never fires
}

const fn nc(
    name: &'static str,
    expr: &'static str,
    tz: &'static str,
    from: &'static str,
    want: &'static [&'static str],
) -> NextCase {
    NextCase {
        name,
        expr,
        tz,
        from,
        want,
    }
}

// Each case lists consecutive fire times after `from`. The expected values were worked
// out by hand from calendars (1 Jan 2026 is a Thursday, 1 Mar 2026 a Sunday) and the
// 2026 DST dates: America/New_York 8 Mar 02:00 EST->03:00 EDT and 1 Nov 02:00 EDT->01:00
// EST; Europe/Berlin 29 Mar 02:00 CET->03:00 CEST and 25 Oct 03:00 CEST->02:00 CET.
const NEXT_CASES: &[NextCase] = &[
    nc(
        "every minute",
        "* * * * *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &["2026-01-01T00:01:00Z", "2026-01-01T00:02:00Z"],
    ),
    nc(
        "every minute mid-minute",
        "* * * * *",
        "UTC",
        "2026-01-01T00:00:30Z",
        &["2026-01-01T00:01:00Z"],
    ),
    nc(
        "sub-second from",
        "* * * * *",
        "UTC",
        "2026-01-01T00:00:59.5Z",
        &["2026-01-01T00:01:00Z"],
    ),
    nc(
        "step",
        "*/15 * * * *",
        "UTC",
        "2026-01-01T00:07:00Z",
        &[
            "2026-01-01T00:15:00Z",
            "2026-01-01T00:30:00Z",
            "2026-01-01T00:45:00Z",
            "2026-01-01T01:00:00Z",
        ],
    ),
    nc(
        "start/step",
        "5/20 * * * *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &[
            "2026-01-01T00:05:00Z",
            "2026-01-01T00:25:00Z",
            "2026-01-01T00:45:00Z",
            "2026-01-01T01:05:00Z",
        ],
    ),
    nc(
        "range/step",
        "10-20/5 * * * *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &[
            "2026-01-01T00:10:00Z",
            "2026-01-01T00:15:00Z",
            "2026-01-01T00:20:00Z",
            "2026-01-01T01:10:00Z",
        ],
    ),
    nc(
        "list and range",
        "0 8-9,17 * * *",
        "UTC",
        "2026-01-01T08:30:00Z",
        &[
            "2026-01-01T09:00:00Z",
            "2026-01-01T17:00:00Z",
            "2026-01-02T08:00:00Z",
        ],
    ),
    nc(
        "leading zeros",
        "00 03 * * *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &["2026-01-01T03:00:00Z"],
    ),
    nc(
        "yearly fields",
        "0 0 1 1 *",
        "UTC",
        "2026-06-15T00:00:00Z",
        &["2027-01-01T00:00:00Z", "2028-01-01T00:00:00Z"],
    ),
    nc(
        "@yearly",
        "@yearly",
        "UTC",
        "2026-06-15T00:00:00Z",
        &["2027-01-01T00:00:00Z"],
    ),
    nc(
        "@annually",
        "@annually",
        "UTC",
        "2026-12-31T23:59:59Z",
        &["2027-01-01T00:00:00Z"],
    ),
    nc(
        "@monthly",
        "@monthly",
        "UTC",
        "2026-01-31T12:00:00Z",
        &["2026-02-01T00:00:00Z", "2026-03-01T00:00:00Z"],
    ),
    nc(
        "@weekly from Sunday",
        "@weekly",
        "UTC",
        "2026-03-01T00:00:00Z",
        &["2026-03-08T00:00:00Z"],
    ),
    nc(
        "@daily",
        "@daily",
        "UTC",
        "2026-03-01T00:00:00Z",
        &["2026-03-02T00:00:00Z"],
    ),
    nc(
        "@midnight",
        "@midnight",
        "UTC",
        "2026-03-01T23:00:00Z",
        &["2026-03-02T00:00:00Z"],
    ),
    nc(
        "@hourly",
        "@hourly",
        "UTC",
        "2026-03-01T00:30:00Z",
        &["2026-03-01T01:00:00Z", "2026-03-01T02:00:00Z"],
    ),
    nc(
        "leap day",
        "0 0 29 2 *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &["2028-02-29T00:00:00Z", "2032-02-29T00:00:00Z"],
    ),
    nc(
        "leap day across 2100",
        "0 0 29 2 *",
        "UTC",
        "2096-03-01T00:00:00Z",
        &["2104-02-29T00:00:00Z"],
    ),
    nc(
        "31st skips short months",
        "0 0 31 * *",
        "UTC",
        "2026-04-01T00:00:00Z",
        &[
            "2026-05-31T00:00:00Z",
            "2026-07-31T00:00:00Z",
            "2026-08-31T00:00:00Z",
            "2026-10-31T00:00:00Z",
        ],
    ),
    nc(
        "30 Feb never",
        "0 0 30 2 *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &[],
    ),
    nc(
        "31 Apr/Jun never",
        "0 0 31 4,6 *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &[],
    ),
    nc(
        "dom OR dow",
        "0 0 10 * 5",
        "UTC",
        "2026-03-07T00:00:00Z",
        &[
            "2026-03-10T00:00:00Z",
            "2026-03-13T00:00:00Z",
            "2026-03-20T00:00:00Z",
            "2026-03-27T00:00:00Z",
        ],
    ),
    nc(
        "first week OR Mondays",
        "0 0 1-7 * 1",
        "UTC",
        "2026-02-28T00:00:00Z",
        &[
            "2026-03-01T00:00:00Z",
            "2026-03-02T00:00:00Z",
            "2026-03-03T00:00:00Z",
            "2026-03-04T00:00:00Z",
            "2026-03-05T00:00:00Z",
            "2026-03-06T00:00:00Z",
            "2026-03-07T00:00:00Z",
            "2026-03-09T00:00:00Z",
        ],
    ),
    nc(
        "starred dom step ANDs with dow",
        "0 0 */2 * 1",
        "UTC",
        "2026-03-01T00:00:00Z",
        &[
            "2026-03-09T00:00:00Z",
            "2026-03-23T00:00:00Z",
            "2026-04-13T00:00:00Z",
            "2026-04-27T00:00:00Z",
        ],
    ),
    nc(
        "dom ? behaves as *",
        "0 12 ? * MON",
        "UTC",
        "2026-03-01T00:00:00Z",
        &["2026-03-02T12:00:00Z", "2026-03-09T12:00:00Z"],
    ),
    nc(
        "sunday as 7",
        "0 0 * * 7",
        "UTC",
        "2026-03-02T00:00:00Z",
        &["2026-03-08T00:00:00Z"],
    ),
    nc(
        "sunday as 0",
        "0 0 * * 0",
        "UTC",
        "2026-03-02T00:00:00Z",
        &["2026-03-08T00:00:00Z"],
    ),
    nc(
        "sunday by name",
        "0 0 * * Sun",
        "UTC",
        "2026-03-02T00:00:00Z",
        &["2026-03-08T00:00:00Z"],
    ),
    nc(
        "range through 7",
        "0 0 * * 5-7",
        "UTC",
        "2026-03-01T00:00:00Z",
        &[
            "2026-03-06T00:00:00Z",
            "2026-03-07T00:00:00Z",
            "2026-03-08T00:00:00Z",
            "2026-03-13T00:00:00Z",
        ],
    ),
    nc(
        "names mixed case",
        "0 9 * jan-MAR Mon-FRI",
        "UTC",
        "2026-03-31T09:00:00Z",
        &["2027-01-01T09:00:00Z", "2027-01-04T09:00:00Z"],
    ),
    nc(
        "weekdays",
        "30 8 * * 1-5",
        "UTC",
        "2026-03-06T09:00:00Z",
        &["2026-03-09T08:30:00Z"],
    ),
    nc(
        "seconds step",
        "*/10 * * * * *",
        "UTC",
        "2026-01-01T12:00:05Z",
        &["2026-01-01T12:00:10Z", "2026-01-01T12:00:20Z"],
    ),
    nc(
        "seconds fixed",
        "30 0 12 * * *",
        "UTC",
        "2026-01-01T00:00:00Z",
        &["2026-01-01T12:00:30Z", "2026-01-02T12:00:30Z"],
    ),
    nc(
        "seconds wrap minute",
        "0,30 * * * * *",
        "UTC",
        "2026-01-01T00:00:45Z",
        &["2026-01-01T00:01:00Z", "2026-01-01T00:01:30Z"],
    ),
    nc(
        "end of year rollover",
        "59 23 31 12 *",
        "UTC",
        "2026-12-31T23:59:00Z",
        &["2027-12-31T23:59:00Z"],
    ),
    nc(
        "in other zone",
        "0 9 * * *",
        "Asia/Tokyo",
        "2025-12-31T23:00:00Z",
        &["2026-01-01T09:00:00+09:00", "2026-01-02T09:00:00+09:00"],
    ),
    // America/New_York spring forward: 2026-03-08 02:00 EST -> 03:00 EDT.
    nc(
        "NY gap fixed job runs at jump",
        "30 2 * * *",
        "America/New_York",
        "2026-03-07T12:00:00-05:00",
        &["2026-03-08T03:00:00-04:00", "2026-03-09T02:30:00-04:00"],
    ),
    nc(
        "NY gap fixed job at 2:00",
        "0 2 * * *",
        "America/New_York",
        "2026-03-08T00:00:00-05:00",
        &["2026-03-08T03:00:00-04:00", "2026-03-09T02:00:00-04:00"],
    ),
    nc(
        "NY gap from last second before jump",
        "30 2 * * *",
        "America/New_York",
        "2026-03-08T01:59:59-05:00",
        &["2026-03-08T03:00:00-04:00"],
    ),
    nc(
        "NY gap from jump instant",
        "30 2 * * *",
        "America/New_York",
        "2026-03-08T03:00:00-04:00",
        &["2026-03-09T02:30:00-04:00"],
    ),
    nc(
        "NY gap list fires once",
        "0 2,3 * * *",
        "America/New_York",
        "2026-03-08T00:00:00-05:00",
        &["2026-03-08T03:00:00-04:00", "2026-03-09T02:00:00-04:00"],
    ),
    nc(
        "NY gap hour-wildcard skips",
        "30 * * * *",
        "America/New_York",
        "2026-03-08T01:30:00-05:00",
        &["2026-03-08T03:30:00-04:00"],
    ),
    nc(
        "NY gap interval continues",
        "*/15 * * * *",
        "America/New_York",
        "2026-03-08T01:45:00-05:00",
        &["2026-03-08T03:00:00-04:00", "2026-03-08T03:15:00-04:00"],
    ),
    nc(
        "NY gap minute-wildcard skips day",
        "*/5 2 * * *",
        "America/New_York",
        "2026-03-08T00:00:00-05:00",
        &["2026-03-09T02:00:00-04:00"],
    ),
    nc(
        "NY 03:00 job unaffected",
        "0 3 * * *",
        "America/New_York",
        "2026-03-08T00:00:00-05:00",
        &["2026-03-08T03:00:00-04:00", "2026-03-09T03:00:00-04:00"],
    ),
    nc(
        "NY gap seconds field",
        "15 30 2 * * *",
        "America/New_York",
        "2026-03-08T00:00:00-05:00",
        &["2026-03-08T03:00:00-04:00"],
    ),
    // America/New_York fall back: 2026-11-01 02:00 EDT -> 01:00 EST.
    nc(
        "NY overlap fixed job once",
        "30 1 * * *",
        "America/New_York",
        "2026-11-01T00:00:00-04:00",
        &["2026-11-01T01:30:00-04:00", "2026-11-02T01:30:00-05:00"],
    ),
    nc(
        "NY overlap from second occurrence",
        "30 1 * * *",
        "America/New_York",
        "2026-11-01T01:10:00-05:00",
        &["2026-11-02T01:30:00-05:00"],
    ),
    nc(
        "NY overlap wildcard keeps interval",
        "*/30 * * * *",
        "America/New_York",
        "2026-11-01T00:45:00-04:00",
        &[
            "2026-11-01T01:00:00-04:00",
            "2026-11-01T01:30:00-04:00",
            "2026-11-01T01:00:00-05:00",
            "2026-11-01T01:30:00-05:00",
            "2026-11-01T02:00:00-05:00",
        ],
    ),
    nc(
        "NY overlap hourly",
        "0 * * * *",
        "America/New_York",
        "2026-11-01T00:30:00-04:00",
        &[
            "2026-11-01T01:00:00-04:00",
            "2026-11-01T01:00:00-05:00",
            "2026-11-01T02:00:00-05:00",
        ],
    ),
    nc(
        "NY overlap 2:00 job",
        "0 2 * * *",
        "America/New_York",
        "2026-11-01T00:00:00-04:00",
        &["2026-11-01T02:00:00-05:00"],
    ),
    nc(
        "NY overlap minute-wildcard repeats",
        "*/20 1 * * *",
        "America/New_York",
        "2026-11-01T01:30:00-04:00",
        &[
            "2026-11-01T01:40:00-04:00",
            "2026-11-01T01:00:00-05:00",
            "2026-11-01T01:20:00-05:00",
            "2026-11-01T01:40:00-05:00",
            "2026-11-02T01:00:00-05:00",
        ],
    ),
    // Europe/Berlin: 2026-03-29 02:00 CET -> 03:00 CEST; 2026-10-25 03:00 CEST -> 02:00 CET.
    nc(
        "Berlin gap fixed",
        "30 2 * * *",
        "Europe/Berlin",
        "2026-03-28T12:00:00+01:00",
        &["2026-03-29T03:00:00+02:00", "2026-03-30T02:30:00+02:00"],
    ),
    nc(
        "Berlin gap 6-field",
        "0 30 2 * * *",
        "Europe/Berlin",
        "2026-03-28T12:00:00+01:00",
        &["2026-03-29T03:00:00+02:00"],
    ),
    nc(
        "Berlin overlap fixed once",
        "30 2 * * *",
        "Europe/Berlin",
        "2026-10-24T12:00:00+02:00",
        &["2026-10-25T02:30:00+02:00", "2026-10-26T02:30:00+01:00"],
    ),
    nc(
        "Berlin overlap after first",
        "15 2 * * *",
        "Europe/Berlin",
        "2026-10-25T02:30:00+02:00",
        &["2026-10-26T02:15:00+01:00"],
    ),
    nc(
        "Berlin overlap list wildcard hour",
        "15,45 * * * *",
        "Europe/Berlin",
        "2026-10-25T02:30:00+02:00",
        &[
            "2026-10-25T02:45:00+02:00",
            "2026-10-25T02:15:00+01:00",
            "2026-10-25T02:45:00+01:00",
            "2026-10-25T03:15:00+01:00",
        ],
    ),
    nc(
        "Berlin midnight unaffected",
        "0 0 * * *",
        "Europe/Berlin",
        "2026-03-28T12:00:00+01:00",
        &["2026-03-29T00:00:00+01:00", "2026-03-30T00:00:00+02:00"],
    ),
    nc(
        "Berlin weekly across DST",
        "0 2 * * 0",
        "Europe/Berlin",
        "2026-03-22T12:00:00+01:00",
        &["2026-03-29T03:00:00+02:00", "2026-04-05T02:00:00+02:00"],
    ),
];

#[test]
fn next_table_has_59_cases() {
    assert_eq!(NEXT_CASES.len(), 59);
}

#[test]
fn test_next() {
    let mut failures = Vec::new();
    for tc in NEXT_CASES {
        let loc = load_loc(tc.tz);
        let e = must_parse(tc.expr, &loc);
        let mut cur = must_time(tc.from);
        if tc.want.is_empty() {
            if let Some(got) = e.next(cur) {
                failures.push(format!(
                    "{}: next({}) = {}, want never",
                    tc.name,
                    tc.from,
                    show(Some(got), &loc)
                ));
            }
            continue;
        }
        for (i, w) in tc.want.iter().enumerate() {
            let got = e.next(cur);
            let want = must_time(w);
            if got != Some(want) {
                failures.push(format!(
                    "{}: {:?} step {i}: next({cur}) = {}, want {w}",
                    tc.name,
                    tc.expr,
                    show(got, &loc)
                ));
                break;
            }
            cur = want;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn test_prev_inverts_next() {
    for tc in NEXT_CASES.iter().filter(|tc| tc.want.len() >= 2) {
        let loc = load_loc(tc.tz);
        let e = must_parse(tc.expr, &loc);
        // The latest fire before want[i] is want[i-1].
        for i in 1..tc.want.len() {
            let target = must_time(tc.want[i]);
            let want = must_time(tc.want[i - 1]);
            assert_eq!(
                e.prev(target),
                Some(want),
                "{}: prev({})",
                tc.name,
                tc.want[i]
            );
        }
    }
}

#[test]
fn test_prev() {
    let cases = [
        (
            "0 0 29 2 *",
            "UTC",
            "2027-01-01T00:00:00Z",
            "2024-02-29T00:00:00Z",
        ),
        (
            "* * * * *",
            "UTC",
            "2026-01-01T00:00:30Z",
            "2026-01-01T00:00:00Z",
        ),
        (
            "* * * * *",
            "UTC",
            "2026-01-01T00:01:00Z",
            "2026-01-01T00:00:00Z",
        ),
        (
            "*/10 * * * * *",
            "UTC",
            "2026-01-01T00:00:00.5Z",
            "2026-01-01T00:00:00Z",
        ),
        (
            "0 0 1 1 *",
            "UTC",
            "2026-06-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
        ),
        (
            "30 2 * * *",
            "America/New_York",
            "2026-03-08T12:00:00-04:00",
            "2026-03-08T03:00:00-04:00",
        ),
        ("0 0 30 2 *", "UTC", "2026-01-01T00:00:00Z", ""),
    ];
    for (expr, tz, at, want) in cases {
        let e = must_parse(expr, &load_loc(tz));
        let got = e.prev(must_time(at));
        let want = (!want.is_empty()).then(|| must_time(want));
        assert_eq!(got, want, "{expr:?} prev({at})");
    }
}

// A zone jumping more than MAX_DST_SHIFT is not DST: the skipped day is simply skipped.
// Samoa skipped 30 Dec 2011 when it moved across the date line.
#[test]
fn test_large_offset_change_is_not_caught_up() {
    let loc = load_loc("Pacific/Apia");
    let e = must_parse("0 12 30 12 *", &loc);
    let from = jiff::civil::date(2011, 12, 29)
        .at(0, 0, 0, 0)
        .to_zoned(loc.clone())
        .unwrap()
        .timestamp();
    let got = e.next(from).unwrap().to_zoned(loc);
    assert_eq!(
        (got.year(), got.month(), got.day(), got.hour()),
        (2012, 12, 30, 12),
        "next = {got}"
    );
}

#[test]
fn test_next_is_strictly_after_and_matches() {
    let exprs = [
        "* * * * *",
        "*/7 * * * *",
        "0 0 * * 1",
        "15 3 1,15 * *",
        "*/13 */5 * * * *",
        "0 0 13 * 5",
        "@hourly",
    ];
    let start = must_time("2026-01-01T00:00:00Z");
    for ex in exprs {
        let e = must_parse(ex, &TimeZone::UTC);
        let mut cur = start;
        for _ in 0..500 {
            let n = e.next(cur).unwrap();
            assert!(n > cur, "{ex:?}: next({cur}) = {n} is not after");
            assert!(e.matches(n), "{ex:?}: next({cur}) = {n} does not match");
            cur = n;
        }
    }
}

#[test]
fn test_parse_errors() {
    let no_seconds = Options {
        location: TimeZone::UTC,
        seconds: false,
    };
    let cases: &[(&str, bool, &str)] = &[
        ("", true, "empty expression"),
        (
            "* * * *",
            true,
            "expected 5 fields (or 6 with seconds), got 4",
        ),
        ("* * * * * * *", true, "got 7"),
        ("* * * * * *", false, "seconds field not allowed"),
        ("* * * *", false, "expected 5 fields, got 4"),
        ("60 * * * *", true, "out of range 0-59"),
        ("* 24 * * *", true, "out of range 0-23"),
        ("* * 0 * *", true, "out of range 1-31"),
        ("* * 32 * *", true, "out of range 1-31"),
        ("* * * 13 *", true, "out of range 1-12"),
        ("* * * * 8", true, "out of range 0-7"),
        ("60 * * * * *", true, "second field"),
        ("*/0 * * * *", true, "step must be at least 1"),
        ("*/x * * * *", true, "invalid step"),
        ("*/ * * * *", true, "invalid step"),
        ("5-1 * * * *", true, "reversed"),
        ("0 18-06 * * *", true, "reversed"),
        ("a * * * *", true, "invalid value"),
        ("* * * foo *", true, "unknown name"),
        ("* * * * monday", true, "three-letter"),
        ("* * * * 1-2-3", true, "invalid number"),
        ("1,,2 * * * *", true, "empty list element"),
        ("-5 * * * *", true, "missing value"),
        ("? * * * *", true, "only allowed"),
        ("0~30 * * * *", true, "random ranges"),
        ("0 0 L * *", true, "Quartz"),
        ("0 0 15W * *", true, "Quartz"),
        ("0 0 * * 5#2", true, "Quartz"),
        ("99999999999 * * * *", true, "invalid number"),
        ("@Daily", true, "keywords are lowercase"),
        ("@every 5m", true, "unexpected text after keyword"),
        ("@fortnightly", true, "unknown keyword"),
        ("@daily extra", true, "unexpected text"),
    ];
    for &(expr, seconds, want) in cases {
        let opts = if seconds {
            Options::in_zone(TimeZone::UTC)
        } else {
            no_seconds.clone()
        };
        let err = match parse(expr, &opts) {
            Ok(_) => panic!("parse({expr:?}) succeeded, want error containing {want:?}"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains(want),
            "parse({expr:?}) = {err}, want it to contain {want:?}"
        );
        assert!(!err.is_reboot());
    }
}

#[test]
fn test_parse_error_messages_exact() {
    let cases = [
        (
            "0 18-06 * * *",
            "cronexpr: hour field \"18-06\": range 18-06 is reversed: cron does not wrap ranges (write 18-23,0-6)",
        ),
        (
            "61 * * * *",
            "cronexpr: minute field \"61\": value 61 out of range 0-59",
        ),
        (
            "* * * * monday",
            "cronexpr: day-of-week field \"monday\": unknown name \"monday\" (use three-letter names such as \"mon\")",
        ),
        (
            "* * * * 1-2-3",
            "cronexpr: day-of-week field \"1-2-3\": invalid number \"2-3\"",
        ),
        (
            "1,,2 * * * *",
            "cronexpr: minute field \"1,,2\": empty list element",
        ),
        (
            "0 0 LW * *",
            "cronexpr: day-of-month field \"LW\": Quartz-style L/W is not supported",
        ),
        ("@reboot", "cronexpr: @reboot has no periodic schedule"),
        (
            "@REBOOT",
            "cronexpr: unknown keyword \"@REBOOT\" (keywords are lowercase)",
        ),
        (
            "@daily\u{a0}x",
            "cronexpr: unknown keyword \"@daily\\u00a0x\"",
        ),
        (
            "@every\t5m",
            "cronexpr: unexpected text after keyword \"@every\"",
        ),
        (
            "* * * xyz\u{e9}a *",
            "cronexpr: month field \"xyz\u{e9}a\": unknown name \"xyz\u{e9}a\"",
        ),
        (
            "* * * FR\u{e9} *",
            "cronexpr: month field \"FR\u{e9}\": unknown name \"FR\u{e9}\"",
        ),
    ];
    for (expr, want) in cases {
        let err = parse(expr, &Options::in_zone(TimeZone::UTC)).err().unwrap();
        assert_eq!(err.to_string(), want);
    }
    let err = parse("5-1 * * * *", &Options::in_zone(TimeZone::UTC))
        .err()
        .unwrap();
    assert_eq!(
        (err.field(), err.value(), err.reason()),
        (
            Some("minute"),
            "5-1",
            "range 5-1 is reversed: cron does not wrap ranges (write 5-59,0-1)"
        )
    );
    let err = parse("", &Options::in_zone(TimeZone::UTC)).err().unwrap();
    assert_eq!((err.field(), err.value()), (None, ""));
    assert_eq!(
        (ParseError::Reboot.field(), ParseError::Reboot.value()),
        (None, "")
    );
    // Go lowercases U+0130 to a plain 'i', so "FRİ" is Friday.
    let e = parse("0 0 * * FR\u{130}", &Options::in_zone(TimeZone::UTC)).unwrap();
    assert_eq!(e.describe(), "at 00:00 on Friday (UTC)");
}

#[test]
fn test_parse_valid() {
    let cases = [
        ("*  *\t* * *", "* * * * *"),
        ("  0 0 * * SUN,sat ", "0 0 * * SUN,sat"),
        ("0 0 ? * MON-FRI", "0 0 ? * MON-FRI"),
        ("*/60 * * * *", "*/60 * * * *"),
        ("0 0 12 * * *", "0 0 12 * * *"),
        ("@daily", "@daily"),
        ("0 0 * * 7", "0 0 * * 7"),
        ("1-59/2 * * * *", "1-59/2 * * * *"),
    ];
    for (expr, want) in cases {
        let e = parse(expr, &Options::default()).unwrap_or_else(|e| panic!("parse({expr:?}): {e}"));
        assert_eq!(e.to_string(), want);
        assert_eq!(e.as_str(), want);
    }
    let e = must_parse("0 0 12 * * *", &TimeZone::UTC);
    assert!(e.has_seconds());
    assert_eq!(e.location(), &TimeZone::UTC);
    assert!(!must_parse("@daily", &TimeZone::UTC).has_seconds());
}

#[test]
fn test_reboot() {
    let err = parse("@reboot", &Options::default()).err().unwrap();
    assert_eq!(err, ParseError::Reboot);
    assert!(err.is_reboot());
}

#[test]
fn test_require_seconds() {
    let o = Options::in_zone(TimeZone::UTC);
    assert!(
        parse_with("* * * * *", &o, true).is_err(),
        "5-field accepted with require_seconds"
    );
    parse_with("* * * * * *", &o, true).unwrap();
    parse_with("@daily", &o, true).unwrap();
}

#[test]
fn test_fixed_time() {
    let cases = [
        ("30 2 * * *", true),
        ("0 0 1 1 *", true),
        ("*/5 2 * * *", false),
        ("30 * * * *", false),
        ("* * * * *", false),
        ("@daily", true),
        ("@hourly", false),
        ("*/10 30 2 * * *", true),
        ("0-30 2 * * *", true),
    ];
    for (expr, want) in cases {
        assert_eq!(
            must_parse(expr, &TimeZone::UTC).fixed_time(),
            want,
            "fixed_time({expr:?})"
        );
    }
}

#[test]
fn test_describe() {
    let cases = [
        ("* * * * *", "every minute"),
        ("*/5 * * * *", "every 5 minutes"),
        ("30 2 * * *", "at 02:30"),
        ("@daily", "at 00:00"),
        ("@hourly", "at minute 0, every hour"),
        ("0 9 * * 1-5", "at 09:00 on Monday through Friday"),
        ("0 0,12 * * *", "at 00:00 and 12:00"),
        ("*/15 9-17 * * *", "every 15 minutes, during 9 through 17"),
        ("0 0 1 * *", "at 00:00 on day-of-month 1"),
        ("0 0 13 * 5", "at 00:00 on day-of-month 13 or on Friday"),
        ("0 0 1 jan *", "at 00:00 on day-of-month 1 in January"),
        ("*/10 * * * * *", "every 10 seconds"),
        ("0 0 * * 7", "at 00:00 on Sunday"),
        // Beyond the Go table: every branch of describe.
        ("*/10 30 2 * * *", "every 10 seconds during 02:30"),
        ("15 30 2 * * *", "at 02:30:15"),
        ("15 30 2,14 * * *", "at 02:30:15 and 14:30:15"),
        (
            "0 0 1,2,3,4,5,6,7 * * *",
            "at minute 0, during 1, 2, 3, 4, 5, 6 and 7",
        ),
        ("*/5 0 * * * *", "every 5 seconds, at minute 0, every hour"),
        (
            "5-10/2 * * * *",
            "every 2 minutes from 5 through 10, every hour",
        ),
        ("5/20 3 * * *", "every 20 minutes starting at 5, during 3"),
        ("0 0 */2 * *", "at 00:00"), // Go: a starred dom is not described
        ("0 0 */2 * 1", "at 00:00 on Monday"),
        (
            "0 0 1/2 * *",
            "at 00:00 on day-of-month every 2 days starting at 1",
        ),
        ("0 0 ? * mon-fri", "at 00:00 on Monday through Friday"),
        (
            "0 0 * feb-mar,dec *",
            "at 00:00 in February through March and December",
        ),
        ("0 0 * */3 *", "at 00:00 in every 3 months"),
        ("0 0 * * */2", "at 00:00"),
        (
            "0 0 * * 1-5/2",
            "at 00:00 on every 2 days from Monday through Friday",
        ),
        (
            "0 0 * * Sat/1",
            "at 00:00 on every 1 days starting at Saturday",
        ),
        ("0 0 0 1 * 0", "at 00:00 on day-of-month 1 or on Sunday"),
        ("* 1 * * *", "every minute, during 1"),
        ("0 * * * * *", "every minute"),
        ("0-30 * * * *", "0 through 30, every hour"),
        ("0 0 1-5 * * *", "at minute 0, during 1 through 5"),
    ];
    let local = local();
    for (expr, want) in cases {
        assert_eq!(
            must_parse(expr, &local).describe(),
            want,
            "describe({expr:?})"
        );
    }
    assert_eq!(
        must_parse("0 3 * * *", &TimeZone::UTC).describe(),
        "at 03:00 (UTC)"
    );
    // A named zone is described with its name even when it is the local zone (as in Go,
    // where only time.Local itself is unnamed).
    for other in ["Asia/Tokyo", "Europe/Berlin"] {
        assert_eq!(
            must_parse("0 3 * * *", &load_loc(other)).describe(),
            format!("at 03:00 ({other})")
        );
    }
    if let Some(name) = TimeZone::system().iana_name() {
        assert_eq!(
            must_parse("0 3 * * *", &TimeZone::system()).describe(),
            format!("at 03:00 ({name})")
        );
    }
    assert_eq!(
        must_parse("0 3 * * *", &load_loc("Local")).describe(),
        "at 03:00"
    );
    assert_eq!(
        parse("0 3 * * *", &Options::default()).unwrap().describe(),
        "at 03:00"
    );
}

/// An independent, deliberately naive model of how cronie's main loop behaves: it wakes
/// every real minute, looks at the wall clock, and on a wall-clock jump applies cronie's
/// rules (fixed-time jobs catch up skipped minutes once, and do not run again for wall
/// times already seen; wildcard jobs only ever look at the current wall time). It returns
/// the fire instants in [from, to).
fn cronie_model(e: &Expression, from: i64, to: i64) -> Vec<i64> {
    let wall_of = |t: i64| next::wall_of(e, t);
    let minute = |w: i64| e.wall_matches(w);
    let mut out = Vec::new();
    let mut high_water = wall_of(from - 60);
    let mut prev = high_water;
    let mut m = from;
    while m < to {
        let w = wall_of(m);
        let mut fire = false;
        if e.fixed_time() {
            if w > high_water {
                // Catch up every wall minute skipped since the last one we saw.
                let mut c = prev + 60;
                while c <= w {
                    if c > high_water && minute(c) {
                        fire = true;
                    }
                    c += 60;
                }
            }
        } else {
            fire = minute(w);
        }
        if fire {
            out.push(m);
        }
        high_water = high_water.max(w);
        prev = w;
        m += 60;
    }
    out
}

#[test]
fn test_next_against_cronie_model() {
    let exprs = [
        "30 2 * * *",
        "0 2 * * *",
        "59 1 * * *",
        "0 3 * * *",
        "30 1 * * *",
        "0 1,2 * * *",
        "*/15 * * * *",
        "30 * * * *",
        "*/5 2 * * *",
        "*/20 1 * * *",
        "0 * * * *",
        "* * * * *",
        "15,45 1-3 * * *",
        "0 0 * * *",
        "7 2 8 3 *",
        "0 2 * * 0",
    ];
    let windows = [
        (
            "America/New_York",
            "2026-03-07T00:00:00Z",
            "2026-03-10T00:00:00Z",
        ),
        (
            "America/New_York",
            "2026-10-31T00:00:00Z",
            "2026-11-03T00:00:00Z",
        ),
        (
            "Europe/Berlin",
            "2026-03-28T00:00:00Z",
            "2026-03-31T00:00:00Z",
        ),
        (
            "Europe/Berlin",
            "2026-10-24T00:00:00Z",
            "2026-10-27T00:00:00Z",
        ),
        (
            "Australia/Lord_Howe",
            "2026-04-04T00:00:00Z",
            "2026-04-07T00:00:00Z",
        ), // 30-minute DST
        (
            "Australia/Lord_Howe",
            "2026-10-03T00:00:00Z",
            "2026-10-06T00:00:00Z",
        ),
    ];
    let mut failures = Vec::new();
    let mut checked = 0;
    for (tz, from, to) in windows {
        let loc = load_loc(tz);
        let (from, to) = (must_time(from), must_time(to));
        for ex in exprs {
            let e = must_parse(ex, &loc);
            let want = cronie_model(&e, from.as_second(), to.as_second());
            let mut got = Vec::new();
            let mut n = e.next(from - jiff::SignedDuration::from_secs(1));
            while let Some(t) = n.filter(|t| *t < to) {
                got.push(t.as_second());
                n = e.next(t);
            }
            checked += got.len();
            if got != want {
                failures.push(format!(
                    "{tz} {ex:?}: next gives {} fires, model {}: {got:?} vs {want:?}",
                    got.len(),
                    want.len()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(checked > 1000, "only {checked} fires compared");
}

#[test]
fn keywords_table() {
    assert_eq!(KEYWORDS.len(), 7);
    for (k, def) in KEYWORDS {
        let a = must_parse(k, &TimeZone::UTC);
        let b = must_parse(def, &TimeZone::UTC);
        let t = must_time("2026-05-05T05:05:05Z");
        assert_eq!(a.next(t), b.next(t), "{k}");
        assert_eq!(a.to_string(), *k);
    }
}

#[test]
fn matches_uses_location() {
    let ny = load_loc("America/New_York");
    let e = must_parse("0 9 * * *", &ny);
    assert!(e.matches(must_time("2026-01-05T09:00:00-05:00")));
    assert!(!e.matches(must_time("2026-01-05T09:00:00Z")));
    assert!(!e.matches(must_time("2026-01-05T09:00:01-05:00")));
    let before_epoch = must_parse("59 23 31 12 *", &TimeZone::UTC);
    assert!(before_epoch.matches(must_time("1969-12-31T23:59:00.5Z")));
    assert_eq!(
        before_epoch.prev(must_time("1970-01-01T00:00:00Z")),
        Some(must_time("1969-12-31T23:59:00Z"))
    );
}

#[test]
fn location_error_is_std_error() {
    let e: Box<dyn std::error::Error> = Box::new(load_location("Nope/Zone").unwrap_err());
    assert_eq!(e.to_string(), "unknown time zone Nope/Zone");
    let p: Box<dyn std::error::Error> = Box::new(ParseError::Reboot);
    assert_eq!(p.to_string(), "cronexpr: @reboot has no periodic schedule");
}

/// Go's Next never returns here: Go's Time.ZoneBounds reports an end equal to the instant
/// at 2040-12-31T00:00:00Z in America/New_York, so its segment loop does not advance. The
/// port uses jiff's transitions and continues past it.
#[test]
fn new_york_2040_year_boundary_does_not_hang() {
    let ny = load_loc("America/New_York");
    let e = must_parse("0 0 29 2 *", &ny);
    let mut t = must_time("2026-10-24T23:30:00Z");
    let mut got = Vec::new();
    for _ in 0..5 {
        t = e.next(t).unwrap();
        got.push(t.to_zoned(ny.clone()).date().to_string());
    }
    assert_eq!(
        got,
        [
            "2028-02-29",
            "2032-02-29",
            "2036-02-29",
            "2040-02-29",
            "2044-02-29"
        ]
    );
    let e = must_parse("0 0 1 1 *", &ny);
    assert_eq!(
        e.next(must_time("2040-12-30T00:00:00Z")),
        Some(must_time("2041-01-01T00:00:00-05:00"))
    );
}
