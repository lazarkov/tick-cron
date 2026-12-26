//! Crontab file parser (user and system formats) with cronie-compatible semantics,
//! including environment lines, CRON_TZ, the % convention and `# tick:` annotations. This
//! is a port of tick's Go package `internal/crontab`, and behaves identically. The
//! [`validate_main`] and [`next_main`] functions implement `tick validate` and `tick next`.
//!
//! # Lines
//!
//! Blank lines and lines whose first non-blank character is `#` are ignored, except
//! `# tick:` annotation comments (see below). A line of the form NAME=value (spaces around
//! `=` allowed; the name or the value may be quoted with matching `'` or `"`, which are
//! stripped) sets an environment variable for the entries that follow it, as in cronie.
//! Every other line is a job: a schedule (5 fields, 6 fields with leading seconds, or an
//! @keyword), then for [`Kind::System`] crontabs a user name, then the command. A leading
//! `-` before the schedule (cronie's "don't syslog this job") is accepted and reported in
//! [`Entry::no_log`].
//!
//! # Six fields
//!
//! Classic cron has no seconds field: `* * * * * * cmd` means "every minute, run
//! '* cmd'". tick treats a line as 6-field when its first six tokens form a valid
//! seconds-first expression and a command (and user, for system crontabs) still follows,
//! and warns that classic cron would read it differently.
//!
//! # Time zones
//!
//! CRON_TZ applies to the entries after it, as in cronie. Per the tick spec, TZ does too
//! when no CRON_TZ is in effect (cronie itself only passes TZ to the job's environment);
//! CRON_TZ wins when both are set. An empty value resets it.
//!
//! # Percent signs
//!
//! In the command, the first unescaped `%` ends the command; the rest becomes the job's
//! standard input, with each further unescaped `%` turned into a newline. `\%` stands for
//! a literal `%` (the backslash is removed). This mirrors cronie's do_command.c, including
//! how a backslash escapes only the following character.
//!
//! # Annotations
//!
//! A comment `# tick: key=value key2="quoted value"` applies to the next job line; several
//! consecutive annotation comments accumulate. Values may be double-quoted (with `\"` and
//! `\\` escapes) or single-quoted. Keys not in [`KNOWN_ANNOTATION_KEYS`] are kept and
//! produce a warning. Annotations not followed by a job produce a warning.
//!
//! # Bytes
//!
//! Go strings are bytes; Rust strings are UTF-8. Invalid UTF-8 in a crontab is replaced
//! with U+FFFD, line by line, before parsing. Valid UTF-8 is handled exactly like Go.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;

use jiff::tz::TimeZone;
use tick_cronexpr::gofmt::quote;
use tick_cronexpr::{Expression, LocationError, Options, ParseError, load_location};

mod cli;

pub use cli::{next_main, validate_main};

/// User vs system crontab format (system crontabs have a user column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Kind {
    /// `crontab -e` files: no user column.
    #[default]
    User,
    /// /etc/crontab, /etc/cron.d/*: user column after the schedule.
    System,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::User => "user",
            Kind::System => "system",
        })
    }
}

/// One job line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entry {
    /// 1-based line number.
    pub line: usize,
    /// The original line (without the line ending).
    pub raw: String,
    /// Schedule expression as written ("*/5 * * * *", "@daily", 6-field ok).
    pub schedule: String,
    /// The schedule has a leading seconds field (6 fields).
    pub seconds: bool,
    /// The schedule is @reboot.
    pub reboot: bool,
    /// The line started with "-" (cronie: don't syslog this job).
    pub no_log: bool,
    /// The user column ([`Kind::System`] only, else empty).
    pub user: String,
    /// The command with % converted: text before the first unescaped %.
    pub command: String,
    /// Text after the first unescaped %, with the remaining % turned into newlines.
    pub stdin: String,
    /// Environment in effect for this entry (accumulated env lines). Entries that see the
    /// same env lines share one map: copying it into every entry made a crontab of n env
    /// lines and n jobs cost n² (a 150 kB file took gigabytes).
    pub env: std::sync::Arc<BTreeMap<String, String>>,
    /// From CRON_TZ / TZ in effect; empty if none.
    pub timezone: String,
    /// From the preceding `# tick:` comment(s); `None` if there were none.
    pub annotations: Option<BTreeMap<String, String>>,
}

