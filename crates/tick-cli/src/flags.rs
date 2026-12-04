//! A small port of Go's `flag` package, so `tick` accepts exactly the flags the Go agent did:
//! `-name`, `--name`, `-name=value`, `-name value`, booleans without a value, `--` as the end
//! of flags, and Go-style errors and usage output.
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::time::Duration;
use tick_assert::go;

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Bool(bool),
    Str(String),
    Int(i64),
    Dur(Duration),
    List(Vec<String>),
}

#[derive(Debug, Clone)]
struct Flag {
    usage: String,
    default: Value,
    value: Value,
}

/// Why parsing stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlagError {
    /// `-h` or `-help`: usage was printed.
    Help,
    /// A bad flag or value; the message and usage were printed.
    Bad(String),
}

/// A set of flags for one subcommand.
pub struct FlagSet {
    name: String,
    flags: BTreeMap<String, Flag>,
    set: HashSet<String>,
    /// Printed before the flag defaults by [`FlagSet::print_usage`].
    pub usage: String,
}

impl FlagSet {
    pub fn new(name: &str) -> FlagSet {
        FlagSet {
            name: name.to_string(),
            flags: BTreeMap::new(),
            set: HashSet::new(),
            usage: String::new(),
        }
    }

    fn define(&mut self, name: &str, v: Value, usage: &str) {
        self.flags.insert(
            name.to_string(),
            Flag {
                usage: usage.to_string(),
                default: v.clone(),
                value: v,
            },
        );
    }

    pub fn bool(&mut self, name: &str, default: bool, usage: &str) {
        self.define(name, Value::Bool(default), usage);
    }

    pub fn string(&mut self, name: &str, default: &str, usage: &str) {
        self.define(name, Value::Str(default.to_string()), usage);
    }

    pub fn int(&mut self, name: &str, default: i64, usage: &str) {
        self.define(name, Value::Int(default), usage);
    }

    pub fn duration(&mut self, name: &str, default: Duration, usage: &str) {
        self.define(name, Value::Dur(default), usage);
    }

    /// A repeatable string flag.
    pub fn list(&mut self, name: &str, usage: &str) {
        self.define(name, Value::List(Vec::new()), usage);
    }

    fn value(&self, name: &str) -> &Value {
        &self
            .flags
            .get(name)
            .unwrap_or_else(|| panic!("flag {name} not defined"))
            .value
    }

    pub fn get_bool(&self, name: &str) -> bool {
        matches!(self.value(name), Value::Bool(true))
    }

    pub fn get_str(&self, name: &str) -> String {
        match self.value(name) {
            Value::Str(s) => s.clone(),
            v => panic!("flag {name} is not a string: {v:?}"),
        }
    }

    pub fn get_int(&self, name: &str) -> i64 {
        match self.value(name) {
            Value::Int(n) => *n,
            v => panic!("flag {name} is not an int: {v:?}"),
        }
    }

    pub fn get_dur(&self, name: &str) -> Duration {
        match self.value(name) {
            Value::Dur(d) => *d,
            v => panic!("flag {name} is not a duration: {v:?}"),
        }
    }

    pub fn get_list(&self, name: &str) -> Vec<String> {
        match self.value(name) {
            Value::List(l) => l.clone(),
            v => panic!("flag {name} is not a list: {v:?}"),
        }
    }

    /// Whether the flag was given on the command line.
    pub fn is_set(&self, name: &str) -> bool {
        self.set.contains(name)
    }

    fn set_value(&mut self, name: &str, raw: &str) -> Result<(), String> {
        let f = self.flags.get_mut(name).expect("checked by caller");
        f.value = match &f.value {
            Value::Bool(_) => Value::Bool(tick_scheduler::parse_bool(raw).ok_or("parse error")?),
            Value::Str(_) => Value::Str(raw.to_string()),
            Value::Int(_) => Value::Int(tick_assert::parse_go_int(raw).ok_or("parse error")?),
            Value::Dur(_) => {
                Value::Dur(go::parse_duration(raw).map_err(|_| "parse error".to_string())?)
            }
            Value::List(l) => {
                let mut l = l.clone();
                l.push(raw.to_string());
                Value::List(l)
            }
        };
        self.set.insert(name.to_string());
        Ok(())
    }

