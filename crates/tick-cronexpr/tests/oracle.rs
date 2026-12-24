//! Differential property tests: `Expression::next` against an independent brute-force
//! reference that steps through instants one minute (or one second) at a time, reads the
//! wall clock with jiff, matches the fields against sets computed by the test itself, and
//! applies the documented cronie DST rules (see the crate docs):
//!
//! - fixed-time jobs (minute and hour fields both explicit) whose wall time falls into a
//!   spring-forward gap of at most 3h fire once, at the instant of the jump;
//! - fixed-time jobs fire only in the first pass of a fall-back repeat of at most 3h;
//! - wildcard jobs and offset changes beyond 3h follow the plain wall clock.
//!
//! Instants are drawn near real transitions of zones with unusual rules (30-minute DST,
//! negative DST, DST at midnight, date-line jumps, a 2h DST) as well as uniformly.
//!
//! The case count is `TICK_FUZZ_CASES` (default 192 here; the parse-only fuzzers use 8x
//! that). Run long with e.g. `TICK_FUZZ_CASES=1000000 cargo test --release -p
//! tick-cronexpr --test oracle`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use tick_cronexpr::{Options, load_location, parse};

const ZONES: &[&str] = &[
    "UTC",
    "Europe/Berlin",
    "America/New_York",
    "Australia/Lord_Howe", // DST of 30 minutes
    "Europe/Dublin",       // "negative" DST in the tzdb
    "America/Santiago",    // transitions at midnight
    "America/Havana",      // transitions at 00:00 / 01:00
    "Asia/Tehran",         // DST at midnight, abolished in 2022
    "Pacific/Apia",        // skipped 2011-12-30 (24h jump)
    "Pacific/Kiritimati",  // skipped 1994-12-31 (24h jump)
    "Antarctica/Troll",    // 2h DST
    "Pacific/Chatham",     // +12:45 / +13:45
    "America/St_Johns",    // -03:30 / -02:30
    "Europe/Moscow",       // permanent changes 2011 and 2014
    "Asia/Kolkata",        // no DST
];

const MAX_DST_SHIFT: i64 = 3 * 3600;

fn cases(default: u32) -> u32 {
    std::env::var("TICK_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn zone(name: &str) -> TimeZone {
    static CACHE: OnceLock<Mutex<HashMap<String, TimeZone>>> = OnceLock::new();
    let mut m = CACHE.get_or_init(Default::default).lock().unwrap();
    m.entry(name.to_string())
        .or_insert_with(|| load_location(name).unwrap_or_else(|e| panic!("zone {name}: {e}")))
        .clone()
}

/// An offset change: at `at` the offset goes from `before` to `after` (seconds).
#[derive(Debug, Clone, Copy)]
struct Tr {
    at: i64,
    before: i64,
    after: i64,
}

fn secs(t: Timestamp) -> i64 {
    t.as_second()
}

fn ts(s: i64) -> Timestamp {
    Timestamp::from_second(s).unwrap()
}

fn offset(tz: &TimeZone, s: i64) -> i64 {
    i64::from(tz.to_offset(ts(s)).seconds())
}

/// Every offset change of `tz` in [from, to], straight from jiff.
fn transitions(tz: &TimeZone, from: i64, to: i64) -> Vec<Tr> {
    let mut out = Vec::new();
    for tr in tz.following(ts(from - 1)) {
        let at = secs(tr.timestamp());
        if at > to {
            break;
        }
        let (before, after) = (offset(tz, at - 1), i64::from(tr.offset().seconds()));
        if before != after {
            out.push(Tr { at, before, after });
        }
    }
    out
}

/// The transitions of a zone between 1995 and 2040 (where test instants come from).
fn zone_transitions(name: &str) -> Vec<Tr> {
    static CACHE: OnceLock<Mutex<HashMap<String, Vec<Tr>>>> = OnceLock::new();
    let mut m = CACHE.get_or_init(Default::default).lock().unwrap();
    m.entry(name.to_string())
        .or_insert_with(|| transitions(&zone(name), YEAR_1995, YEAR_2040))
        .clone()
}

const YEAR_1995: i64 = 788_918_400;
const YEAR_2040: i64 = 2_208_988_800;

// ---- generated expressions with their expected bit sets ----

#[derive(Debug, Clone, Copy)]
struct Spec {
    min: u32,
    max: u32,
    names: &'static [&'static str],
    ques: bool,
}