/// Why [`Entry::expr`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprError {
    /// The entry's CRON_TZ/TZ zone cannot be loaded.
    Location(LocationError),
    /// The schedule does not parse; [`ParseError::Reboot`] for @reboot entries.
    Parse(ParseError),
}

impl ExprError {
    /// Reports whether the entry is an @reboot entry.
    pub fn is_reboot(&self) -> bool {
        matches!(self, ExprError::Parse(ParseError::Reboot))
    }
}

impl fmt::Display for ExprError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExprError::Location(e) => e.fmt(f),
            ExprError::Parse(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ExprError {}

impl Entry {
    /// The entry's own time zone: `Ok(None)` when no CRON_TZ/TZ applies (the caller's
    /// default zone is used), else the loaded zone.
    pub fn location(&self) -> Result<Option<TimeZone>, LocationError> {
        if self.timezone.is_empty() {
            return Ok(None);
        }
        load_location(&self.timezone).map(Some)
    }

    /// Parses the schedule in the entry's time zone, or `default_tz` when it has none.
    /// For @reboot entries it returns `ExprError::Parse(ParseError::Reboot)`.
    pub fn expr(&self, default_tz: &TimeZone) -> Result<Expression, ExprError> {
        let loc = self
            .location()
            .map_err(ExprError::Location)?
            .unwrap_or_else(|| default_tz.clone());
        tick_cronexpr::parse(&self.schedule, &Options::in_zone(loc)).map_err(ExprError::Parse)
    }
}

/// Severity of a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Warning,
    Error,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Warning => "warning",
            Severity::Error => "error",
        })
    }
}

/// A parse warning or error tied to a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: usize,
    pub severity: Severity,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    /// "line N: severity: message".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}: {}", self.line, self.severity, self.message)
    }
}

/// A parsed crontab.
#[derive(Debug, Default)]
pub struct File {
    pub path: String,
    pub kind: Kind,
    /// Env lines in file order, last value wins.
    pub env: BTreeMap<String, String>,
    pub entries: Vec<Entry>,
    pub diagnostics: Vec<Diagnostic>,
    /// The read error that ended parsing early, if any (the lines read before it are
    /// parsed).
    pub read_error: Option<std::io::Error>,
}

impl File {
    /// Reports whether any diagnostic is an error.
    pub fn has_errors(&self) -> bool {
        has_errors(&self.diagnostics)
    }
}

/// Reports whether any diagnostic is an error.
pub fn has_errors(diags: &[Diagnostic]) -> bool {
    diags.iter().any(|d| d.severity == Severity::Error)
}

/// The assertion keys of Go's internal/assert (canonical keys, in evaluation order).
pub const ASSERT_KEYS: &[&str] = &[
    "expect.exit",
    "expect.file",
    "expect.newer",
    "expect.minsize",
    "expect.stdout~",
];
/// Spellings internal/assert normalizes to a canonical key ("expect.stdout=OK" means the
/// same as "expect.stdout~=OK").
pub const ASSERT_KEY_ALIASES: &[(&str, &str)] = &[
    ("expect.stdout", "expect.stdout~"),
    ("expect.stdout~=", "expect.stdout~"),
];

/// The `# tick:` keys tick consumes: the agent's and the control plane's
/// ([`tick_api::annotations`]) plus the assertion keys and their aliases. Parse warns about
/// other keys (and keeps them). Sorted.
pub const KNOWN_ANNOTATION_KEYS: &[&str] = &[
    "alert",
    "backoff",
    "catchup",
    "expect.exit",
    "expect.file",
    "expect.minsize",
    "expect.newer",
    "expect.stdout",
    "expect.stdout~",
    "expect.stdout~=",
    "late",
    "lock",
    "mail",
    "name",
    "ping",
    "retries",
    "timeout",
];

