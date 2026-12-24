//! Evaluates `# tick: expect.*` output assertions after a run, so a job that exits 0 but leaves
//! a zero-byte backup is recorded as failed. Port of the Go package `internal/assert`.
//!
//! Supported keys (values as written in the annotation, surrounding quotes stripped):
//!
//! ```text
//! expect.file=GLOB       at least one file matches GLOB (the newest match is the "artifact")
//! expect.newer=DURATION  the newest match was modified within DURATION of the check (25h, 90m, 2d)
//! expect.minsize=SIZE    the newest match is at least SIZE (1MB, 512KiB, 10k, 100)
//! expect.stdout~=REGEX   the captured stdout tail matches REGEX
//! expect.exit=CODES      the exit code is one of CODES (comma-separated); replaces the default "0 = ok"
//! ```
//!
//! `expect.newer` and `expect.minsize` require `expect.file`.
//!
//! The [`go`] module holds the Go-compatible duration, quoting and time helpers the other Tick
//! crates use to keep messages identical to the Go implementation.
#![forbid(unsafe_code)]

pub mod go;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use tick_api::{AssertionResult, Run, RunStatus};

/// The annotation prefix for assertion keys.
pub const PREFIX: &str = "expect.";

pub const KEY_EXIT: &str = "expect.exit";
pub const KEY_FILE: &str = "expect.file";
pub const KEY_NEWER: &str = "expect.newer";
pub const KEY_MIN_SIZE: &str = "expect.minsize";
pub const KEY_STDOUT: &str = "expect.stdout~";

const ORDER: [&str; 5] = [KEY_EXIT, KEY_FILE, KEY_NEWER, KEY_MIN_SIZE, KEY_STDOUT];

/// The canonical assertion keys, in evaluation order.
pub fn keys() -> Vec<&'static str> {
    ORDER.to_vec()
}

/// Annotation spellings [`extract`] normalizes to a canonical key
/// (`expect.stdout=OK` means the same as `expect.stdout~=OK`).
pub const KEY_ALIASES: &[(&str, &str)] = &[
    ("expect.stdout", KEY_STDOUT),
    ("expect.stdout~=", KEY_STDOUT),
];

fn normalize_key(k: &str) -> &str {
    KEY_ALIASES
        .iter()
        .find(|(a, _)| *a == k)
        .map_or(k, |(_, c)| c)
}

fn unquote(v: &str) -> &str {
    let v = v.trim();
    let b = v.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        return &v[1..v.len() - 1];
    }
    v
}

/// Returns the `expect.*` keys of an annotation map, with keys normalized (so `expect.stdout`
/// becomes `expect.stdout~`, see [`KEY_ALIASES`]) and quotes stripped. Empty if there are none.
pub fn extract(annotations: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    annotations
        .iter()
        .filter(|(k, _)| k.starts_with(PREFIX))
        .map(|(k, v)| (normalize_key(k).to_string(), unquote(v).to_string()))
        .collect()
}

/// Longest `expect.stdout~` pattern accepted.
pub const MAX_REGEX_LEN: usize = 4096;
/// Compiled size limit of an `expect.stdout~` pattern. The regex crate's default (10 MiB) lets
/// a tiny pattern such as `(a{100}){100}{100}` cost tens of milliseconds to compile; checks of
/// a job's output need nothing near that.
const REGEX_SIZE_LIMIT: usize = 256 * 1024;
/// Most distinct patterns kept compiled; past it the cache starts over.
const REGEX_CACHE: usize = 4096;

/// The `expect.stdout~` pattern `v`, compiled once per process and size-limited. Crontab
/// patterns are written by any user and checked by the root daemon on every run, so neither
/// a costly compile nor its repetition may be left to the pattern's author. Errors are cached
/// too.
pub fn stdout_regex(v: &str) -> Result<std::sync::Arc<regex::Regex>, String> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    type Cache = Mutex<HashMap<String, Result<Arc<regex::Regex>, String>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    if v.len() > MAX_REGEX_LEN {
        return Err(format!("pattern longer than {MAX_REGEX_LEN} bytes"));
    }
    let cache = CACHE.get_or_init(Default::default);
    if let Some(r) = cache.lock().unwrap_or_else(|p| p.into_inner()).get(v) {
        return r.clone();
    }
    let r = regex::RegexBuilder::new(v)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map(Arc::new)
        .map_err(|e| e.to_string());
    let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
    if c.len() >= REGEX_CACHE {
        c.clear();
    }
    c.insert(v.to_string(), r.clone());
    r
}

/// Checks `expect.*` keys without running anything and returns one warning per problem
/// (unknown key, unparsable value, missing `expect.file`). It never fails hard.
pub fn validate(expect: &BTreeMap<String, String>) -> Vec<String> {
    check(expect, true)
}

