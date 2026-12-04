//! `tick validate` and `tick next`, ported from cmd/tick/cmd_validate.go and cmd_next.go.
//! Flags are parsed exactly like Go's `flag` package (single or double dash, `-n=3` or
//! `-n 3`, flags after positional arguments), and output matches the Go commands byte for
//! byte.

use std::io::{Read, Write};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use tick_cronexpr::{Expression, Options, ParseError, load_location};

use crate::{Kind, Severity, kind_for_path};

mod goflag;
mod gotime;

use goflag::{FlagSet, Parsed};

/// Writes to a sink, ignoring errors (like Go's fmt.Fprintf in the commands).
macro_rules! out {
    ($w:expr, $($arg:tt)*) => {{
        let _ = writeln!($w, $($arg)*);
    }};
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// Formats an I/O error like Go's *os.PathError: "open /x: no such file or directory".
pub(crate) fn path_error(op: &str, path: &str, err: &std::io::Error) -> String {
    let mut msg = err.to_string();
    if err.raw_os_error().is_some()
        && let Some(i) = msg.rfind(" (os error ")
    {
        msg.truncate(i);
    }
    let mut chars = msg.chars();
    let msg = match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => msg,
    };
    format!("{op} {path}: {msg}")
}

/// Implements `tick validate [--system|--user] [-q] [file…]`. It prints one
/// "file:line: warning|error: message" line per diagnostic on stdout and a per-file
/// summary on stderr. It returns 1 if any file has an error or cannot be read, 2 on usage
/// errors, else 0.
pub fn validate_main(
    args: &[String],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stdin: &mut dyn Read,
) -> i32 {
    let mut fs = FlagSet::new(
        "usage: tick validate [--system|--user] [-q] [file…]\n\n\
         Parses crontab files (\"-\" or no file: stdin) and prints file:line: severity: message.\n\
         /etc/crontab and /etc/cron.d/* are read in system format automatically. Exits 1 on any error.\n\nflags:",
    );
    fs.bool(
        "system",
        "system crontab format (user column after the schedule)",
    );
    fs.bool(
        "user",
        "user crontab format, even for /etc/crontab and /etc/cron.d/* paths",
    );
    fs.bool("q", "no per-file summary");
    let Some(Parsed {
        mut positional,
        flags,
    }) = fs.parse_core(args, stderr)
    else {
        return 2;
    };
    let (system, user, quiet) = (flags.bool("system"), flags.bool("user"), flags.bool("q"));
    if system && user {
        out!(
            stderr,
            "tick validate: --system and --user are mutually exclusive"
        );
        return 2;
    }
    if positional.is_empty() {
        positional.push("-".into());
    }
    let mut exit = 0;
    for path in &positional {
        let kind = if system {
            Kind::System
        } else if user {
            Kind::User
        } else {
            kind_for_path(path)
        };
        let (name, f) = if path == "-" {
            ("<stdin>", crate::parse(&mut *stdin, "<stdin>", kind))
        } else {
            match std::fs::File::open(path) {
                Ok(fh) => (path.as_str(), crate::parse(fh, path, kind)),
                Err(err) => {
                    out!(stderr, "tick validate: {}", path_error("open", path, &err));
                    exit = 1;
                    continue;
                }
            }
        };
        let (mut nerr, mut nwarn) = (0, 0);
        for d in &f.diagnostics {
            out!(stdout, "{name}:{}: {}: {}", d.line, d.severity, d.message);
            if d.severity == Severity::Error {
                nerr += 1;
            } else {
                nwarn += 1;
            }
        }
        if let Some(err) = &f.read_error {
            let file = if path == "-" {
                "/dev/stdin"
            } else {
                path.as_str()
            };
            out!(
                stderr,
                "tick validate: {name}: {}",
                path_error("read", file, err)
            );
            exit = 1;
        }
        if nerr > 0 {
            exit = 1;
        }
        if !quiet {
            out!(
                stderr,
                "{name}: {kind} crontab, {}, {}, {}",
                plural(f.entries.len(), "entry", "entries"),
                plural(nerr, "error", "errors"),
                plural(nwarn, "warning", "warnings")
            );
        }
    }
    exit
}

