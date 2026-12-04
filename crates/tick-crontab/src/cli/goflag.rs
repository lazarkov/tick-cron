//! A faithful subset of Go's `flag` package (ContinueOnError), plus cmd/tick's
//! coreFlagArgs, which allows flags after positional arguments.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use tick_cronexpr::gofmt::quote;

#[derive(Debug, Clone)]
enum Value {
    Bool(bool),
    Int(i64),
    Str(String),
}

#[derive(Debug, Clone)]
struct Flag {
    usage: &'static str,
    default: Value,
}

/// Flag definitions and the usage header printed before the defaults.
pub(crate) struct FlagSet {
    header: &'static str,
    defs: BTreeMap<&'static str, Flag>,
}

/// Flag values after parsing.
pub(crate) struct Values {
    values: BTreeMap<&'static str, Value>,
    set: BTreeSet<String>,
}

pub(crate) struct Parsed {
    pub positional: Vec<String>,
    pub flags: Values,
}

impl Values {
    pub(crate) fn bool(&self, name: &str) -> bool {
        matches!(self.values.get(name), Some(Value::Bool(true)))
    }
    pub(crate) fn int(&self, name: &str) -> i64 {
        match self.values.get(name) {
            Some(Value::Int(n)) => *n,
            _ => 0,
        }
    }
    pub(crate) fn string(&self, name: &str) -> &str {
        match self.values.get(name) {
            Some(Value::Str(s)) => s,
            _ => "",
        }
    }
    /// Reports whether the flag was given on the command line (Go's FlagSet.Visit).
    pub(crate) fn is_set(&self, name: &str) -> bool {
        self.set.contains(name)
    }
}

impl FlagSet {
    pub(crate) fn new(header: &'static str) -> Self {
        FlagSet {
            header,
            defs: BTreeMap::new(),
        }
    }
    pub(crate) fn bool(&mut self, name: &'static str, usage: &'static str) {
        self.defs.insert(
            name,
            Flag {
                usage,
                default: Value::Bool(false),
            },
        );
    }
    pub(crate) fn int(&mut self, name: &'static str, default: i64, usage: &'static str) {
        self.defs.insert(
            name,
            Flag {
                usage,
                default: Value::Int(default),
            },
        );
    }
    pub(crate) fn string(&mut self, name: &'static str, usage: &'static str) {
        self.defs.insert(
            name,
            Flag {
                usage,
                default: Value::Str(String::new()),
            },
        );
    }

    /// The custom Usage function of the Go commands: the header, then PrintDefaults.
    pub(crate) fn usage(&self, w: &mut dyn Write) {
        let _ = writeln!(w, "{}", self.header);
        for (name, flag) in &self.defs {
            let mut b = format!("  -{name}");
            match flag.default {
                Value::Bool(_) => {}
                Value::Int(_) => b.push_str(" int"),
                Value::Str(_) => b.push_str(" string"),
            }
            b.push_str(if b.len() <= 4 { "\t" } else { "\n    \t" });
            b.push_str(&flag.usage.replace('\n', "\n    \t"));
            match &flag.default {
                Value::Int(n) if *n != 0 => b.push_str(&format!(" (default {n})")),
                Value::Str(s) if !s.is_empty() => b.push_str(&format!(" (default {})", quote(s))),
                _ => {}
            }
            let _ = writeln!(w, "{b}");
        }
    }

    /// cmd/tick's coreFlagArgs: parses flags anywhere in `args`, keeping positional
    /// arguments in order. Everything after the first "--" is positional. On a usage error
    /// (already reported on `stderr`) it returns `None`.
    pub(crate) fn parse_core(&self, args: &[String], stderr: &mut dyn Write) -> Option<Parsed> {
        let (mut args, tail): (&[String], &[String]) = match args.iter().position(|a| a == "--") {
            Some(i) => (&args[..i], &args[i + 1..]),
            None => (args, &[]),
        };
        let mut v = Values {
            values: self
                .defs
                .iter()
                .map(|(k, f)| (*k, f.default.clone()))
                .collect(),
            set: BTreeSet::new(),
        };
        let mut pos = Vec::new();
        loop {
            args = self.parse(args, &mut v, stderr)?;
            let Some((first, rest)) = args.split_first() else {
                pos.extend(tail.iter().cloned());
                return Some(Parsed {
                    positional: pos,
                    flags: v,
                });
            };
            // Parse stopped at a positional argument (or a lone "-"): keep it, continue after it.
            pos.push(first.clone());
            args = rest;
        }
    }