    /// Parses flags up to the first non-flag argument (or `--`) and returns the rest.
    /// On error, the message and usage go to `out`, like Go's `flag.ContinueOnError`.
    pub fn parse(
        &mut self,
        args: &[String],
        out: &mut dyn Write,
    ) -> Result<Vec<String>, FlagError> {
        let mut i = 0;
        while i < args.len() {
            let s = &args[i];
            if s.len() < 2 || !s.starts_with('-') {
                break;
            }
            let mut minuses = 1;
            if s.as_bytes()[1] == b'-' {
                minuses = 2;
                if s.len() == 2 {
                    i += 1; // "--" terminates the flags
                    break;
                }
            }
            let name_val = &s[minuses..];
            if name_val.starts_with('-') || name_val.starts_with('=') {
                return Err(self.fail(out, format!("bad flag syntax: {s}")));
            }
            let (name, value) = match name_val.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (name_val, None),
            };
            i += 1;
            let Some(f) = self.flags.get(name) else {
                if name == "help" || name == "h" {
                    let _ = self.print_usage(out);
                    return Err(FlagError::Help);
                }
                return Err(self.fail(out, format!("flag provided but not defined: -{name}")));
            };
            if matches!(f.value, Value::Bool(_)) {
                let v = value.unwrap_or("true");
                if let Err(e) = self.set_value(name, v) {
                    return Err(self.fail(
                        out,
                        format!("invalid boolean value {} for -{name}: {e}", go::quote(v)),
                    ));
                }
                continue;
            }
            let v = match value {
                Some(v) => v.to_string(),
                None if i < args.len() => {
                    i += 1;
                    args[i - 1].clone()
                }
                None => return Err(self.fail(out, format!("flag needs an argument: -{name}"))),
            };
            if let Err(e) = self.set_value(name, &v) {
                return Err(self.fail(
                    out,
                    format!("invalid value {} for flag -{name}: {e}", go::quote(&v)),
                ));
            }
        }
        Ok(args[i..].to_vec())
    }

    fn fail(&self, out: &mut dyn Write, msg: String) -> FlagError {
        let _ = writeln!(out, "{msg}");
        let _ = self.print_usage(out);
        FlagError::Bad(msg)
    }

    /// Prints the usage text and every flag with its default, like Go's `PrintDefaults`.
    pub fn print_usage(&self, out: &mut dyn Write) -> std::io::Result<()> {
        if self.usage.is_empty() {
            writeln!(out, "Usage of {}:", self.name)?;
        } else {
            writeln!(out, "{}", self.usage)?;
        }
        for (name, f) in &self.flags {
            let ty = match f.default {
                Value::Bool(_) => "",
                Value::Str(_) => " string",
                Value::Int(_) => " int",
                Value::Dur(_) => " duration",
                Value::List(_) => " value",
            };
            let head = format!("  -{name}{ty}");
            let sep = if head.len() <= 4 { "\t" } else { "\n    \t" };
            let default = match &f.default {
                Value::Bool(false) | Value::List(_) => String::new(),
                Value::Str(s) if s.is_empty() => String::new(),
                Value::Int(0) => String::new(),
                Value::Dur(d) if d.is_zero() => String::new(),
                Value::Bool(true) => " (default true)".to_string(),
                Value::Str(s) => format!(" (default {})", go::quote(s)),
                Value::Int(n) => format!(" (default {n})"),
                Value::Dur(d) => format!(" (default {})", go::format_duration(*d)),
            };
            writeln!(
                out,
                "{head}{sep}{}{default}",
                f.usage.replace('\n', "\n    \t")
            )?;
        }
        Ok(())
    }
}