/// [`validate`] without compiling `expect.stdout~` patterns (only their length is checked).
/// For the daemon's load path, which runs on the scheduler's thread for every user's crontab:
/// a crontab of thousands of costly patterns would stall every user's jobs there. A bad
/// pattern is reported when the job's run is checked, on the job's own thread.
pub fn validate_quick(expect: &BTreeMap<String, String>) -> Vec<String> {
    check(expect, false)
}

fn check(expect: &BTreeMap<String, String>, compile: bool) -> Vec<String> {
    let expect = extract(expect);
    let mut warns = Vec::new();
    for (k, v) in &expect {
        let err = match k.as_str() {
            KEY_EXIT => parse_codes(v).err(),
            KEY_FILE => glob::Pattern::new(v).err().map(|e| e.to_string()),
            KEY_NEWER => parse_duration(v).err(),
            KEY_MIN_SIZE => parse_size(v).err(),
            KEY_STDOUT if compile => stdout_regex(v).err(),
            KEY_STDOUT => (v.len() > MAX_REGEX_LEN)
                .then(|| format!("pattern longer than {MAX_REGEX_LEN} bytes")),
            _ => {
                warns.push(format!(
                    "unknown assertion {} (known: {})",
                    go::quote(k),
                    ORDER.join(", ")
                ));
                continue;
            }
        };
        if let Some(e) = err {
            warns.push(format!("{k}={}: {e}", go::quote(v)));
        }
    }
    if !expect.contains_key(KEY_FILE) {
        for k in [KEY_NEWER, KEY_MIN_SIZE] {
            if expect.contains_key(k) {
                warns.push(format!("{k} needs expect.file to say which file to check"));
            }
        }
    }
    warns
}

/// The newest file matching `expect.file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub path: String,
    pub size: u64,
    pub modified: Timestamp,
}

/// Finds the artifact for an `expect.file` pattern: [`newest_match`] in this process, or the
/// same search done elsewhere (the executor runs it as the job's user, see [`encode_match`]).
pub type FindFn<'a> = &'a dyn Fn(&str) -> Result<Artifact, String>;

/// Runs every known assertion in `expect` against `r`. `now` is the reference time for
/// `expect.newer`. Unknown keys are ignored ([`validate`] reports them). Results are in a stable order.
pub fn evaluate(
    expect: &BTreeMap<String, String>,
    r: &Run,
    now: Timestamp,
) -> Vec<AssertionResult> {
    evaluate_with(expect, r, now, &newest_match)
}

/// [`evaluate`] with the `expect.file` search done by `find`.
pub fn evaluate_with(
    expect: &BTreeMap<String, String>,
    r: &Run,
    now: Timestamp,
    find: FindFn<'_>,
) -> Vec<AssertionResult> {
    let expect = extract(expect);
    let mut res = Vec::new();
    let (artifact, file_err) = match expect.get(KEY_FILE) {
        Some(pattern) => match find(pattern) {
            Ok(a) => (Some(a), String::new()),
            Err(e) => (None, e),
        },
        None => (None, String::new()),
    };
    for k in ORDER {
        let Some(v) = expect.get(k) else { continue };
        let mut ar = AssertionResult {
            key: k.to_string(),
            ok: false,
            detail: String::new(),
        };
        match k {
            KEY_EXIT => match parse_codes(v) {
                Err(e) => ar.detail = format!("bad value: {e}"),
                Ok(codes) => {
                    ar.ok = codes.contains(&r.exit_code);
                    ar.detail = format!("exit code {}, expected {v}", r.exit_code);
                }
            },
            KEY_FILE => match &artifact {
                None => ar.detail = file_err.clone(),
                Some(a) => {
                    ar.ok = true;
                    ar.detail = format!(
                        "{} ({} bytes, modified {})",
                        a.path,
                        a.size,
                        go::rfc3339(a.modified, &TimeZone::system())
                    );
                }
            },
            KEY_NEWER => match (parse_duration(v), &artifact) {
                (Err(e), _) => ar.detail = format!("bad value: {e}"),
                (Ok(_), None) => ar.detail = no_artifact(&expect, &file_err),
                (Ok(d), Some(a)) => {
                    let age = go::nanos_between(a.modified, now);
                    ar.ok = i128::from(age) <= d.as_nanos() as i128;
                    ar.detail = format!(
                        "{} is {} old, limit {v}",
                        a.path,
                        go::format_nanos(round_age(age))
                    );
                }
            },
            KEY_MIN_SIZE => match (parse_size(v), &artifact) {
                (Err(e), _) => ar.detail = format!("bad value: {e}"),
                (Ok(_), None) => ar.detail = no_artifact(&expect, &file_err),
                (Ok(min), Some(a)) => {
                    ar.ok = i128::from(a.size) >= i128::from(min);
                    ar.detail =
                        format!("{} is {} bytes, minimum {v} ({min} bytes)", a.path, a.size);
                }
            },
            _ => match stdout_regex(v) {
                Err(e) => ar.detail = format!("bad regex: {e}"),
                Ok(re) => {
                    ar.ok = re.is_match(&r.stdout_tail);
                    ar.detail = if ar.ok {
                        format!("stdout matches {}", go::quote(v))
                    } else {
                        format!("stdout does not match {}", go::quote(v))
                    };
                }
            },
        }
        res.push(ar);
    }
    res
}