/// Reports whether `key` is in [`KNOWN_ANNOTATION_KEYS`].
pub fn is_known_annotation_key(key: &str) -> bool {
    KNOWN_ANNOTATION_KEYS.binary_search(&key).is_ok()
}

/// Returns [`Kind::System`] for /etc/crontab and files directly in /etc/cron.d, and
/// [`Kind::User`] otherwise.
pub fn kind_for_path(path: &str) -> Kind {
    let p = clean(path);
    let dir = match p.rfind('/') {
        Some(0) => "/",
        Some(i) => &p[..i],
        None => ".",
    };
    if p == "/etc/crontab" || dir == "/etc/cron.d" {
        Kind::System
    } else {
        Kind::User
    }
}

/// Go's path.Clean: shortest equivalent path, resolving "." and ".." lexically.
fn clean(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            p => parts.push(p),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

/// Reads and parses a crontab. Problems the parser could recover from are in
/// [`File::diagnostics`]; an I/O failure ends parsing and is kept in
/// [`File::read_error`].
pub fn parse(mut reader: impl Read, path: &str, kind: Kind) -> File {
    let mut p = Parser {
        f: File {
            path: path.to_string(),
            kind,
            ..File::default()
        },
        ..Parser::default()
    };
    let mut buf = Vec::new();
    let read_error = reader.read_to_end(&mut buf).err();
    for (i, line) in buf.split_inclusive(|&b| b == b'\n').enumerate() {
        p.line(i + 1, &String::from_utf8_lossy(line));
    }
    p.finish();
    p.f.read_error = read_error;
    p.f
}

/// Parses a crontab held in memory.
/// Most environment lines a crontab may have; the rest are ignored (with an error).
pub const MAX_ENV_LINES: usize = 1000;

pub fn parse_str(s: &str, path: &str, kind: Kind) -> File {
    parse(s.as_bytes(), path, kind)
}

#[derive(Default)]
struct Parser {
    f: File,
    env: BTreeMap<String, String>,
    /// `env` as the entries share it; `None` after an env line changed it.
    shared_env: Option<std::sync::Arc<BTreeMap<String, String>>>,
    env_lines: usize,
    cron_tz: String,
    tz: String,
    crlf: bool,
    /// Annotations waiting for the next entry, and the line they started on.
    pending: Option<BTreeMap<String, String>>,
    pending_line: usize,
}

const BLANKS: [char; 2] = [' ', '\t'];

/// The next blank-separated token of `s` and the text after it.
fn token(s: &str) -> (&str, &str) {
    let s = s.trim_start_matches(BLANKS);
    match s.find(BLANKS) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    }
}

fn count_tokens(mut s: &str, max: usize) -> usize {
    let mut n = 0;
    while n < max {
        let (t, rest) = token(s);
        if t.is_empty() {
            break;
        }
        s = rest;
        n += 1;
    }
    n
}

impl Parser {
    fn warn(&mut self, line: usize, message: String) {
        self.f.diagnostics.push(Diagnostic {
            line,
            severity: Severity::Warning,
            message,
        });
    }

    fn error(&mut self, line: usize, message: String) {
        self.f.diagnostics.push(Diagnostic {
            line,
            severity: Severity::Error,
            message,
        });
    }

    fn finish(&mut self) {
        if self.pending.take().is_some() {
            self.warn(
                self.pending_line,
                "tick annotation is not followed by a job line".into(),
            );
        }
    }

    fn line(&mut self, n: usize, raw: &str) {
        let has_nl = raw.ends_with('\n');
        let mut raw = raw.strip_suffix('\n').unwrap_or(raw);
        if let Some(r) = raw.strip_suffix('\r') {
            raw = r;
            if !self.crlf {
                self.crlf = true;
                self.warn(n, "CRLF (DOS) line endings: classic cron keeps the \\r as part of commands and values".into());
            }
        }
        let text = raw.trim_start_matches(BLANKS);
        if text.is_empty() {
            return;
        }
        if let Some(comment) = text.strip_prefix('#') {
            if let Some(body) = comment.trim_start_matches(BLANKS).strip_prefix("tick:") {
                self.annotation(n, body);
            }
            return;
        }
        if !has_nl {
            self.warn(
                n,
                "missing newline at end of file: classic cron ignores this last line".into(),
            );
        }
        if let Some((name, value)) = parse_env(text) {
            self.set_env(n, name, value);
            return;
        }
        self.entry(n, raw, text);
    }