/// Implements `tick next [-n N] [--tz Zone] [--from TIME] [--system] <expr | file>`.
/// `now` is the start time when --from is not given.
pub fn next_main(
    args: &[String],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    now: Timestamp,
) -> i32 {
    let mut fs = FlagSet::new(
        "usage: tick next [-n N] [--tz Zone] [--from TIME] [--system] <expr | crontab-file>\n\n\
         Prints the next fire times of a schedule expression (quote it: tick next '*/5 * * * *')\n\
         or of every entry in a crontab file.\n\nflags:",
    );
    fs.int(
        "n",
        10,
        "number of fire times (default 10 for an expression, 5 per entry for a file)",
    );
    fs.string(
        "tz",
        "time zone for the schedule (default: local; CRON_TZ in a file wins)",
    );
    fs.string("from", "start time, RFC 3339 (default: now)");
    fs.bool("system", "read the file in system format (user column)");
    let Some(Parsed {
        positional: pos,
        flags,
    }) = fs.parse_core(args, stderr)
    else {
        return 2;
    };
    if pos.is_empty() {
        fs.usage(stderr);
        return 2;
    }
    let mut count = flags.int("n");
    if count < 1 {
        out!(stderr, "tick next: -n must be at least 1");
        return 2;
    }
    let tz = flags.string("tz");
    let loc = if tz.is_empty() {
        tick_cronexpr::local()
    } else {
        match load_location(tz) {
            Ok(loc) => loc,
            Err(_) => {
                out!(
                    stderr,
                    "tick next: unknown time zone {}",
                    tick_cronexpr::gofmt::quote(tz)
                );
                return 2;
            }
        }
    };
    let mut start = now;
    let from = flags.string("from");
    if !from.is_empty() {
        match gotime::parse_rfc3339(from) {
            Ok(t) => start = t,
            Err(msg) => {
                out!(stderr, "tick next: --from: {msg}");
                return 2;
            }
        }
    }

    if pos.len() == 1 && std::fs::metadata(&pos[0]).is_ok_and(|m| m.is_file()) {
        if !flags.is_set("n") {
            count = 5;
        }
        return next_file(
            &pos[0],
            flags.bool("system"),
            &loc,
            start,
            count,
            stdout,
            stderr,
        );
    }
    let expr = pos.join(" ");
    match tick_cronexpr::parse(&expr, &Options::in_zone(loc)) {
        Err(ParseError::Reboot) => {
            out!(
                stdout,
                "@reboot: runs once when tick starts; no periodic fire times"
            );
            0
        }
        Err(err) => {
            if pos.len() == 1 && !expr.contains([' ', '\t']) && !expr.starts_with('@') {
                out!(
                    stderr,
                    "tick next: {} is neither a readable file nor a schedule",
                    tick_cronexpr::gofmt::quote(&expr)
                );
            } else {
                out!(stderr, "tick next: {err}");
            }
            1
        }
        Ok(s) => {
            out!(stderr, "{s}: {}", s.describe());
            print_times(stdout, "", &s, start, count);
            0
        }
    }
}

fn print_times(w: &mut dyn Write, indent: &str, s: &Expression, start: Timestamp, count: i64) {
    let mut t = start;
    for i in 0..count {
        let Some(n) = s.next(t) else {
            if i == 0 {
                out!(w, "{indent}never (no matching time within 10 years)");
            }
            return;
        };
        t = n;
        out!(w, "{indent}{}", gotime::format_next(t, s.location()));
    }
}

fn next_file(
    path: &str,
    system: bool,
    loc: &TimeZone,
    start: Timestamp,
    count: i64,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let fh = match std::fs::File::open(path) {
        Ok(fh) => fh,
        Err(err) => {
            out!(stderr, "tick next: {}", path_error("open", path, &err));
            return 1;
        }
    };
    let kind = if system {
        Kind::System
    } else {
        kind_for_path(path)
    };
    let f = crate::parse(fh, path, kind);
    if let Some(err) = &f.read_error {
        out!(stderr, "tick next: {}", path_error("read", path, err));
        return 1;
    }
    let mut exit = 0;
    for d in f
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
    {
        out!(stderr, "{path}:{}: {}: {}", d.line, d.severity, d.message);
        exit = 1;
    }
    for (i, e) in f.entries.iter().enumerate() {
        if i > 0 {
            out!(stdout, "");
        }
        let mut head = format!("{path}:{}: {}", e.line, e.schedule);
        if !e.user.is_empty() {
            head.push(' ');
            head.push_str(&e.user);
        }
        head.push(' ');
        head.push_str(&e.command);
        if let Some(name) = e
            .annotations
            .as_ref()
            .and_then(|a| a.get("name"))
            .filter(|n| !n.is_empty())
        {
            head.push_str("  [");
            head.push_str(name);
            head.push(']');
        }
        out!(stdout, "{head}");
        match e.expr(loc) {
            Err(err) if err.is_reboot() => out!(stdout, "  runs once when tick starts"),
            Err(err) => {
                out!(stdout, "  cannot evaluate: {err}");
                exit = 1;
            }
            Ok(s) => {
                out!(stdout, "  {}", s.describe());
                print_times(stdout, "  ", &s, start, count);
            }
        }
    }
    if f.entries.is_empty() {
        out!(stderr, "{path}: no entries");
    }
    exit
}

#[cfg(test)]
mod tests;