const SEC: Spec = Spec {
    min: 0,
    max: 59,
    names: &[],
    ques: false,
};
const MIN: Spec = Spec {
    min: 0,
    max: 59,
    names: &[],
    ques: false,
};
const HOUR: Spec = Spec {
    min: 0,
    max: 23,
    names: &[],
    ques: false,
};
const DOM: Spec = Spec {
    min: 1,
    max: 31,
    names: &[],
    ques: true,
};
const MONTH: Spec = Spec {
    min: 1,
    max: 12,
    names: &[
        "", "jan", "Feb", "MAR", "apr", "May", "jun", "jul", "AUG", "sep", "oct", "Nov", "dec",
    ],
    ques: false,
};
const DOW: Spec = Spec {
    min: 0,
    max: 7,
    names: &["sun", "Mon", "tue", "WED", "thu", "fri", "Sat"],
    ques: true,
};

#[derive(Debug, Clone)]
enum Elem {
    Star,
    Ques,
    StarStep(u32),
    Val(u32),
    Range(u32, u32),
    RangeStep(u32, u32, u32),
    ValStep(u32, u32),
}

/// Values the generator prefers for a field (near DST transitions for hours).
fn favoured(spec: Spec) -> Vec<u32> {
    match (spec.min, spec.max) {
        (0, 23) => vec![0, 1, 2, 3, 23],
        (1, 31) => vec![1, 15, 28, 29, 30, 31],
        (0, 7) => vec![0, 6, 7],
        (1, 12) => vec![2, 3, 10, 11],
        _ => vec![0, 30, 59],
    }
}

fn value(spec: Spec) -> BoxedStrategy<u32> {
    prop_oneof![spec.min..=spec.max, prop::sample::select(favoured(spec)),].boxed()
}

fn elem(spec: Spec) -> BoxedStrategy<Elem> {
    let (v, v2) = (value(spec), value(spec));
    let mut opts: Vec<(u32, BoxedStrategy<Elem>)> = vec![
        (3, Just(Elem::Star).boxed()),
        (2, (1u32..=13).prop_map(Elem::StarStep).boxed()),
        (4, v.clone().prop_map(Elem::Val).boxed()),
        (
            2,
            (v.clone(), v2.clone())
                .prop_map(|(a, b)| Elem::Range(a.min(b), a.max(b)))
                .boxed(),
        ),
        (
            1,
            (v.clone(), v2, 1u32..=7)
                .prop_map(|(a, b, s)| Elem::RangeStep(a.min(b), a.max(b), s))
                .boxed(),
        ),
        (
            1,
            (v, 1u32..=20)
                .prop_map(|(a, s)| Elem::ValStep(a, s))
                .boxed(),
        ),
    ];
    if spec.ques {
        opts.push((1, Just(Elem::Ques).boxed()));
    }
    proptest::strategy::Union::new_weighted(opts).boxed()
}

fn render_value(spec: Spec, v: u32, name: bool) -> String {
    match spec.names.get(v as usize) {
        Some(n) if name && !n.is_empty() => n.to_string(),
        _ => v.to_string(),
    }
}

/// A field: its text, its bit set and whether it starts with * or ?.
#[derive(Debug, Clone)]
struct Field {
    text: String,
    set: u64,
    star: bool,
}

fn field(spec: Spec) -> BoxedStrategy<Field> {
    (prop::collection::vec((elem(spec), any::<bool>()), 1..4))
        .prop_map(move |elems| {
            let mut set = 0u64;
            let mut parts = Vec::new();
            for (e, name) in &elems {
                let r = |v| render_value(spec, v, *name);
                let (lo, hi, step, text) = match *e {
                    Elem::Star => (spec.min, spec.max, 1, "*".to_string()),
                    Elem::Ques => (spec.min, spec.max, 1, "?".to_string()),
                    Elem::StarStep(s) => (spec.min, spec.max, s, format!("*/{s}")),
                    Elem::Val(a) => (a, a, 1, r(a)),
                    Elem::Range(a, b) => (a, b, 1, format!("{}-{}", r(a), r(b))),
                    Elem::RangeStep(a, b, s) => (a, b, s, format!("{}-{}/{s}", r(a), r(b))),
                    Elem::ValStep(a, s) => (a, spec.max, s, format!("{}/{s}", r(a))),
                };
                let mut v = lo;
                while v <= hi {
                    set |= 1 << v;
                    v += step;
                }
                parts.push(text);
            }
            if spec.max == 7 && set & (1 << 7) != 0 {
                set = (set & !(1 << 7)) | 1;
            }
            let text = parts.join(",");
            let star = text.starts_with('*') || (spec.ques && text.starts_with('?'));
            Field { text, set, star }
        })
        .boxed()
}