    /// FlagSet.Parse: returns the arguments left after the flags.
    fn parse<'a>(
        &self,
        mut args: &'a [String],
        v: &mut Values,
        stderr: &mut dyn Write,
    ) -> Option<&'a [String]> {
        loop {
            let Some(s) = args.first() else {
                return Some(args);
            };
            let sb = s.as_bytes();
            if sb.len() < 2 || sb[0] != b'-' {
                return Some(args);
            }
            let mut minuses = 1;
            if sb[1] == b'-' {
                minuses = 2;
                if sb.len() == 2 {
                    return Some(&args[1..]); // "--" terminates the flags
                }
            }
            let mut name = &s[minuses..];
            if name.starts_with(['-', '=']) {
                return self.fail(stderr, format!("bad flag syntax: {s}"));
            }
            args = &args[1..];
            let mut value = None;
            if let Some(i) = name[1..].find('=') {
                value = Some(&name[i + 2..]);
                name = &name[..i + 1];
            }
            let Some((key, flag)) = self.defs.get_key_value(name) else {
                if name == "help" || name == "h" {
                    self.usage(stderr);
                    return None;
                }
                return self.fail(stderr, format!("flag provided but not defined: -{name}"));
            };
            let parsed = match flag.default {
                Value::Bool(_) => match value.map_or(Some(true), parse_bool) {
                    Some(b) => Value::Bool(b),
                    None => {
                        let value = value.unwrap_or_default();
                        return self.fail(
                            stderr,
                            format!(
                                "invalid boolean value {} for -{name}: parse error",
                                quote(value)
                            ),
                        );
                    }
                },
                _ => {
                    let value = match value {
                        Some(value) => value,
                        None => match args.split_first() {
                            Some((next, rest)) => {
                                args = rest;
                                next.as_str()
                            }
                            None => {
                                return self
                                    .fail(stderr, format!("flag needs an argument: -{name}"));
                            }
                        },
                    };
                    match flag.default {
                        Value::Int(_) => match parse_int(value) {
                            Ok(n) => Value::Int(n),
                            Err(e) => {
                                return self.fail(
                                    stderr,
                                    format!("invalid value {} for flag -{name}: {e}", quote(value)),
                                );
                            }
                        },
                        _ => Value::Str(value.to_string()),
                    }
                }
            };
            v.values.insert(key, parsed);
            v.set.insert(name.to_string());
        }
    }

    fn fail<T>(&self, stderr: &mut dyn Write, msg: String) -> Option<T> {
        let _ = writeln!(stderr, "{msg}");
        self.usage(stderr);
        None
    }
}

/// strconv.ParseBool.
fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

const PARSE_ERROR: &str = "parse error";
const RANGE_ERROR: &str = "value out of range";

/// strconv.ParseInt(s, 0, 64), with the flag package's error texts.
fn parse_int(s: &str) -> Result<i64, &'static str> {
    if s.is_empty() {
        return Err(PARSE_ERROR);
    }
    let (neg, body) = match s.as_bytes()[0] {
        b'+' => (false, &s[1..]),
        b'-' => (true, &s[1..]),
        _ => (false, s),
    };
    let un = match parse_uint(body) {
        Err(e) if e == PARSE_ERROR => return Err(e),
        Err(_) => u64::MAX,
        Ok(n) => n,
    };
    let cutoff = 1u64 << 63;
    if (!neg && un >= cutoff) || (neg && un > cutoff) {
        return Err(RANGE_ERROR);
    }
    Ok(if neg {
        (un as i64).wrapping_neg()
    } else {
        un as i64
    })
}

