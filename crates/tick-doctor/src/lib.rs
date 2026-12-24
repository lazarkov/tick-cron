//! Diagnoses "works in my shell, not in cron": runs a command (or a crontab job) both in a
//! cron-like environment and in the user's login-shell environment, then reports what differs
//! (PATH, missing binaries, interpreters, variables, shell, working directory, exit code) with
//! concrete fixes. Port of the Go package `internal/doctor`.
#![forbid(unsafe_code)]

mod format;
mod words;

pub use words::{Word, bashisms, command_words, unescaped_percent, variables};

use regex::Regex;
use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tick_api::{Run, RunStatus};
use tick_assert::go;
use tick_executor::{CRON_SHELL, Context, Executor, Local, Spec};

/// Ranks findings (Problem is the most severe).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// Context, no action needed.
    Info,
    /// Likely to bite, worth fixing.
    Warning,
    /// Will break (or did break) under cron.
    Problem,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Problem => "problem",
        })
    }
}

/// One diagnosis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub detail: String,
    /// Concrete suggestion, empty if none.
    pub fix: String,
}

/// One environment a command can run in.
#[derive(Clone, Debug, Default)]
pub struct Env {
    /// "cron" or "shell".
    pub name: String,
    pub vars: BTreeMap<String, String>,
    /// Shell that runs the command line.
    pub shell: String,
    /// Working directory.
    pub dir: String,
}

impl Env {
    fn path(&self) -> &str {
        self.vars.get("PATH").map_or("", String::as_str)
    }
}

/// Where a command word resolves in one environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolution {
    /// Absolute path of the executable, empty if not found.
    pub path: String,
    /// Why it cannot run ("not found", "not executable"), empty if fine.
    pub problem: String,
    /// Interpreter line of a script ("/usr/bin/env python3").
    pub shebang: String,
    /// Resolved interpreter path for `#!/usr/bin/env X` scripts.
    pub interp: String,
    pub interp_ok: bool,
}

/// One command word resolved in both environments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binary {
    pub word: String,
    pub cron: Resolution,
    pub shell: Resolution,
}

/// Configures a diagnosis.
#[derive(Clone, Default)]
pub struct Options {
    pub command: String,
    pub stdin: String,
    /// `command` is exactly as written in a crontab (so an unescaped % is a bug). False for
    /// commands that already went through the crontab parser.
    pub raw: bool,
    /// Cron-like environment (`cron_env` plus crontab env lines; dir = HOME).
    pub cron: Env,
    /// The user's login-shell environment.
    pub shell: Env,
    /// Actually run the command in both environments.
    pub execute: bool,
    /// Per run, default 60s.
    pub timeout: Duration,
    /// Default `Local { kill_grace: 1s }`.
    pub exec: Option<Arc<dyn Executor>>,
    /// The account both runs execute as (empty: the caller). Set to the job's owner when root
    /// diagnoses another user's job, so a user's command never runs as root.
    pub user: String,
}

/// The result of a diagnosis.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub command: String,
    pub cron: Env,
    pub shell: Env,
    pub binaries: Vec<Binary>,
    /// `None` unless executed.
    pub cron_run: Option<Run>,
    pub shell_run: Option<Run>,
    pub findings: Vec<Finding>,
}

fn first_non_empty<'a>(xs: &[&'a str]) -> &'a str {
    xs.iter().copied().find(|x| !x.is_empty()).unwrap_or("")
}