#[derive(Debug, Clone)]
struct Expr {
    text: String,
    seconds: bool,
    /// second, minute, hour, dom, month, dow
    f: [Field; 6],
}

impl Expr {
    fn fixed(&self) -> bool {
        !self.f[1].star && !self.f[2].star
    }

    fn day_ok(&self, dom: u32, dow: u32) -> bool {
        let d = self.f[3].set & (1 << dom) != 0;
        let w = self.f[5].set & (1 << dow) != 0;
        if self.f[3].star || self.f[5].star {
            d && w
        } else {
            d || w
        }
    }

    fn matches(&self, dt: DateTime) -> bool {
        let has = |i: usize, v: i64| self.f[i].set & (1 << v) != 0;
        has(0, dt.second().into())
            && has(1, dt.minute().into())
            && has(2, dt.hour().into())
            && has(4, dt.month().into())
            && self.day_ok(dt.day() as u32, dt.weekday().to_sunday_zero_offset() as u32)
    }
}

fn expr(seconds: bool) -> impl Strategy<Value = Expr> {
    let sec = if seconds {
        field(SEC).prop_map(Some).boxed()
    } else {
        Just(None).boxed()
    };
    (
        sec,
        field(MIN),
        field(HOUR),
        field(DOM),
        field(MONTH),
        field(DOW),
    )
        .prop_map(|(s, mi, h, d, mo, w)| {
            let seconds = s.is_some();
            let s = s.unwrap_or(Field {
                text: "0".into(),
                set: 1,
                star: false,
            });
            let mut parts = vec![];
            if seconds {
                parts.push(s.text.clone());
            }
            for x in [&mi, &h, &d, &mo, &w] {
                parts.push(x.text.clone());
            }
            Expr {
                text: parts.join(" "),
                seconds,
                f: [s, mi, h, d, mo, w],
            }
        })
}

// ---- the reference ----

fn wall(tz: &TimeZone, s: i64) -> DateTime {
    ts(s).to_zoned(tz.clone()).datetime()
}

fn utc_civil(w: i64) -> DateTime {
    ts(w).to_zoned(TimeZone::UTC).datetime()
}

/// Every fire time in (after, until], by brute force.
fn reference(e: &Expr, tz: &TimeZone, after: i64, until: i64) -> Vec<i64> {
    let step = if e.seconds { 1 } else { 60 };
    let trs = transitions(tz, after - 2 * 86400, until + 1);
    let fixed = e.fixed();
    let mut out = Vec::new();
    let mut u = (after + 1).div_euclid(step) * step;
    if u <= after {
        u += step;
    }
    let mut ti = 0; // trs[..ti] are at or before u
    while u <= until {
        while ti < trs.len() && trs[ti].at <= u {
            ti += 1;
        }
        let last = ti.checked_sub(1).map(|i| trs[i]);
        let mut fire = false;
        if e.matches(wall(tz, u)) {
            fire = true;
            // A fixed-time job does not fire in the second pass of a fall-back repeat.
            if let Some(tr) = last {
                let shift = tr.before - tr.after;
                let w = u + tr.after;
                if fixed && shift > 0 && shift <= MAX_DST_SHIFT && w < tr.at + tr.before {
                    fire = false;
                }
            }
        }
        if let Some(tr) = last.filter(|tr| tr.at == u) {
            let gap = tr.after - tr.before;
            if fixed && gap > 0 && gap <= MAX_DST_SHIFT {
                // Any skipped wall time that matches fires now.
                let mut w = tr.at + tr.before;
                while w < tr.at + tr.after && !fire {
                    fire = e.matches(utc_civil(w));
                    w += step;
                }
            }
        }
        if fire {
            out.push(u);
        }
        u += step;
    }
    out
}

// ---- instants ----

#[derive(Debug, Clone)]
struct Case {
    zone: &'static str,
    /// Seconds of the start instant, and extra nanoseconds (0..1e9).
    start: i64,
    nanos: i32,
}