/// strconv.ParseUint(s, 0, 64).
fn parse_uint(s0: &str) -> Result<u64, &'static str> {
    let b = s0.as_bytes();
    if b.is_empty() {
        return Err(PARSE_ERROR);
    }
    let lower = |c: u8| c | 0x20;
    let (base, digits): (u64, &[u8]) = if b[0] == b'0' {
        match b.get(1).map(|&c| lower(c)) {
            Some(b'b') if b.len() >= 3 => (2, &b[2..]),
            Some(b'o') if b.len() >= 3 => (8, &b[2..]),
            Some(b'x') if b.len() >= 3 => (16, &b[2..]),
            _ => (8, &b[1..]),
        }
    } else {
        (10, b)
    };
    let cutoff = u64::MAX / base + 1;
    let mut underscores = false;
    let mut n: u64 = 0;
    for &c in digits {
        let d = match c {
            b'_' => {
                underscores = true;
                continue;
            }
            b'0'..=b'9' => u64::from(c - b'0'),
            _ if lower(c).is_ascii_lowercase() => u64::from(lower(c) - b'a' + 10),
            _ => return Err(PARSE_ERROR),
        };
        if d >= base {
            return Err(PARSE_ERROR);
        }
        if n >= cutoff {
            return Err(RANGE_ERROR);
        }
        n = n
            .checked_mul(base)
            .and_then(|m| m.checked_add(d))
            .ok_or(RANGE_ERROR)?;
    }
    if underscores && !underscore_ok(s0) {
        return Err(PARSE_ERROR);
    }
    Ok(n)
}

/// strconv's underscoreOK: underscores only between digits (or after a base prefix).
fn underscore_ok(s: &str) -> bool {
    let mut b = s.as_bytes();
    let lower = |c: u8| c | 0x20;
    let mut saw = b'^';
    if !b.is_empty() && (b[0] == b'-' || b[0] == b'+') {
        b = &b[1..];
    }
    let mut hex = false;
    let mut i = 0;
    if b.len() >= 2 && b[0] == b'0' && matches!(lower(b[1]), b'b' | b'o' | b'x') {
        i = 2;
        saw = b'0';
        hex = lower(b[1]) == b'x';
    }
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c.is_ascii_digit() || (hex && (b'a'..=b'f').contains(&lower(c))) {
            saw = b'0';
            continue;
        }
        if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
            continue;
        }
        if saw == b'_' {
            return false;
        }
        saw = b'!';
    }
    saw != b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints_like_go() {
        let cases: &[(&str, Result<i64, &str>)] = &[
            ("10", Ok(10)),
            ("+3", Ok(3)),
            ("-3", Ok(-3)),
            ("0x1F", Ok(31)),
            ("0o17", Ok(15)),
            ("017", Ok(15)),
            ("0b101", Ok(5)),
            ("0", Ok(0)),
            ("1_000", Ok(1000)),
            ("0x_1f", Ok(31)),
            ("_1", Err(PARSE_ERROR)),
            ("1__0", Err(PARSE_ERROR)),
            ("1_", Err(PARSE_ERROR)),
            ("0x", Err(PARSE_ERROR)),
            ("08", Err(PARSE_ERROR)),
            ("", Err(PARSE_ERROR)),
            ("+", Err(PARSE_ERROR)),
            ("x", Err(PARSE_ERROR)),
            ("1.5", Err(PARSE_ERROR)),
            ("9223372036854775807", Ok(i64::MAX)),
            ("-9223372036854775808", Ok(i64::MIN)),
            ("9223372036854775808", Err(RANGE_ERROR)),
            ("-9223372036854775809", Err(RANGE_ERROR)),
            ("99999999999999999999", Err(RANGE_ERROR)),
            ("0xffffffffffffffffff", Err(RANGE_ERROR)),
        ];
        for (s, want) in cases {
            assert_eq!(parse_int(s), *want, "parse_int({s:?})");
        }
        assert!(underscore_ok("0b_1") && !underscore_ok("0_x1") && underscore_ok("-1_2"));
        assert!(!underscore_ok("1_x") && !underscore_ok("1_"));
    }

    #[test]
    fn bools_like_go() {
        for t in ["1", "t", "T", "TRUE", "true", "True"] {
            assert_eq!(parse_bool(t), Some(true));
        }
        for f in ["0", "f", "F", "FALSE", "false", "False"] {
            assert_eq!(parse_bool(f), Some(false));
        }
        assert_eq!(parse_bool("yes"), None);
    }
}