/// Parses flags that may appear before or after positional arguments (`tick logs backup
/// --failed`). Everything after `--` is positional.
pub fn parse_flags(
    fs: &mut FlagSet,
    args: &[String],
    out: &mut dyn Write,
) -> Result<Vec<String>, FlagError> {
    let (mut rest, tail) = match args.iter().position(|a| a == "--") {
        Some(i) => (args[..i].to_vec(), args[i + 1..].to_vec()),
        None => (args.to_vec(), Vec::new()),
    };
    let mut pos = Vec::new();
    loop {
        rest = fs.parse(&rest, out)?;
        if rest.is_empty() {
            pos.extend(tail);
            return Ok(pos);
        }
        pos.push(rest.remove(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn set() -> FlagSet {
        let mut fs = FlagSet::new("x");
        fs.bool("failed", false, "only failures");
        fs.string("since", "", "since");
        fs.int("n", 10, "count");
        fs.duration("timeout", Duration::ZERO, "limit");
        fs.duration("backoff", Duration::from_secs(10), "wait");
        fs.list("expect", "assertion\nrepeatable");
        fs.bool("lock", true, "lock");
        fs.string("shell", "/bin/sh", "shell");
        fs
    }

    #[test]
    fn test_parse_flags() {
        let mut fs = set();
        let mut out = Vec::new();
        let pos = parse_flags(
            &mut fs,
            &args(&["backup", "--failed", "--since", "24h", "--", "ls", "-la"]),
            &mut out,
        )
        .unwrap();
        assert!(
            fs.get_bool("failed") && fs.get_str("since") == "24h",
            "parsed"
        );
        assert_eq!(pos.join(" "), "backup ls -la");
        assert!(fs.is_set("since") && !fs.is_set("n"));
    }

    #[test]
    fn go_flag_forms() {
        let mut fs = set();
        let mut out = Vec::new();
        let rest = fs
            .parse(
                &args(&[
                    "-n=3",
                    "-timeout",
                    "1m30s",
                    "--lock=false",
                    "-expect",
                    "a=1",
                    "--expect=b",
                    "-",
                    "x",
                ]),
                &mut out,
            )
            .unwrap();
        assert_eq!(rest, args(&["-", "x"]));
        assert_eq!(fs.get_int("n"), 3);
        assert_eq!(fs.get_dur("timeout"), Duration::from_secs(90));
        assert!(!fs.get_bool("lock"));
        assert_eq!(fs.get_list("expect"), args(&["a=1", "b"]));
        assert_eq!(fs.get_dur("backoff"), Duration::from_secs(10));
        assert_eq!(fs.get_str("shell"), "/bin/sh");
    }

    #[test]
    fn go_flag_errors() {
        for (a, want) in [
            (vec!["--nope"], "flag provided but not defined: -nope"),
            (vec!["-n"], "flag needs an argument: -n"),
            (
                vec!["-n", "x"],
                "invalid value \"x\" for flag -n: parse error",
            ),
            (
                vec!["-lock=maybe"],
                "invalid boolean value \"maybe\" for -lock: parse error",
            ),
            (vec!["---x"], "bad flag syntax: ---x"),
            (vec!["-=x"], "bad flag syntax: -=x"),
            (
                vec!["-timeout", "5"],
                "invalid value \"5\" for flag -timeout: parse error",
            ),
        ] {
            let mut fs = set();
            let mut out = Vec::new();
            assert_eq!(
                fs.parse(&args(&a), &mut out),
                Err(FlagError::Bad(want.to_string())),
                "{a:?}"
            );
            let text = String::from_utf8(out).unwrap();
            assert!(
                text.starts_with(want) && text.contains("Usage of x:"),
                "{text}"
            );
        }
        let mut fs = set();
        fs.usage = "usage: x [flags]".into();
        let mut out = Vec::new();
        assert_eq!(fs.parse(&args(&["-h"]), &mut out), Err(FlagError::Help));
        let text = String::from_utf8(out).unwrap();
        for want in [
            "usage: x [flags]",
            "  -backoff duration\n    \twait (default 10s)",
            "  -expect value\n    \tassertion\n    \trepeatable\n",
            "  -failed\n    \tonly failures\n",
            "  -n int\n    \tcount (default 10)",
            "  -shell string\n    \tshell (default \"/bin/sh\")",
            "  -lock\n    \tlock (default true)",
        ] {
            assert!(text.contains(want), "usage lacks {want:?}:\n{text}");
        }
    }
}
