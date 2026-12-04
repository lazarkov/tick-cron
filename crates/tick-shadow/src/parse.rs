//! Log line parsing: timestamps, cron process lines, and the per-PID follow-up messages.
use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::{Offset, TimeZone};
use regex::Regex;
use std::collections::HashMap;
use std::io::BufRead;
use std::sync::LazyLock;

/// One job execution seen in the log.
#[derive(Debug, Clone, PartialEq)]
pub struct Observed {
    /// When cron started it (the CMD line).
    pub time: Timestamp,
    /// `None` if the log does not say.
    pub ended: Option<Timestamp>,
    pub host: String,
    /// Cron child PID.
    pub pid: i64,
    pub user: String,
    pub command: String,
    pub exit_code: i32,
    /// A log line reported the exit status (Debian cron logs only failures).
    pub exit_known: bool,
    pub notes: Vec<String>,
}

impl Observed {
    /// Whether the log showed a non-zero exit status.
    pub fn failed(&self) -> bool {
        self.exit_known && self.exit_code != 0
    }
}

// Go's \s and \d are ASCII-only; spell the classes out so Rust's Unicode classes do not widen them.
static PROC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^\t\n\f\r ]+)\[([0-9]+)\]:[\t\n\f\r ]?(.*)$").expect("valid regex")
});
static MSG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\(([^)]*)\) ([^\t\n\f\r ]+) \((.*)\)[\t\n\f\r ]*$").expect("valid regex")
});
static EXIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"failed with exit status ([0-9]+)").expect("valid regex"));
static BBOX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^USER ([^\t\n\f\r ]+) pid +([0-9]+) cmd (.*)$").expect("valid regex")
});
static PAM_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^pam_unix\(cron[d]?:session\): session closed").expect("valid regex")
});
static SYSLOG_T: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Z][a-z]{2} [ 0-3][0-9] [0-9][0-9]:[0-9][0-9]:[0-9][0-9] ")
        .expect("valid regex")
});

/// Turns log lines into observed runs. Feed it lines in log order.
pub struct Parser {
    reference: Option<Timestamp>,
    tz: TimeZone,
    out: Vec<Observed>,
    open: HashMap<(String, i64), usize>,
}

/// Parses a decimal like Go's `strconv.Atoi` on a digits-only string: out-of-range values clamp.
fn atoi_digits(s: &str) -> i64 {
    s.parse::<i64>().unwrap_or(i64::MAX)
}

/// Go's `filepath.Base`.
pub(crate) fn base(p: &str) -> &str {
    if p.is_empty() {
        return ".";
    }
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return "/";
    }
    t.rsplit('/').next().unwrap_or(t)
}

impl Parser {
    /// A parser. `reference` is "now" for year inference on timestamps without a year
    /// (default: the current time); `tz` is the zone of timestamps without an offset
    /// (default: the system zone).
    pub fn new(reference: Option<Timestamp>, tz: Option<TimeZone>) -> Parser {
        Parser {
            reference,
            tz: tz.unwrap_or_else(TimeZone::system),
            out: Vec::new(),
            open: HashMap::new(),
        }
    }

    fn reference(&self) -> Timestamp {
        self.reference.unwrap_or_else(Timestamp::now)
    }

