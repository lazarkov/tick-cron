use crate::{
    DAY_NAMES, Expression, MONTH_NAMES, local, lookup_name, parse_digits, tz::location_name,
};

const MONTHS: [&str; 13] = [
    "",
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 8] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

impl Expression {
    /// Returns a short English description, e.g. "at 02:30 on Monday through Friday" or
    /// "every 5 minutes". It is meant for humans and its wording may change. Schedules in
    /// a zone other than [`local`] end with the zone name, e.g. "(UTC)".
    pub fn describe(&self) -> String {
        let mut parts = vec![self.describe_time()];
        let days = self.describe_days();
        if !days.is_empty() {
            parts.push(days);
        }
        if self.loc != local() {
            parts.push(format!("({})", location_name(&self.loc)));
        }
        parts.join(" ")
    }

    fn describe_time(&self) -> String {
        let raw = self.raw();
        let (sec_raw, min_raw, hour_raw) = (raw[0].as_str(), raw[1].as_str(), raw[2].as_str());
        let (s, m, h) = (
            parse_digits(sec_raw),
            parse_digits(min_raw),
            parse_digits(hour_raw),
        );
        if let (Some(m), Some(h)) = (m, h) {
            return match s {
                Some(s) => format!("at {}", clock(h, m, s)),
                None => format!(
                    "{} during {}",
                    phrase(sec_raw, Unit::Second),
                    clock(h, m, 0)
                ),
            };
        }
        if let (Some(m), Some(s)) = (m, s)
            && hour_raw != "*"
            && let Some(hours) = plain_list(hour_raw)
            && hours.len() <= 6
        {
            let times: Vec<String> = hours.iter().map(|&hv| clock(hv, m, s)).collect();
            return format!("at {}", join_and(&times));
        }
        let mut out = Vec::new();
        if self.has_seconds() && sec_raw != "0" {
            out.push(phrase(sec_raw, Unit::Second));
        }
        if min_raw == "*" && !out.is_empty() {
            // "every 10 seconds" already covers every minute
        } else if let Some(m) = m {
            out.push(format!("at minute {m}"));
        } else {
            out.push(phrase(min_raw, Unit::Minute));
        }
        if hour_raw == "*" && (min_raw == "*" || min_raw.starts_with("*/")) {
        } else if hour_raw == "*" {
            out.push("every hour".into());
        } else {
            out.push(format!("during {}", phrase(hour_raw, Unit::Hour)));
        }
        out.join(", ")
    }

    fn describe_days(&self) -> String {
        let raw = self.raw();
        let (dom_raw, mon_raw, dow_raw) = (raw[3].as_str(), raw[4].as_str(), raw[5].as_str());
        let dom = if dom_raw.starts_with("*/") {
            phrase(dom_raw, Unit::Dom)
        } else {
            format!("day-of-month {}", phrase(dom_raw, Unit::Dom))
        };
        let dow = phrase(dow_raw, Unit::Dow);
        let days = match (self.dom_star(), self.dow_star()) {
            (false, false) => format!("on {dom} or on {dow}"),
            (false, true) => format!("on {dom}"),
            (true, false) => format!("on {dow}"),
            (true, true) => String::new(),
        };
        if mon_raw != "*" {
            let mon = format!("in {}", phrase(mon_raw, Unit::Month));
            if days.is_empty() {
                return mon;
            }
            return format!("{days} {mon}");
        }
        days
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Second,
    Minute,
    Hour,
    /// Day of month: "day", numbers.
    Dom,
    /// Day of week: "day", names.
    Dow,
    Month,
}

impl Unit {
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Unit::Second => ("second", "seconds"),
            Unit::Minute => ("minute", "minutes"),
            Unit::Hour => ("hour", "hours"),
            Unit::Dom | Unit::Dow => ("day", "days"),
            Unit::Month => ("month", "months"),
        }
    }

    /// Renders one value: a number, or a month/day name. Unknown text is kept.
    fn value(self, s: &str) -> String {
        let looked = parse_digits(s).or_else(|| match self {
            Unit::Month => lookup_name(MONTH_NAMES, s),
            // Go looks up day names for the "day" unit, so day-of-month accepts them too.
            Unit::Dom | Unit::Dow => lookup_name(DAY_NAMES, s),
            _ => None,
        });
        match (looked, self) {
            (None, _) => s.to_string(),
            (Some(v), Unit::Month) => MONTHS
                .get(v as usize)
                .map_or_else(|| v.to_string(), |n| (*n).to_string()),
            (Some(v), Unit::Dow) => DAYS
                .get(v as usize)
                .map_or_else(|| v.to_string(), |n| (*n).to_string()),
            (Some(v), _) => v.to_string(),
        }
    }
}

/// Renders one field.
fn phrase(raw: &str, unit: Unit) -> String {
    let (one, plural) = unit.words();
    let out: Vec<String> = raw
        .split(',')
        .map(|el| {
            let (rng, step) = match el.split_once('/') {
                Some((r, s)) => (r, Some(s)),
                None => (el, None),
            };
            let range = rng.split_once('-');
            match step {
                None if rng == "*" || rng == "?" => format!("every {one}"),
                Some(step) if rng == "*" || rng == "?" => format!("every {step} {plural}"),
                Some(step) => match range {
                    Some((a, b)) => format!(
                        "every {step} {plural} from {} through {}",
                        unit.value(a),
                        unit.value(b)
                    ),
                    None => format!("every {step} {plural} starting at {}", unit.value(rng)),
                },
                None => match range {
                    Some((a, b)) => format!("{} through {}", unit.value(a), unit.value(b)),
                    None => unit.value(rng),
                },
            }
        })
        .collect();
    join_and(&out)
}

fn plain_list(raw: &str) -> Option<Vec<u32>> {
    raw.split(',').map(parse_digits).collect()
}

fn clock(h: u32, m: u32, s: u32) -> String {
    if s != 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}")
    }
}

fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}