/// Evaluates the assertions and folds them into `r`: results go into `r.assertions`, and any
/// failure turns the status into failed with a reason. If `expect.exit` is present and matches,
/// a non-zero exit counts as success. Runs that did not complete (skipped, timed out, observed)
/// are left alone.
pub fn apply(r: &mut Run, expect: &BTreeMap<String, String>, now: Timestamp) {
    apply_with(r, expect, now, &newest_match)
}

/// [`apply`] with the `expect.file` search done by `find` (only called if `expect.file` is set
/// and the run is one assertions apply to).
pub fn apply_with(
    r: &mut Run,
    expect: &BTreeMap<String, String>,
    now: Timestamp,
    find: FindFn<'_>,
) {
    let expect = extract(expect);
    if expect.is_empty() || (r.status != RunStatus::Succeeded && r.status != RunStatus::Failed) {
        return;
    }
    // A failure that is not about the exit code (e.g. could not start, canceled) is kept as is.
    let exit_failure = r.status == RunStatus::Failed && r.reason.starts_with("exit status");
    if r.status == RunStatus::Failed && !exit_failure {
        return;
    }
    let results = evaluate_with(&expect, r, now, find);
    let failed: Vec<String> = results
        .iter()
        .filter(|a| !a.ok)
        .map(|a| format!("{}: {}", a.key, a.detail))
        .collect();
    r.assertions.extend(results);
    let exit_expected = expect.contains_key(KEY_EXIT);
    if !failed.is_empty() {
        r.status = RunStatus::Failed;
        let mut msg = format!("assertion failed: {}", failed.join("; "));
        if exit_failure && !exit_expected {
            msg = format!("{}; {msg}", r.reason);
        }
        r.reason = msg;
    } else if exit_failure && exit_expected {
        // expect.exit matched a non-zero code: that's the job's notion of success.
        r.status = RunStatus::Succeeded;
        r.reason.clear();
    }
}

fn no_artifact(expect: &BTreeMap<String, String>, file_err: &str) -> String {
    if !expect.contains_key(KEY_FILE) {
        return "needs expect.file to say which file to check".to_string();
    }
    format!("no file to check: {file_err}")
}

/// Most paths an `expect.file` pattern may match: the agent checks it after every run, so a
/// pattern like `/*/*/*` must not turn into a walk of the whole filesystem.
pub const MAX_MATCHES: usize = 10_000;

/// The newest non-directory path matching `pattern`, with the rights of this process. Refuses
/// `**` and stops past [`MAX_MATCHES`] paths.
pub fn newest_match(pattern: &str) -> Result<Artifact, String> {
    if pattern.contains("**") {
        return Err(format!(
            "{}: recursive ** patterns are not allowed",
            go::quote(pattern)
        ));
    }
    let paths = glob::glob(pattern).map_err(|e| format!("bad glob {}: {e}", go::quote(pattern)))?;
    let mut best: Option<Artifact> = None;
    for (i, p) in paths.flatten().enumerate() {
        if i >= MAX_MATCHES {
            return Err(format!(
                "{} matches more than {MAX_MATCHES} paths",
                go::quote(pattern)
            ));
        }
        let p: PathBuf = p;
        let Ok(md) = std::fs::metadata(&p) else {
            continue;
        };
        if md.is_dir() {
            continue;
        }
        let modified = md
            .modified()
            .ok()
            .and_then(|m| Timestamp::try_from(m).ok())
            .unwrap_or_else(|| {
                Timestamp::try_from(SystemTime::UNIX_EPOCH).unwrap_or(Timestamp::UNIX_EPOCH)
            });
        if best.as_ref().is_none_or(|b| modified > b.modified) {
            best = Some(Artifact {
                path: p.to_string_lossy().into_owned(),
                size: md.len(),
                modified,
            });
        }
    }
    best.ok_or_else(|| format!("no file matches {pattern}"))
}

/// Serializes a [`newest_match`] result for [`decode_match`]: the reply of the process that
/// searched with the job user's rights. `ok SIZE SECONDS NANOS\nPATH` or `err\nMESSAGE`; the
/// path or message is the rest of the reply, so any byte in it survives.
pub fn encode_match(res: &Result<Artifact, String>) -> Vec<u8> {
    match res {
        Ok(a) => format!(
            "ok {} {} {}\n{}",
            a.size,
            a.modified.as_second(),
            a.modified.subsec_nanosecond(),
            a.path
        )
        .into_bytes(),
        Err(e) => format!("err\n{e}").into_bytes(),
    }
}