fn instant(seconds: bool) -> impl Strategy<Value = Case> {
    let near = (
        prop::sample::select(ZONES),
        any::<prop::sample::Index>(),
        -36 * 3600i64..2 * 3600,
        0i32..1_000_000_000,
        any::<bool>(),
    )
        .prop_map(move |(zone, idx, delta, nanos, whole)| {
            let trs = zone_transitions(zone);
            let base = if trs.is_empty() {
                YEAR_1995 + (idx.index(1_000_000) as i64) * 1000
            } else {
                trs[idx.index(trs.len())].at
            };
            let delta = if seconds { delta / 12 } else { delta };
            // Often exactly on a minute or a transition, sometimes mid-second.
            let start = if whole {
                base + delta / 60 * 60
            } else {
                base + delta
            };
            Case {
                zone,
                start: if whole { start - 1 } else { start },
                nanos: if whole { 0 } else { nanos },
            }
        });
    let uniform = (
        prop::sample::select(ZONES),
        YEAR_1995..YEAR_2040,
        0i32..1_000_000_000,
    )
        .prop_map(|(zone, start, nanos)| Case { zone, start, nanos });
    prop_oneof![3 => near, 1 => uniform]
}

fn check_against_reference(e: &Expr, c: &Case) -> Result<(), TestCaseError> {
    let tz = zone(c.zone);
    let parsed = parse(&e.text, &Options::in_zone(tz.clone()))
        .map_err(|err| TestCaseError::fail(format!("{:?} rejected: {err}", e.text)))?;
    prop_assert_eq!(parsed.fixed_time(), e.fixed(), "fixed_time of {:?}", e.text);
    let horizon = if e.seconds { 6 * 3600 } else { 3 * 86400 };
    let until = c.start + horizon;
    let want = reference(e, &tz, c.start, until);

    let t0 = Timestamp::new(c.start, c.nanos).unwrap();
    let mut got = Vec::new();
    let mut t = t0;
    while let Some(n) = parsed.next(t) {
        prop_assert!(
            n > t,
            "{:?} in {}: next({t}) = {n} is not after",
            e.text,
            c.zone
        );
        prop_assert_eq!(n.subsec_nanosecond(), 0);
        if secs(n) > until {
            break;
        }
        got.push(secs(n));
        t = n;
        prop_assert!(got.len() <= 100_000, "runaway");
    }
    if got != want {
        let show = |v: &[i64]| -> Vec<String> {
            v.iter()
                .take(12)
                .map(|&s| ts(s).to_zoned(tz.clone()).to_string())
                .collect()
        };
        let first_diff = got.iter().zip(&want).position(|(a, b)| a != b);
        return Err(TestCaseError::fail(format!(
            "{:?} in {} from {}: got {} fires, want {}; first difference at index {:?}\n got  {:?}\n want {:?}",
            e.text,
            c.zone,
            t0.to_zoned(tz.clone()),
            got.len(),
            want.len(),
            first_diff,
            show(&got[first_diff.unwrap_or(0).saturating_sub(2)..]),
            show(&want[first_diff.unwrap_or(0).saturating_sub(2)..]),
        )));
    }
    // Monotonic in the start instant, including fractional starts.
    let probes = [
        c.start - 1,
        c.start,
        c.start + 1,
        c.start + 59,
        c.start + 3600,
    ];
    let mut prev: Option<Timestamp> = None;
    for p in probes {
        for nanos in [0, 1, 999_999_999] {
            let start = Timestamp::new(p, nanos).unwrap();
            let n = parsed.next(start);
            if let Some(n) = n {
                prop_assert!(n > start);
            }
            if let (Some(a), Some(b)) = (prev, n) {
                prop_assert!(a <= b, "{:?}: next not monotonic: {a} then {b}", e.text);
            }
            prev = n.or(prev);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(192), ..ProptestConfig::default() })]

    #[test]
    fn next_agrees_with_brute_force(e in expr(false), c in instant(false)) {
        check_against_reference(&e, &c)?;
    }

    #[test]
    fn next_with_seconds_agrees_with_brute_force(e in expr(true), c in instant(true)) {
        check_against_reference(&e, &c)?;
    }
}

// ---- parse never panics, on near-valid input ----

/// Mutates a valid expression: insert, delete or replace characters, or splice fields.
fn mutated() -> impl Strategy<Value = String> {
    let alphabet: Vec<char> = "0123456789*/,-?@ \tLW#~abcdefjmnoprstuvwyACDFJMNOSTW\u{0}é"
        .chars()
        .collect();
    (
        any::<bool>().prop_flat_map(expr),
        prop::collection::vec(
            (
                0u8..4,
                any::<prop::sample::Index>(),
                prop::sample::select(alphabet),
            ),
            1..5,
        ),
    )
        .prop_map(|(e, edits)| {
            let mut s: Vec<char> = e.text.chars().collect();
            for (op, at, ch) in edits {
                let i = at.index(s.len() + 1);
                match op {
                    0 => s.insert(i, ch),
                    1 if i < s.len() => {
                        s.remove(i);
                    }
                    2 if i < s.len() => s[i] = ch,
                    _ => {
                        let dup: Vec<char> = s[i.min(s.len())..].to_vec();
                        s.extend([' ']);
                        s.extend(dup);
                    }
                }
            }
            s.into_iter().collect()
        })
}