    /// Parses one log line; lines that are not from cron are ignored. It never panics.
    pub fn feed(&mut self, line: &str) {
        let line = line.trim_end_matches(['\r', '\n']);
        let Some((ts, rest)) = self.timestamp(line) else {
            return;
        };
        let Some((host, rest)) = rest.split_once(' ') else {
            return;
        };
        let Some(m) = PROC_RE.captures(rest) else {
            return;
        };
        let proc = base(&m[1]).to_lowercase();
        if proc != "cron" && proc != "crond" {
            return;
        }
        let pid = atoi_digits(&m[2]);
        let msg = m[3].trim();
        let key = (host.to_string(), pid);

        if let Some(bm) = BBOX_RE.captures(msg) {
            // busybox: the job's own PID is in the message
            let o = Observed {
                time: ts,
                ended: None,
                host: host.to_string(),
                pid: atoi_digits(&bm[2]),
                user: bm[1].to_string(),
                command: unescape(&bm[3]),
                exit_code: 0,
                exit_known: false,
                notes: vec![],
            };
            self.out.push(o);
            return;
        }
        if PAM_END.is_match(msg) {
            if let Some(i) = self.open.remove(&key) {
                self.out[i].ended = Some(ts);
            }
            return;
        }
        let Some(mm) = MSG_RE.captures(msg) else {
            return;
        };
        let (user, kind, body) = (&mm[1], &mm[2], &mm[3]);
        match kind {
            "CMD" => {
                self.out.push(Observed {
                    time: ts,
                    ended: None,
                    host: host.to_string(),
                    pid,
                    user: user.to_string(),
                    command: unescape(body),
                    exit_code: 0,
                    exit_known: false,
                    notes: vec![],
                });
                self.open.insert(key, self.out.len() - 1);
            }
            "CMDEND" => {
                if let Some(i) = self.open.remove(&key) {
                    self.out[i].ended = Some(ts);
                }
            }
            "error" => {
                if let Some(&i) = self.open.get(&key) {
                    let o = &mut self.out[i];
                    if let Some(em) = EXIT_RE.captures(body) {
                        o.exit_code = atoi_digits(&em[1])
                            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                            as i32;
                        o.exit_known = true;
                    } else {
                        o.notes.push(format!("cron error: {body}"));
                    }
                }
            }
            "info" => {
                if let Some(&i) = self.open.get(&key)
                    && body.contains("discarding output")
                {
                    self.out[i]
                        .notes
                        .push("output discarded (no MTA installed)".to_string());
                }
            }
            "MAIL" => {
                if let Some(&i) = self.open.get(&key)
                    && body.contains("status")
                {
                    self.out[i]
                        .notes
                        .push(format!("mailing output failed: {body}"));
                }
            }
            _ => {}
        }
    }

    /// Every run seen so far, in log order.
    pub fn observed(&self) -> Vec<Observed> {
        self.out.clone()
    }

    /// Parses the leading timestamp and returns the rest of the line.
    fn timestamp<'a>(&self, line: &'a str) -> Option<(Timestamp, &'a str)> {
        if line.len() >= 16 && SYSLOG_T.is_match(line) {
            // The regex guarantees the first 16 bytes are ASCII.
            let b = line.as_bytes();
            let month = month_number(&line[0..3])?;
            let d1 = if b[4] == b'0' { b' ' } else { b[4] }; // journalctl pads the day with 0, syslog with a space
            let day = if d1 == b' ' {
                i32::from(b[5] - b'0')
            } else {
                i32::from(d1 - b'0') * 10 + i32::from(b[5] - b'0')
            };
            let num = |i: usize| i32::from(b[i] - b'0') * 10 + i32::from(b[i + 1] - b'0');
            let (h, mi, s) = (num(7), num(10), num(13));
            // Go validates the day against the month in a leap year (no year in the stamp).
            if day < 1 || day > days_in(month, 2000) || h >= 24 || mi >= 60 || s >= 60 {
                return None;
            }
            let reference = self.reference();
            let year = reference.to_zoned(self.tz.clone()).year();
            let mk = |y: i16| -> Option<Timestamp> {
                // time.Date normalizes (Feb 29 in a common year is Mar 1).
                let date = Date::new(y, month as i8, 1)
                    .ok()?
                    .checked_add(jiff::Span::new().days(i64::from(day - 1)))
                    .ok()?;
                let dt = date.at(h as i8, mi as i8, s as i8, 0);
                Some(dt.to_zoned(self.tz.clone()).ok()?.timestamp())
            };
            let mut t = mk(year)?;
            if t > tick_assert::go::add_nanos(reference, 24 * tick_assert::go::HOUR) {
                // December lines read in January
                t = mk(year.checked_sub(1)?)?;
            }
            return Some((t, line[16..].trim_start_matches(' ')));
        }
        let (field, rest) = line.split_once(' ')?;
        let fb = field.as_bytes();
        if fb.len() < 19 || fb[4] != b'-' || fb[10] != b'T' {
            return None;
        }
        let t = parse_iso(fb, &self.tz)?;
        Some((t, rest.trim_start_matches(' ')))
    }
}

fn month_number(s: &str) -> Option<i32> {
    const NAMES: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    NAMES.iter().position(|n| *n == s).map(|i| i as i32 + 1)
}