    fn set_env(&mut self, n: usize, name: &str, value: &str) {
        self.env_lines += 1;
        if self.env_lines > MAX_ENV_LINES {
            if self.env_lines == MAX_ENV_LINES + 1 {
                self.error(
                    n,
                    format!("more than {MAX_ENV_LINES} environment lines: the rest are ignored"),
                );
            }
            return;
        }
        self.env.insert(name.to_string(), value.to_string());
        self.shared_env = None;
        self.f.env.insert(name.to_string(), value.to_string());
        if value.contains('$') && name != "CRON_TZ" && name != "TZ" {
            self.warn(
                n,
                format!(
                    "{name} contains \"$\": cron does not expand variables in environment lines"
                ),
            );
        }
        match name {
            "CRON_TZ" => {
                if !value.is_empty() && load_location(value).is_err() {
                    self.error(n, format!("CRON_TZ={value}: unknown time zone"));
                }
                self.cron_tz = value.to_string();
            }
            "TZ" => {
                self.tz = value.to_string();
                if !value.is_empty() && load_location(value).is_err() {
                    // TZ may be a POSIX string ("JST-9"); it still reaches the job's environment.
                    self.warn(n, format!("TZ={value} is not an IANA zone name: following entries are scheduled in local time (use CRON_TZ to set the schedule's zone)"));
                    self.tz.clear();
                }
            }
            _ => {}
        }
    }

    fn timezone(&self) -> &str {
        if self.cron_tz.is_empty() {
            &self.tz
        } else {
            &self.cron_tz
        }
    }

    fn entry(&mut self, n: usize, raw: &str, mut text: &str) {
        let annotations = self.pending.take();
        let mut e = Entry {
            line: n,
            raw: raw.to_string(),
            ..Entry::default()
        };
        const SCHEDULE_START: &[u8] = b"0123456789*@?";
        let b = text.as_bytes();
        if b[0] == b'-' && b.len() > 1 && SCHEDULE_START.contains(&b[1]) {
            e.no_log = true;
            text = &text[1..];
        }
        let (first, _) = token(text);
        if !first
            .as_bytes()
            .first()
            .is_some_and(|c| SCHEDULE_START.contains(c))
        {
            self.error(n, "not a job or environment line".into());
            return;
        }

        let mut rest;
        if first.starts_with('@') {
            let (sched, r) = token(text);
            e.schedule = sched.to_string();
            rest = r;
            match tick_cronexpr::parse(&e.schedule, &Options::default()) {
                Ok(_) => {}
                Err(ParseError::Reboot) => e.reboot = true,
                Err(err) => {
                    self.error(n, format!("invalid schedule: {}", schedule_message(&err)));
                    return;
                }
            }
        } else {
            let mut toks: Vec<&str> = Vec::with_capacity(6);
            let mut rests: Vec<&str> = vec![text];
            while toks.len() < 6 {
                let (t, r) = token(rests[toks.len()]);
                if t.is_empty() {
                    break;
                }
                toks.push(t);
                rests.push(r);
            }
            if toks.iter().take(5).any(|t| !cron_charset(t)) {
                self.error(n, "not a job or environment line".into());
                return;
            }
            if toks.len() < 5 {
                self.error(n, format!("incomplete schedule: expected 5 time fields and a command, got {} field(s)", toks.len()));
                return;
            }
            let need = if self.f.kind == Kind::System { 2 } else { 1 }; // tokens that must follow the schedule
            let utc = Options::in_zone(TimeZone::UTC);
            let err5 = tick_cronexpr::parse(&toks[..5].join(" "), &utc).err();
            let use6 = toks.len() == 6
                && count_tokens(rests[6], need) == need
                && tick_cronexpr::parse(&toks[..6].join(" "), &utc).is_ok();
            if use6 {
                e.seconds = true;
                e.schedule = toks[..6].join(" ");
                rest = rests[6];
                self.warn(n, format!("6-field schedule (leading seconds): tick runs it with seconds, classic cron would treat {} as part of the command", quote(toks[5])));
            } else if let Some(err5) = err5 {
                for (i, t) in toks[..5].iter().enumerate() {
                    if looks_like_path(t) {
                        self.error(n, format!("incomplete schedule: field {} {} looks like the start of the command (expected 5 time fields)", i + 1, quote(t)));
                        return;
                    }
                }
                self.error(n, format!("invalid schedule: {}", schedule_message(&err5)));
                return;
            } else {
                e.schedule = toks[..5].join(" ");
                rest = rests[5];
            }
        }

        if self.f.kind == Kind::System {
            let (user, r) = token(rest);
            rest = r;
            if user.is_empty() {
                self.error(
                    n,
                    "missing user and command (system crontab lines need a user column)".into(),
                );
                return;
            }
            if user.contains(['*', '/', ',', '?', '=']) {
                self.error(
                    n,
                    format!("invalid user {} in the user column", quote(user)),
                );
                return;
            }
            e.user = user.to_string();
        }
        let cmd = rest.trim_start_matches(BLANKS);
        if cmd.is_empty() {
            if self.f.kind == Kind::System {
                self.error(n, format!("missing command after user {}", quote(&e.user)));
            } else {
                self.error(n, "missing command".into());
            }
            return;
        }
        let (command, stdin, has_stdin) = split_percent(cmd);
        if command
            .trim_matches(tick_cronexpr::gofmt::is_space)
            .is_empty()
        {
            self.error(n, "missing command: the command starts with an unescaped % (cron reads the rest as stdin)".into());
            return;
        }
        if has_stdin {
            self.warn(n, "unescaped % in command: cron ends the command there and sends the rest as stdin (write \\% for a literal %)".into());
        }
        if self.f.kind == Kind::User && token(cmd).0 == "root" {
            self.warn(n, "command starts with \"root\": is this a system crontab line (user column)? Use --system for /etc/crontab-style files".into());
        }
        e.command = command;
        e.stdin = stdin;
        e.timezone = self.timezone().to_string();
        e.env = self
            .shared_env
            .get_or_insert_with(|| std::sync::Arc::new(self.env.clone()))
            .clone();
        e.annotations = annotations;
        self.f.entries.push(e);
    }