impl Report {
    /// Counts findings of severity Problem.
    pub fn problems(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == Severity::Problem)
            .count()
    }

    fn add(&mut self, severity: Severity, title: String, detail: String, fix: String) {
        self.findings.push(Finding {
            severity,
            title,
            detail,
            fix,
        });
    }

    fn check_path(&mut self) {
        let cron_dirs = split_path(self.cron.path());
        let mut only: Vec<&str> = Vec::new();
        for d in split_path(self.shell.path()) {
            if !cron_dirs.contains(&d) && !only.contains(&d) {
                only.push(d);
            }
        }
        if !only.is_empty() {
            let detail = format!(
                "cron PATH:  {}\nshell PATH: {}\nonly in your shell: {}",
                self.cron.path(),
                self.shell.path(),
                only.join(":")
            );
            self.add(Severity::Info, "PATH differs".into(), detail, String::new());
        }
    }

    fn check_binaries(&mut self, cmd: &str) {
        let mut needed: Vec<String> = Vec::new();
        let push_unique = |v: &mut Vec<String>, s: String| {
            if !v.contains(&s) {
                v.push(s);
            }
        };
        let cron_path = self.cron.path().to_string();
        for w in command_words(cmd) {
            let (c, s) = (resolve(&w.text, &self.cron), resolve(&w.text, &self.shell));
            self.binaries.push(Binary {
                word: w.text.clone(),
                cron: c.clone(),
                shell: s.clone(),
            });
            let wt = &w.text;
            if c.problem.starts_with("relative path") {
                let fix = if s.path.is_empty() {
                    format!(
                        "use an absolute path, or cd first: cd {} && {cmd}",
                        self.shell.dir
                    )
                } else {
                    format!(
                        "use the absolute path {} (or cd {} && ... first)",
                        s.path, self.shell.dir
                    )
                };
                let title = format!("{wt}: relative path, but cron starts in {}", self.cron.dir);
                self.add(Severity::Problem, title, c.problem.clone(), fix);
            } else if c.path.is_empty() && !s.path.is_empty() {
                push_unique(&mut needed, dir(&s.path));
                self.add(
                    Severity::Problem,
                    format!("{wt}: not found in cron's PATH"),
                    format!(
                        "your shell finds {}, but cron's PATH ({cron_path}) has no {wt}",
                        s.path
                    ),
                    format!("use the absolute path {} in the crontab line", s.path),
                );
            } else if c.path.is_empty() && s.path.is_empty() && !c.problem.is_empty() {
                self.add(
                    Severity::Problem,
                    format!("{wt}: {}", c.problem),
                    "it fails in your shell too".into(),
                    fix_for(wt, &c.problem),
                );
            } else if !c.problem.is_empty() && s.problem.is_empty() {
                self.add(
                    Severity::Problem,
                    format!("{wt}: {} under cron", c.problem),
                    String::new(),
                    fix_for(wt, &c.problem),
                );
            } else if !c.problem.is_empty() {
                self.add(
                    Severity::Problem,
                    format!("{wt}: {}", c.problem),
                    String::new(),
                    fix_for(&c.path, &c.problem),
                );
            } else if c.path != s.path && !s.path.is_empty() {
                self.add(
                    Severity::Warning,
                    format!("{wt}: a different binary under cron"),
                    format!(
                        "cron runs {}, your shell runs {} (different version or virtualenv?)",
                        c.path, s.path
                    ),
                    format!("use the absolute path {} in the crontab line", s.path),
                );
            }
            if !c.shebang.is_empty() && !c.interp_ok && c.problem.is_empty() {
                let interp_word = c
                    .shebang
                    .strip_prefix("/usr/bin/env")
                    .unwrap_or(&c.shebang)
                    .trim()
                    .to_string();
                let fallback = format!("/absolute/path/to/{interp_word}");
                let fix = format!(
                    "change the first line of {} to #!{}",
                    c.path,
                    first_non_empty(&[&s.interp, &fallback])
                );
                if !s.interp.is_empty() {
                    push_unique(&mut needed, dir(&s.interp));
                }
                self.add(
                    Severity::Problem,
                    format!(
                        "{wt}: interpreter {} not found under cron",
                        go::quote(&interp_word)
                    ),
                    format!(
                        "{} starts with #!{}, and cron's PATH ({cron_path}) has no {interp_word}",
                        c.path, c.shebang
                    ),
                    fix,
                );
            }
        }
        if !needed.is_empty() {
            let mut all = needed;
            all.extend(split_path(&cron_path).into_iter().map(String::from));
            self.add(
                Severity::Problem,
                "cron's PATH is missing directories your command needs".into(),
                "cron does not read your shell profile, so it never sees the PATH you set there".into(),
                format!(
                    "add this line at the top of the crontab (it applies to every job below it), or use the absolute paths above:\n    PATH={}",
                    all.join(":")
                ),
            );
        }
    }

    fn check_variables(&mut self, cmd: &str) {
        for v in variables(cmd) {
            if self.cron.vars.contains_key(&v) {
                continue;
            }
            let Some(val) = self.shell.vars.get(&v) else {
                continue;
            };
            let shown = if SECRET_RE.is_match(&v) {
                "<value>".to_string()
            } else if val.len() > 80 {
                let mut cut = 80;
                while !val.is_char_boundary(cut) {
                    cut -= 1;
                }
                format!("{}…", &val[..cut])
            } else {
                val.clone()
            };
            self.add(
                Severity::Problem,
                format!("${v} is empty under cron"),
                format!(
                    "your shell sets {v}, but cron only passes SHELL, PATH, HOME, LOGNAME and the crontab's own variables"
                ),
                format!("add {v}={shown} to the crontab above the job (or set it inside the script)"),
            );
        }
    }

    fn check_shell(&mut self, cmd: &str) {
        let (cs, ss) = (self.cron.shell.clone(), self.shell.shell.clone());
        if cs == ss {
            return;
        }
        let b = bashisms(cmd);
        if !b.is_empty() && !cs.ends_with("bash") && !cs.ends_with("zsh") {
            let bash = if ss.ends_with("bash") {
                ss.as_str()
            } else {
                "/bin/bash"
            };
            self.add(
                Severity::Problem,
                format!("bash syntax, but cron runs {cs}"),
                format!(
                    "the command uses {}; {cs} (dash on Debian/Ubuntu) does not support it",
                    b.join(", ")
                ),
                format!("add SHELL={bash} to the crontab, or rewrite it in POSIX sh"),
            );
            return;
        }
        self.add(
            Severity::Info,
            "different shell".into(),
            format!("cron runs the line with {cs}, your terminal uses {ss}"),
            String::new(),
        );
    }

    fn check_dirs(&mut self) {
        let get = |e: &Env| e.vars.get("HOME").cloned().unwrap_or_default();
        let (ch, sh) = (get(&self.cron), get(&self.shell));
        if ch != sh && !sh.is_empty() {
            self.add(
                Severity::Warning,
                "HOME differs".into(),
                format!("cron HOME={ch}, shell HOME={sh}"),
                String::new(),
            );
        }
        if self.cron.dir != self.shell.dir {
            let detail = format!(
                "cron starts jobs in {}; you are in {}, so relative paths resolve differently",
                self.cron.dir, self.shell.dir
            );
            self.add(
                Severity::Info,
                "working directory differs".into(),
                detail,
                String::new(),
            );
        }
    }

    fn execute(&mut self, ctx: &Context, o: &Options) {
        let ex: Arc<dyn Executor> = o.exec.clone().unwrap_or_else(|| {
            Arc::new(Local {
                kill_grace: Duration::from_secs(1),
                ..Local::default()
            })
        });
        let timeout = if o.timeout.is_zero() {
            Duration::from_secs(60)
        } else {
            o.timeout
        };
        let run = |e: &Env| {
            let spec = Spec {
                job_id: "doctor".into(),
                command: o.command.clone(),
                stdin: o.stdin.clone(),
                shell: e.shell.clone(),
                env: if e.vars.is_empty() {
                    None
                } else {
                    Some(std::sync::Arc::new(e.vars.clone()))
                },
                dir: e.dir.clone(),
                timeout,
                user: o.user.as_str().into(),
                ..Spec::default()
            };
            ex.run(ctx, &spec, jiff::Timestamp::now())
        };
        let (c, s) = (run(&self.cron), run(&self.shell));
        let (cok, sok) = (
            c.status == RunStatus::Succeeded,
            s.status == RunStatus::Succeeded,
        );
        let ctail = tail_lines(&c.stderr_tail, 5);
        let stail = tail_lines(&s.stderr_tail, 5);
        match (cok, sok) {
            (true, true) => self.add(
                Severity::Info,
                "runs in both environments".into(),
                "exit 0 under cron and in your shell".into(),
                String::new(),
            ),
            (false, true) => self.add(
                Severity::Problem,
                format!(
                    "fails under cron (exit {}), works in your shell",
                    c.exit_code
                ),
                first_non_empty(&[&ctail, &c.reason]).to_string(),
                "see the findings above for the likely cause".into(),
            ),
            (true, false) => self.add(
                Severity::Warning,
                format!(
                    "works under cron, fails in your shell (exit {})",
                    s.exit_code
                ),
                first_non_empty(&[&stail, &s.reason]).to_string(),
                String::new(),
            ),
            (false, false) => {
                let mut detail = first_non_empty(&[&ctail, &c.reason]).to_string();
                if c.exit_code != s.exit_code {
                    detail = format!(
                        "cron exit {}, shell exit {}\n{detail}",
                        c.exit_code, s.exit_code
                    );
                }
                self.add(
                    Severity::Warning,
                    "fails in both environments".into(),
                    detail,
                    "this is not (only) an environment problem: fix the command first".into(),
                );
            }
        }
        self.cron_run = Some(c);
        self.shell_run = Some(s);
    }
}