fn is_leap(y: i32) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in(month: i32, year: i32) -> i32 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// A byte cursor for the ISO timestamp layouts.
struct Cur<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cur<'_> {
    fn digits(&mut self, n: usize) -> Option<i32> {
        let s = self.b.get(self.i..self.i + n)?;
        if !s.iter().all(u8::is_ascii_digit) {
            return None;
        }
        self.i += n;
        Some(s.iter().fold(0, |a, d| a * 10 + i32::from(d - b'0')))
    }

    fn lit(&mut self, c: u8) -> Option<()> {
        (self.b.get(self.i) == Some(&c)).then(|| self.i += 1)
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn is_digit_at(&self, i: usize) -> bool {
        self.b.get(i).is_some_and(u8::is_ascii_digit)
    }
}

/// Parses Go's layouts `RFC3339Nano`, `2006-01-02T15:04:05.999999999-0700` and
/// `2006-01-02T15:04:05` (in `tz`), tried in that order.
fn parse_iso(b: &[u8], tz: &TimeZone) -> Option<Timestamp> {
    let mut c = Cur { b, i: 0 };
    let year = c.digits(4)?;
    c.lit(b'-')?;
    let month = c.digits(2)?;
    c.lit(b'-')?;
    let day = c.digits(2)?;
    c.lit(b'T')?;
    // Go's "15" accepts one or two digits.
    let hour = if c.is_digit_at(c.i + 1) {
        c.digits(2)?
    } else {
        c.digits(1)?
    };
    c.lit(b':')?;
    let min = c.digits(2)?;
    c.lit(b':')?;
    let sec = c.digits(2)?;
    let mut nanos = 0i32;
    // A fractional second (with . or ,) is accepted after the seconds in every layout.
    if matches!(c.peek(), Some(b'.' | b',')) && c.is_digit_at(c.i + 1) {
        c.i += 1;
        let start = c.i;
        while c.is_digit_at(c.i) {
            c.i += 1;
        }
        let frac = &b[start..c.i];
        for k in 0..9 {
            nanos = nanos * 10 + frac.get(k).map_or(0, |d| i32::from(d - b'0'));
        }
    }
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in(month, year)
        || hour >= 24
        || min >= 60
        || sec >= 60
    {
        return None;
    }
    let dt = DateTime::new(
        year as i16,
        month as i8,
        day as i8,
        hour as i8,
        min as i8,
        sec as i8,
        nanos,
    )
    .ok()?;
    let rest = &b[c.i..];
    let offset = match rest {
        [] => return Some(dt.to_zoned(tz.clone()).ok()?.timestamp()),
        [b'Z'] => 0,
        [s @ (b'+' | b'-'), h1, h2, b':', m1, m2] | [s @ (b'+' | b'-'), h1, h2, m1, m2] => {
            let mut z = Cur {
                b: &[*h1, *h2, *m1, *m2],
                i: 0,
            };
            let (hh, mm) = (z.digits(2)?, z.digits(2)?);
            if hh > 24 || mm > 60 {
                return None;
            }
            let secs = hh * 3600 + mm * 60;
            if *s == b'-' { -secs } else { secs }
        }
        _ => return None,
    };
    let off = Offset::from_seconds(offset).ok()?;
    Some(dt.to_zoned(TimeZone::fixed(off)).ok()?.timestamp())
}

/// Reads a whole log and returns the observed runs. Lines are decoded as lossy UTF-8.
pub fn parse_log<R: BufRead>(
    mut r: R,
    reference: Option<Timestamp>,
    tz: Option<TimeZone>,
) -> std::io::Result<Vec<Observed>> {
    let mut p = Parser::new(reference, tz);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if r.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        p.feed(&String::from_utf8_lossy(&buf));
    }
    Ok(p.observed())
}

/// Undoes rsyslog's `#NNN` octal escaping of control characters.
pub(crate) fn unescape(s: &str) -> String {
    if !s.contains("#0") {
        return s.to_string();
    }
    let b = s.as_bytes();
    let oct = |c: u8| (b'0'..=b'7').contains(&c);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' && i + 3 < b.len() && oct(b[i + 1]) && oct(b[i + 2]) && oct(b[i + 3]) {
            let n = u32::from(b[i + 1] - b'0') * 64
                + u32::from(b[i + 2] - b'0') * 8
                + u32::from(b[i + 3] - b'0');
            // Go's ParseUint(_, 8, 8) returns 255 for values out of range.
            out.push(n.min(255) as u8);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