    fn annotation(&mut self, n: usize, body: &str) {
        let (pairs, problems) = parse_annotation(body);
        for msg in problems {
            self.warn(n, format!("tick annotation: {msg}"));
        }
        if pairs.is_empty() {
            return;
        }
        if self.pending.is_none() {
            self.pending = Some(BTreeMap::new());
            self.pending_line = n;
        }
        for (k, v) in pairs {
            let dup = self.pending.as_ref().is_some_and(|p| p.contains_key(&k));
            if dup {
                self.warn(
                    n,
                    format!(
                        "tick annotation: duplicate key {} (last value wins)",
                        quote(&k)
                    ),
                );
            }
            if !is_known_annotation_key(&k) {
                self.warn(
                    n,
                    format!("tick annotation: unknown key {} (kept)", quote(&k)),
                );
            }
            if let Some(p) = self.pending.as_mut() {
                p.insert(k, v);
            }
        }
    }
}

/// Recognizes cronie environment lines: NAME=value, with optional blanks around "=", and
/// an optionally quoted name or value. `s` is non-empty.
fn parse_env(s: &str) -> Option<(&str, &str)> {
    let q = s.as_bytes()[0];
    let (name, rest) = if q == b'"' || q == b'\'' {
        let end = s[1..].find(q as char)?;
        (&s[1..1 + end], &s[2 + end..])
    } else {
        let i = s.find([' ', '\t', '='])?;
        (&s[..i], &s[i..])
    };
    let rest = rest.trim_start_matches(BLANKS);
    if name.is_empty() || !rest.starts_with('=') {
        return None;
    }
    let mut value = rest[1..].trim_matches(tick_cronexpr::gofmt::is_space);
    let vb = value.as_bytes();
    if vb.len() >= 2 && (vb[0] == b'"' || vb[0] == b'\'') && vb[vb.len() - 1] == vb[0] {
        value = &value[1..value.len() - 1];
    }
    Some((name, value))
}