static SECRET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(pass|secret|token|key|credential|auth)").unwrap());

fn fix_for(path: &str, problem: &str) -> String {
    if problem.contains("not executable") {
        format!("make it executable: chmod +x {path}")
    } else if problem.contains("relative path") {
        format!("use an absolute path, or cd first: cd /the/dir && {path}")
    } else if problem.contains("not found") {
        "check the spelling, or install it; then use its absolute path".into()
    } else {
        String::new()
    }
}

/// Analyzes (and, with `execute`, runs) the command in both environments.
pub fn diagnose(ctx: &Context, o: Options) -> Report {
    let mut r = Report {
        command: o.command.clone(),
        cron: o.cron.clone(),
        shell: o.shell.clone(),
        ..Report::default()
    };
    let var = |e: &Env, k: &str| e.vars.get(k).cloned().unwrap_or_default();
    if r.cron.shell.is_empty() {
        r.cron.shell = first_non_empty(&[&var(&o.cron, "SHELL"), CRON_SHELL]).to_string();
    }
    if r.shell.shell.is_empty() {
        r.shell.shell = first_non_empty(&[&var(&o.shell, "SHELL"), "/bin/sh"]).to_string();
    }
    if r.cron.dir.is_empty() {
        r.cron.dir = first_non_empty(&[&var(&o.cron, "HOME"), "/"]).to_string();
    }
    if r.shell.dir.is_empty() {
        r.shell.dir = std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    if o.raw && unescaped_percent(&o.command) {
        r.add(
            Severity::Problem,
            "unescaped % in the command".into(),
            "cron turns every unescaped % into a newline and feeds the rest to stdin, so the command is cut short (date +%Y-%m-%d is the classic case)".into(),
            format!("escape each % as \\% in the crontab line: {}", words::escape_percent(&o.command)),
        );
    }
    r.check_path();
    r.check_binaries(&o.command);
    r.check_variables(&o.command);
    r.check_shell(&o.command);
    r.check_dirs();
    if o.execute {
        r.execute(ctx, &o);
    }
    // Stable: problems first, then warnings, then info; order within a severity is kept.
    r.findings.sort_by_key(|f| std::cmp::Reverse(f.severity));
    r
}

/// Go's `os.Expand`: replaces `$var` and `${var}` using `mapping`.
fn expand(s: &str, mapping: impl Fn(&str) -> String) -> String {
    let b = s.as_bytes();
    let mut buf: Option<String> = None;
    let mut i = 0;
    let mut j = 0;
    while j < b.len() {
        if b[j] == b'$' && j + 1 < b.len() {
            let out = buf.get_or_insert_with(String::new);
            out.push_str(&s[i..j]);
            let (name, w) = shell_name(&s[j + 1..]);
            if name.is_empty() && w > 0 {
                // Invalid syntax; eat the characters.
            } else if name.is_empty() {
                out.push('$');
            } else {
                out.push_str(&mapping(name));
            }
            j += w;
            i = j + 1;
        }
        j += 1;
    }
    match buf {
        None => s.to_string(),
        Some(mut out) => {
            out.push_str(&s[i.min(s.len())..]);
            out
        }
    }
}

fn is_special_var(c: u8) -> bool {
    matches!(
        c,
        b'*' | b'#' | b'$' | b'@' | b'!' | b'?' | b'-' | b'0'..=b'9'
    )
}

/// Go's `getShellName`: the variable name at the start of `s` and how many bytes it spans.
fn shell_name(s: &str) -> (&str, usize) {
    let b = s.as_bytes();
    if b[0] == b'{' {
        if b.len() > 2 && is_special_var(b[1]) && b[2] == b'}' {
            return (&s[1..2], 3);
        }
        for i in 1..b.len() {
            if b[i] == b'}' {
                if i == 1 {
                    return ("", 2); // bad syntax; eat "${}"
                }
                return (&s[1..i], i + 1);
            }
        }
        return ("", 1); // bad syntax; eat "${"
    }
    if is_special_var(b[0]) {
        return (&s[0..1], 1);
    }
    let n = b
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
        .count();
    (&s[..n], n)
}

/// Lexically cleans a slash-separated path (Go's `filepath.Clean`).
fn clean(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let rooted = p.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for e in p.split('/') {
        match e {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            e => parts.push(e),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

fn join(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (true, false) => clean(b),
        (false, true) => clean(a),
        (false, false) => clean(&format!("{a}/{b}")),
    }
}

/// Go's `filepath.Dir`.
fn dir(p: &str) -> String {
    match p.rfind('/') {
        Some(i) => clean(&p[..=i]),
        None => ".".into(),
    }
}

fn base(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return if p.is_empty() { "." } else { "/" };
    }
    t.rsplit('/').next().unwrap_or(t)
}

/// Finds where `word` runs in env `e`, following `#!/usr/bin/env X` shebangs.
fn resolve(word: &str, e: &Env) -> Resolution {
    let word = expand(word, |k| e.vars.get(k).cloned().unwrap_or_default());
    let mut res = Resolution::default();
    let p;
    if word.contains('/') {
        let abs = word.starts_with('/');
        p = if abs {
            word.clone()
        } else {
            join(&e.dir, &word)
        };
        match std::fs::metadata(&p) {
            Err(_) if !abs => {
                res.problem = format!("relative path {word} does not exist in {}", e.dir);
                return res;
            }
            Err(_) => {
                res.problem = "not found".into();
                return res;
            }
            Ok(md) if md.is_dir() => {
                res.problem = "is a directory".into();
                return res;
            }
            Ok(md) if md.permissions().mode() & 0o111 == 0 => {
                res.path = p;
                res.problem = "not executable (Permission denied)".into();
                return res;
            }
            Ok(_) => {}
        }
    } else {
        p = look_path(&word, e.path());
        if p.is_empty() {
            res.problem = "not found".into();
            return res;
        }
    }
    let sb = shebang(&p);
    res.path = p;
    if !sb.is_empty() {
        res.interp_ok = true;
        let f: Vec<&str> = sb.split_whitespace().collect();
        if f.len() >= 2 && base(f[0]) == "env" {
            let interp = if f[1] == "-S" && f.len() >= 3 {
                f[2]
            } else {
                f[1]
            };
            res.interp = look_path(interp, e.path());
            res.interp_ok = !res.interp.is_empty();
        } else if !f.is_empty() {
            if Path::new(f[0]).exists() {
                res.interp = f[0].to_string();
            } else {
                res.interp_ok = false;
            }
        }
        res.shebang = sb;
    }
    res
}

/// Searches PATH dirs for an executable regular file named `name`.
fn look_path(name: &str, path: &str) -> String {
    for d in split_path(path) {
        let p = join(d, name);
        if let Ok(md) = std::fs::metadata(&p)
            && !md.is_dir()
            && md.permissions().mode() & 0o111 != 0
        {
            return p;
        }
    }
    String::new()
}

fn shebang(path: &str) -> String {
    let Ok(f) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    if f.take(256).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    if let Some(i) = buf.iter().position(|&c| c == b'\n') {
        buf.truncate(i + 1);
    }
    let line = String::from_utf8_lossy(&buf);
    match line.strip_prefix("#!") {
        Some(rest) => rest.trim().to_string(),
        None => String::new(),
    }
}

fn split_path(p: &str) -> Vec<&str> {
    p.split(':').filter(|d| !d.is_empty()).collect()
}

fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.trim_end_matches('\n').split('\n').collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n").trim().to_string()
}

const ENV_BEGIN: &str = "__TICK_ENV_BEGIN__";
const ENV_END: &str = "__TICK_ENV_END__";

/// Captures the environment of the user's login shell (`shell -l -i`), which is where PATH
/// tweaks from ~/.profile, ~/.bashrc or ~/.zshrc live. Output noise from rc files is ignored
/// thanks to markers. Callers usually fall back to the process environment on error.
pub fn login_shell_env(ctx: &Context, shell: &str) -> Result<BTreeMap<String, String>, String> {
    login_shell_env_with(ctx, shell, &[])
}

/// [`login_shell_env`] of another account: the shell runs as `user` (root only), from a clean
/// environment holding just that account's HOME, USER, LOGNAME, SHELL and a default PATH, so
/// nothing of the caller's environment (or privileges) reaches it.
pub fn login_shell_env_as(
    ctx: &Context,
    acct: &tick_executor::Account,
    shell: &str,
) -> Result<BTreeMap<String, String>, String> {
    let cred = tick_executor::proc::credential_for(&acct.name)?
        .ok_or_else(|| format!("doctor: {} is the current user", acct.name))?;
    let shell = if shell.is_empty() { "/bin/sh" } else { shell };
    let vars = [
        ("HOME", acct.home.as_str()),
        ("USER", acct.name.as_str()),
        ("LOGNAME", acct.name.as_str()),
        ("SHELL", shell),
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
    ];
    login_shell_env_inner(ctx, shell, &vars, Some(&cred))
}

/// Like [`login_shell_env`], with extra variables set on the shell's environment.
pub fn login_shell_env_with(
    ctx: &Context,
    shell: &str,
    overrides: &[(&str, &str)],
) -> Result<BTreeMap<String, String>, String> {
    login_shell_env_inner(ctx, shell, overrides, None)
}

fn login_shell_env_inner(
    ctx: &Context,
    shell: &str,
    overrides: &[(&str, &str)],
    cred: Option<&tick_executor::proc::Credential>,
) -> Result<BTreeMap<String, String>, String> {
    let shell = if shell.is_empty() {
        let s = std::env::var("SHELL").unwrap_or_default();
        if s.is_empty() {
            "/bin/sh".to_string()
        } else {
            s
        }
    } else {
        shell.to_string()
    };
    let script = format!("printf '\\n%s\\n' {ENV_BEGIN}; env; printf '%s\\n' {ENV_END}");
    let mut cmd = Command::new(&shell);
    cmd.args(["-l", "-i", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(c) = cred {
        cmd.env_clear();
        // Another user's shell must not reach root's terminal: from its rc files a background
        // process could open /dev/tty and type commands into root's shell (TIOCSTI). It gets
        // its own session (no controlling terminal) and process group, and the whole group is
        // killed once its environment is read.
        tick_executor::proc::set_process_group(&mut cmd);
        tick_executor::proc::apply_credential(&mut cmd, c);
    }
    for (k, v) in overrides {
        cmd.env(k, v);
    }
    let fail = |e: String| format!("doctor: {shell} -l -i: {e}");
    let mut child = cmd
        .spawn()
        .map_err(|e| fail(tick_executor::proc::io_error(&e)))?;
    let out = Arc::new(Mutex::new(Vec::new()));
    let (dtx, drx) = std::sync::mpsc::channel();
    if let Some(mut pipe) = child.stdout.take() {
        let out = out.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                out.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend_from_slice(&buf[..n]);
            }
            let _ = dtx.send(());
        });
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut err: Option<String> = None;
    let pid = child.id();
    // Kills what is left of another user's shell: before it is reaped, so the group id cannot
    // belong to anyone else yet.
    let end_group = || {
        if cred.is_some() {
            tick_executor::proc::signal_group(Some(pid), true);
        }
    };
    loop {
        let gone = if cred.is_some() {
            tick_executor::proc::exited_unreaped(pid)
        } else {
            None
        };
        if gone == Some(false) {
            if ctx.is_done() || Instant::now() >= deadline {
                end_group();
                let _ = child.kill();
                let _ = child.wait();
                err = Some(
                    ctx.err()
                        .map_or("signal: killed".to_string(), |e| e.to_string()),
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        if gone == Some(true) {
            end_group();
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    let (_, why) = tick_executor::proc::exit_info(Some(st), None);
                    err = Some(why);
                }
                break;
            }
            Ok(None) => {}
            Err(e) => {
                err = Some(tick_executor::proc::io_error(&e));
                break;
            }
        }
        if ctx.is_done() || Instant::now() >= deadline {
            end_group();
            let _ = child.kill();
            let _ = child.wait();
            err = Some(
                ctx.err()
                    .map_or("signal: killed".to_string(), |e| e.to_string()),
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Like Go's WaitDelay: give background children holding stdout one second.
    let _ = drx.recv_timeout(Duration::from_secs(1));
    let text = String::from_utf8_lossy(&out.lock().unwrap_or_else(|p| p.into_inner())).into_owned();
    if let Some(e) = err
        && text.is_empty()
    {
        return Err(fail(e));
    }
    parse_env_output(&text, ENV_BEGIN, ENV_END)
        .ok_or_else(|| format!("doctor: could not read the environment of {shell}"))
}

static ENV_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap());

/// Parses `env` output between `begin` and `end` marker lines. Lines that do not start with
/// `NAME=` continue the previous value (values with newlines).
pub fn parse_env_output(s: &str, begin: &str, end: &str) -> Option<BTreeMap<String, String>> {
    let i = s.find(&format!("\n{begin}\n"))?;
    let j = s.rfind(&format!("\n{end}"))?;
    let start = i + begin.len() + 2;
    if j < i || j + 1 < start {
        return None;
    }
    let body = &s[start..j + 1];
    let mut env = BTreeMap::new();
    let mut last = String::new();
    for line in body.strip_suffix('\n').unwrap_or(body).split('\n') {
        if ENV_KEY_RE.is_match(line) {
            let (k, v) = line.split_once('=').unwrap_or((line, ""));
            env.insert(k.to_string(), v.to_string());
            last = k.to_string();
        } else if !last.is_empty()
            && let Some(v) = env.get_mut(&last)
        {
            v.push('\n');
            v.push_str(line);
        }
    }
    Some(env)
}

#[cfg(test)]
mod tests;