fn no_panic(s: &str) {
    let start: Timestamp = "2026-03-29T00:59:59Z".parse().unwrap();
    for z in ["UTC", "Europe/Berlin", "Australia/Lord_Howe"] {
        if let Ok(e) = parse(s, &Options::in_zone(zone(z))) {
            let n = e.next(start);
            assert!(n.is_none_or(|n| n > start), "{s:?}: next not after start");
            if let Some(n) = n {
                assert!(e.prev(n).is_none_or(|p| p < n));
            }
            let _ = e.describe();
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(192) * 8, ..ProptestConfig::default() })]

    #[test]
    fn parse_near_valid_never_panics(s in mutated()) {
        no_panic(&s);
    }

    #[test]
    fn parse_arbitrary_unicode_never_panics(s in "\\PC{0,60}") {
        no_panic(&s);
    }

    #[test]
    fn parse_huge_numbers_never_panic(
        fields in prop::collection::vec(
            prop_oneof![
                any::<u64>().prop_map(|v| v.to_string()),
                (any::<u32>(), any::<u32>()).prop_map(|(a, b)| format!("{a}-{b}")),
                (any::<u32>(), any::<u64>()).prop_map(|(a, b)| format!("{a}/{b}")),
                Just("*/18446744073709551616".to_string()),
                Just("0000000000000000000001".to_string()),
            ],
            5..=6,
        )
    ) {
        no_panic(&fields.join(" "));
    }
}

/// Hand-picked DST edge cases checked against the reference, so they run on every test
/// run regardless of what the generator draws.
#[test]
fn reference_agrees_on_known_dst_edges() {
    let cases: &[(&str, &str, &str)] = &[
        ("30 2 * * *", "America/New_York", "2026-03-07T12:00:00Z"),
        ("30 1 * * *", "America/New_York", "2026-10-31T12:00:00Z"),
        ("*/30 * * * *", "America/New_York", "2026-10-31T12:00:00Z"),
        ("0 2 * * *", "Europe/Berlin", "2026-03-28T12:00:00Z"),
        ("15 2 * * *", "Europe/Berlin", "2026-10-24T12:00:00Z"),
        (
            "0,30 2 * * *",
            "Australia/Lord_Howe",
            "2026-10-03T00:00:00Z",
        ),
        ("45 1 * * *", "Australia/Lord_Howe", "2026-04-04T00:00:00Z"),
        ("0 0 * * *", "America/Santiago", "2026-09-04T00:00:00Z"),
        ("30 0 * * *", "America/Havana", "2026-03-06T00:00:00Z"),
        ("0 12 * * *", "Pacific/Apia", "2011-12-28T00:00:00Z"),
        ("0 1-3 * * *", "Antarctica/Troll", "2026-03-27T00:00:00Z"),
        ("0 2 1-7 * 1", "Europe/Berlin", "2026-03-27T00:00:00Z"),
    ];
    for (text, z, start) in cases {
        let f: Vec<&str> = text.split(' ').collect();
        let set = |s: &str, spec: Spec| -> Field {
            // Only lists, ranges, * and */n here.
            let mut set = 0u64;
            for part in s.split(',') {
                let (r, step) = part
                    .split_once('/')
                    .map_or((part, 1), |(r, st)| (r, st.parse().unwrap()));
                let (lo, hi) = if r == "*" {
                    (spec.min, spec.max)
                } else if let Some((a, b)) = r.split_once('-') {
                    (a.parse().unwrap(), b.parse().unwrap())
                } else {
                    let v = r.parse().unwrap();
                    (v, v)
                };
                let mut v = lo;
                while v <= hi {
                    set |= 1 << v;
                    v += step;
                }
            }
            Field {
                text: s.into(),
                set,
                star: s.starts_with('*'),
            }
        };
        let e = Expr {
            text: text.to_string(),
            seconds: false,
            f: [
                Field {
                    text: "0".into(),
                    set: 1,
                    star: false,
                },
                set(f[0], MIN),
                set(f[1], HOUR),
                set(f[2], DOM),
                set(f[3], MONTH),
                set(f[4], DOW),
            ],
        };
        let start: Timestamp = start.parse().unwrap();
        let c = Case {
            zone: z,
            start: secs(start),
            nanos: 0,
        };
        check_against_reference(&e, &c).unwrap_or_else(|err| panic!("{err}"));
    }
}