fn looks_like_path(t: &str) -> bool {
    t.starts_with('/') || t.starts_with("./") || t.starts_with("~/")
}

/// Reports whether `tok` uses only characters that can appear in a cron time field, or
/// looks like a command path (diagnosed separately).
fn cron_charset(tok: &str) -> bool {
    looks_like_path(tok)
        || tok
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"*,/-?#~".contains(&c))
}

/// The parse error without the "cronexpr: " prefix.
fn schedule_message(err: &ParseError) -> String {
    let s = err.to_string();
    s.strip_prefix("cronexpr: ")
        .map_or_else(|| s.clone(), str::to_string)
}

/// Applies cronie's % rules (do_command.c): the first unescaped % ends the command; in the
/// remainder (stdin) unescaped % become newlines. "\%" is a literal %.
fn split_percent(s: &str) -> (String, String, bool) {
    let bytes = s.as_bytes();
    let mut b: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut escaped = false;
    let mut has_stdin = false;
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        if escaped {
            escaped = false;
            if ch == b'%' {
                b.pop(); // replace the backslash
            }
            b.push(ch);
            i += 1;
            continue;
        }
        if ch == b'%' {
            has_stdin = true;
            break;
        }
        escaped = ch == b'\\';
        b.push(ch);
        i += 1;
    }
    let cmd = String::from_utf8_lossy(&b).into_owned();
    if !has_stdin {
        return (cmd, String::new(), false);
    }
    let mut input: Vec<u8> = Vec::new();
    escaped = false;
    for &c in &bytes[i + 1..] {
        let mut ch = c;
        if escaped {
            if ch != b'%' {
                input.push(b'\\');
            }
        } else if ch == b'%' {
            ch = b'\n';
        }
        escaped = ch == b'\\';
        if !escaped {
            input.push(ch);
        }
    }
    if escaped {
        input.push(b'\\');
    }
    (cmd, String::from_utf8_lossy(&input).into_owned(), true)
}

/// Splits `k=v k2="v 2" k3='v3'` into pairs. Keys run up to the first "=" (so
/// "expect.stdout~=OK" has key "expect.stdout~").
fn parse_annotation(s: &str) -> (Vec<(String, String)>, Vec<String>) {
    let b = s.as_bytes();
    let blank = |c: u8| c == b' ' || c == b'\t';
    let mut pairs = Vec::new();
    let mut problems = Vec::new();
    let mut i = 0;
    loop {
        while i < b.len() && blank(b[i]) {
            i += 1;
        }
        if i >= b.len() {
            return (pairs, problems);
        }
        let start = i;
        while i < b.len() && b[i] != b'=' && !blank(b[i]) {
            i += 1;
        }
        let key = String::from_utf8_lossy(&b[start..i]).into_owned();
        if i >= b.len() || b[i] != b'=' {
            problems.push(format!("expected key=value, got {} (ignored)", quote(&key)));
            continue;
        }
        if key.is_empty() {
            problems.push("missing key before \"=\"".to_string());
        }
        i += 1; // '='
        let mut val: Vec<u8> = Vec::new();
        if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
            let q = b[i];
            i += 1;
            let mut closed = false;
            while i < b.len() {
                let mut c = b[i];
                if c == q {
                    closed = true;
                    i += 1;
                    break;
                }
                if q == b'"'
                    && c == b'\\'
                    && i + 1 < b.len()
                    && (b[i + 1] == b'"' || b[i + 1] == b'\\')
                {
                    c = b[i + 1];
                    i += 1;
                }
                val.push(c);
                i += 1;
            }
            if !closed {
                problems.push(format!("unterminated quote in value of {}", quote(&key)));
            }
        } else {
            while i < b.len() && !blank(b[i]) {
                val.push(b[i]);
                i += 1;
            }
        }
        if !key.is_empty() {
            pairs.push((key, String::from_utf8_lossy(&val).into_owned()));
        }
    }
}

#[cfg(test)]
mod tests;