/// Parses an [`encode_match`] reply.
pub fn decode_match(b: &[u8]) -> Result<Artifact, String> {
    let s = String::from_utf8_lossy(b);
    let bad = || "malformed reply from the file check".to_string();
    let (head, rest) = s.split_once('\n').ok_or_else(bad)?;
    if head == "err" {
        return Err(rest.to_string());
    }
    let f: Vec<&str> = head.split(' ').collect();
    let [ok, size, secs, nanos] = f[..] else {
        return Err(bad());
    };
    if ok != "ok" {
        return Err(bad());
    }
    let size = size.parse::<u64>().map_err(|_| bad())?;
    let secs = secs.parse::<i64>().map_err(|_| bad())?;
    let nanos = nanos.parse::<i32>().map_err(|_| bad())?;
    let modified = Timestamp::new(secs, nanos).map_err(|_| bad())?;
    Ok(Artifact {
        path: rest.to_string(),
        size,
        modified,
    })
}

fn round_age(d: i64) -> i64 {
    if d > go::MINUTE {
        go::round_nanos(d, go::MINUTE)
    } else {
        go::round_nanos(d, go::SECOND)
    }
}

fn parse_codes(v: &str) -> Result<Vec<i32>, String> {
    v.split(',')
        .map(|p| {
            let p = p.trim();
            match parse_go_int(p) {
                Some(n) if (0..=255).contains(&n) => Ok(n as i32),
                _ => Err(format!("exit code {} is not a number 0-255", go::quote(p))),
            }
        })
        .collect()
}

/// Parses a decimal integer like Go's `strconv.Atoi` (optional sign, digits only).
pub fn parse_go_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// Parses a float like Go's `strconv.ParseFloat` for the plain decimal forms Tick accepts
/// ("1", "1.5", ".5", "1e3"); Rust-only spellings such as "inf" are accepted as in Go.
fn parse_float(s: &str) -> Option<f64> {
    if s.is_empty() || s.contains('_') {
        return None;
    }
    s.parse::<f64>().ok()
}

/// Parses Go durations plus a "d" (24h) unit: "25h", "90m", "2d", "1d12h".
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".to_string());
    }
    let mut rest = s;
    let mut days: i128 = 0;
    if let Some(i) = s.find('d')
        && i > 0
    {
        let n = parse_float(&s[..i]).ok_or_else(|| format!("bad duration {}", go::quote(s)))?;
        days = (n * (24 * go::HOUR) as f64) as i64 as i128;
        rest = &s[i + 1..];
        if rest.is_empty() {
            if days < 0 {
                return Err(format!("negative duration {}", go::quote(s)));
            }
            return Ok(Duration::from_nanos(days as u64));
        }
    }
    let d = go::parse_nanos(rest).map_err(|_| {
        format!(
            "bad duration {} (use e.g. 30s, 15m, 25h, 2d)",
            go::quote(rest)
        )
    })?;
    let total = i128::from(d) + days;
    if total < 0 {
        return Err(format!("negative duration {}", go::quote(rest)));
    }
    if total > i128::from(i64::MAX) {
        return Err(format!("bad duration {}", go::quote(s)));
    }
    Ok(Duration::from_nanos(total as u64))
}

fn size_unit(u: &str) -> Option<i64> {
    Some(match u {
        "" | "b" => 1,
        "k" | "kib" => 1 << 10,
        "kb" => 1000,
        "m" | "mib" => 1 << 20,
        "mb" => 1_000_000,
        "g" | "gib" => 1 << 30,
        "gb" => 1_000_000_000,
        "t" | "tib" => 1 << 40,
        "tb" => 1_000_000_000_000,
        _ => return None,
    })
}

/// Parses a byte size: "100", "10k", "1MB" (SI, 1000-based), "512KiB" (binary).
/// Single-letter units (k, M, G, T) are binary. Units are case-insensitive.
pub fn parse_size(s: &str) -> Result<i64, String> {
    let s = s.trim();
    let i = s
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    if i == 0 {
        return Err(format!(
            "bad size {} (use e.g. 1MB, 512KiB, 100)",
            go::quote(s)
        ));
    }
    let n = parse_float(&s[..i]).ok_or_else(|| format!("bad size {}", go::quote(s)))?;
    let mult = size_unit(&s[i..].trim().to_lowercase()).ok_or_else(|| {
        format!(
            "unknown size unit in {} (use B, KB, MB, GB, KiB, MiB, GiB)",
            go::quote(s)
        )
    })?;
    Ok((n * mult as f64) as i64)
}

#[cfg(test)]
mod tests;
