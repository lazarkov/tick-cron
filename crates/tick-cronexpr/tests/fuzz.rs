//! Port of FuzzParse (internal/cronexpr) as property tests: no panics, Next is after the
//! start and matches, Prev inverts Next, and the normalized form reparses to the same
//! schedule.

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use tick_cronexpr::{Options, load_location, parse};

const SEEDS: &[&str] = &[
    "* * * * *",
    "*/5 * * * *",
    "0 0 29 2 *",
    "0 0 1-7 * 1",
    "5/20 1-5,7 * jan-mar mon-fri",
    "*/10 * * * * *",
    "@daily",
    "@reboot",
    "0 0 30 2 *",
    "1,2,3-59/7 */3 ? * 0-7",
    "60 * * * *",
    "",
];

fn check(expr: &str) {
    let start: Timestamp = "2026-03-07T23:59:30Z".parse().unwrap();
    let utc = Options::in_zone(TimeZone::UTC);
    let Ok(e) = parse(expr, &utc) else { return };
    let n = e.next(start);
    if let Some(n) = n {
        assert!(n > start, "{expr:?}: next not after start: {n}");
        assert!(e.matches(n), "{expr:?}: next {n} does not match");
        let p = e.prev(n + SignedDuration::from_secs(1));
        assert_eq!(p, Some(n), "{expr:?}: prev(next+1s)");
    }
    let again = parse(&e.to_string(), &utc)
        .unwrap_or_else(|err| panic!("{:?} does not reparse: {err}", e.to_string()));
    assert_eq!(again.next(start), n, "reparsed {:?}", e.to_string());
    assert_eq!(
        again.describe(),
        e.describe(),
        "describe of {expr:?} is not stable"
    );
    let ny = load_location("America/New_York").unwrap_or(TimeZone::UTC);
    let e2 = parse(expr, &Options::in_zone(ny)).unwrap();
    if let Some(n2) = e2.next(start) {
        assert!(n2 > start, "{expr:?} in New York: next not after start");
    }
    let _ = e2.describe();
}

fn element() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("*".to_string()),
        Just("?".to_string()),
        (0u32..62).prop_map(|v| v.to_string()),
        (0u32..62, 0u32..62).prop_map(|(a, b)| format!("{a}-{b}")),
        (0u32..62, 0u32..70).prop_map(|(a, s)| format!("{a}/{s}")),
        (0u32..62, 0u32..62, 0u32..10).prop_map(|(a, b, s)| format!("{a}-{b}/{s}")),
        (0u32..10).prop_map(|s| format!("*/{s}")),
        prop::sample::select(vec![
            "jan", "FEB", "mar-Jun", "sun", "MON-fri", "sat/2", "L", "5#2", "1~5", "monday", "x"
        ])
        .prop_map(str::to_string),
    ]
}

fn field() -> impl Strategy<Value = String> {
    prop::collection::vec(element(), 1..4).prop_map(|v| v.join(","))
}

fn cron_like() -> impl Strategy<Value = String> {
    prop_oneof![
        prop::collection::vec(field(), 5..=5).prop_map(|v| v.join(" ")),
        prop::collection::vec(field(), 6..=6).prop_map(|v| v.join(" ")),
        prop::collection::vec(field(), 0..8).prop_map(|v| v.join(" \t")),
        prop::sample::select(SEEDS.to_vec()).prop_map(str::to_string),
        prop::sample::select(vec![
            "@yearly",
            "@annually",
            "@monthly",
            "@weekly",
            "@hourly",
            "@midnight",
            "@Daily",
            "@x y"
        ])
        .prop_map(str::to_string),
    ]
}

#[test]
fn seeds() {
    for s in SEEDS {
        check(s);
    }
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

proptest! {
    // PROPTEST_CASES overrides the case count (make fuzz-short).
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    #[test]
    fn structured_expressions(expr in cron_like()) {
        check(&expr);
    }

    #[test]
    fn arbitrary_strings(expr in "\\PC{0,40}") {
        check(&expr);
    }

    #[test]
    fn arbitrary_cron_charset(expr in "[0-9*/,?\\- a-zA-Z@#~L]{0,30}") {
        check(&expr);
    }
}
