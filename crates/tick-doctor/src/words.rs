//! A small sh lexer: which programs a command line runs, which variables it reads, and which
//! bash-only syntax it uses. It works on bytes and never fails.
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// A command word found in a shell command line: the program each simple command runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    /// As written, quotes removed (may contain `$VAR`).
    pub text: String,
}

const BUILTINS: &[&str] = &[
    ".", ":", "[", "[[", "alias", "bg", "break", "builtin", "case", "cd", "command", "continue",
    "declare", "do", "done", "echo", "elif", "else", "esac", "eval", "exit", "export", "false",
    "fg", "fi", "for", "function", "getopts", "hash", "if", "in", "jobs", "kill", "let", "local",
    "printf", "pwd", "read", "readonly", "return", "select", "set", "shift", "source", "test",
    "then", "time", "trap", "true", "type", "typeset", "ulimit", "umask", "unalias", "unset",
    "until", "wait", "while", "{", "}", "!",
];

/// Keywords after which the next word starts a new command.
const KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "do", "while", "until", "!", "{", "time",
];

/// Wrappers run their argument as a command (options starting with "-" and plain numbers are
/// skipped). The flag says whether the wrapper is itself a binary to resolve (false: builtin).
const WRAPPERS: &[(&str, bool)] = &[
    ("sudo", true),
    ("env", true),
    ("nice", true),
    ("nohup", true),
    ("exec", false),
    ("timeout", true),
    ("ionice", true),
    ("flock", true),
    ("chronic", true),
    ("setsid", true),
    ("stdbuf", true),
    ("xargs", true),
    ("command", false),
    ("builtin", false),
];

/// Options of wrappers that take a separate argument.
fn opt_arg(wrapper: &str, opt: &str) -> bool {
    let opts: &[&str] = match wrapper {
        "sudo" => &["-u", "-g", "-C", "-D"],
        "nice" => &["-n"],
        "ionice" => &["-c", "-n"],
        "timeout" => &["-s", "-k"],
        "flock" => &["-w", "-E"],
        "stdbuf" => &["-i", "-o", "-e"],
        "xargs" => &["-n", "-I", "-P", "-d"],
        _ => &[],
    };
    opts.contains(&opt)
}

/// `^[A-Za-z_][A-Za-z0-9_]*=`
pub(crate) fn is_assign(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    for &c in &b[1..] {
        if c == b'=' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || c == b'_') {
            return false;
        }
    }
    false
}

/// `^[0-9.]+[smhd]?$`
fn is_num(s: &str) -> bool {
    let b = s.as_bytes();
    let n = b
        .iter()
        .take_while(|c| c.is_ascii_digit() || **c == b'.')
        .count();
    n > 0 && (n == b.len() || (n + 1 == b.len() && matches!(b[n], b's' | b'm' | b'h' | b'd')))
}

#[derive(Debug)]
struct Token {
    text: String,
    op: bool,   // ; | & && || ( ) newline
    file: bool, // redirect target, never a command
}

#[derive(Default)]
struct Lexer {
    toks: Vec<Token>,
    buf: Vec<u8>,
    in_word: bool,
    next_is_file: bool,
}

impl Lexer {
    fn flush(&mut self) {
        if self.in_word {
            let text = String::from_utf8_lossy(&self.buf).into_owned();
            self.toks.push(Token {
                text,
                op: false,
                file: self.next_is_file,
            });
            self.next_is_file = false;
        }
        self.buf.clear();
        self.in_word = false;
    }

    fn op(&mut self, o: &str) {
        self.flush();
        self.toks.push(Token {
            text: o.to_string(),
            op: true,
            file: false,
        });
    }
}

fn index_byte(s: &[u8], c: u8) -> Option<usize> {
    s.iter().position(|&x| x == c)
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Splits a command line into words and operators with basic sh quoting rules. Command
/// substitutions inside double quotes are returned separately for analysis. Unbalanced quotes
/// simply end at the end of input.
fn lex(cmd: &str) -> (Vec<Token>, Vec<String>) {
    let s = cmd.as_bytes();
    let mut lx = Lexer::default();
    let mut subs = Vec::new();
    let mut in_backtick = false;
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        match c {
            b'\\' if i + 1 < s.len() => {
                lx.buf.push(s[i + 1]);
                lx.in_word = true;
                i += 1;
            }
            b'\'' => {
                let j = index_byte(&s[i + 1..], b'\'').unwrap_or(s.len() - i - 1);
                lx.buf.extend_from_slice(&s[i + 1..i + 1 + j]);
                lx.in_word = true;
                i += j + 1;
            }
            b'"' => {
                let mut j = i + 1;
                while j < s.len() && s[j] != b'"' {
                    if s[j] == b'\\' && j + 1 < s.len() {
                        j += 1;
                    }
                    j += 1;
                }
                let quoted = &s[i + 1..j.min(s.len())];
                subs.extend(substitutions(quoted));
                // ReplaceAll(quoted, `\"`, `"`)
                let mut k = 0;
                while k < quoted.len() {
                    if quoted[k] == b'\\' && k + 1 < quoted.len() && quoted[k + 1] == b'"' {
                        lx.buf.push(b'"');
                        k += 2;
                    } else {
                        lx.buf.push(quoted[k]);
                        k += 1;
                    }
                }
                lx.in_word = true;
                i = j;
            }
            b'$' if i + 1 < s.len() && s[i + 1] == b'(' => {
                lx.op("(");
                i += 1;
            }
            b'`' => {
                lx.op(if in_backtick { ")" } else { "(" });
                in_backtick = !in_backtick;
            }
            b' ' | b'\t' => lx.flush(),
            b'\n' | b';' | b'(' | b')' => lx.op(&(c as char).to_string()),
            b'|' | b'&' => {
                if c == b'&' && i + 1 < s.len() && s[i + 1] == b'>' {
                    // &> file
                    lx.flush();
                    i += 2;
                    lx.next_is_file = true;
                    continue;
                }
                if i + 1 < s.len() && s[i + 1] == c {
                    i += 1;
                }
                lx.op(&(c as char).to_string());
            }
            b'>' | b'<' => {
                // A pure-digit word right before is a fd number: "2>&1".
                if lx.in_word && !lx.buf.is_empty() && lx.buf.iter().all(u8::is_ascii_digit) {
                    lx.buf.clear();
                    lx.in_word = false;
                }
                lx.flush();
                while i + 1 < s.len() && matches!(s[i + 1], b'>' | b'<' | b'|') {
                    i += 1;
                }
                if i + 1 < s.len() && s[i + 1] == b'&' {
                    i += 1;
                    while i + 1 < s.len() && (s[i + 1].is_ascii_digit() || s[i + 1] == b'-') {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if !(i + 1 < s.len() && s[i + 1] == b'(') {
                    // not a process substitution <(cmd)
                    lx.next_is_file = true;
                }
            }
            _ => {
                lx.buf.push(c);
                lx.in_word = true;
            }
        }
        i += 1;
    }
    lx.flush();
    (lx.toks, subs)
}

/// The bodies of `$(...)` and `` `...` `` in `s` (the inside of a double-quoted string).
fn substitutions(s: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\' {
            i += 1;
        } else if s[i] == b'$' && i + 1 < s.len() && s[i + 1] == b'(' {
            let (mut depth, mut j) = (1, i + 2);
            while j < s.len() && depth > 0 {
                if s[j] == b'(' {
                    depth += 1;
                } else if s[j] == b')' {
                    depth -= 1;
                }
                j += 1;
            }
            let end = if depth == 0 { j - 1 } else { j };
            out.push(lossy(&s[i + 2..end]));
            i = j - 1;
        } else if s[i] == b'`' {
            let j = index_byte(&s[i + 1..], b'`').unwrap_or(s.len() - i - 1);
            out.push(lossy(&s[i + 1..i + 1 + j]));
            i += j + 1;
        }
        i += 1;
    }
    out
}

/// The program words of every simple command in a shell command line, in order and
/// de-duplicated, skipping builtins, keywords, variable assignments, redirect targets and
/// wrapper options ("sudo -u x", "timeout 60", "env A=1").
pub fn command_words(cmd: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    collect_words(cmd, &mut seen, &mut out, 0);
    out
}

fn collect_words(cmd: &str, seen: &mut HashSet<String>, out: &mut Vec<Word>, depth: usize) {
    if depth > 8 {
        return;
    }
    let (toks, subs) = lex(cmd);
    let mut expect_cmd = true;
    let mut wrapper = String::new();
    let mut skip_arg = false;
    // For each open "(": whether a command is still expected after the matching ")".
    // "$(cmd) arg" and "(sub) arg": no (the substitution was the command);
    // "VAR=$(cmd) prog": yes (it was an assignment value).
    let mut stack: Vec<bool> = Vec::new();
    let mut prev_assign = false;
    for t in &toks {
        if t.op {
            if t.text == "(" {
                stack.push(expect_cmd && prev_assign);
            } else if t.text == ")"
                && let Some(e) = stack.pop()
            {
                expect_cmd = e;
                wrapper.clear();
                skip_arg = false;
                prev_assign = false;
                continue;
            }
            expect_cmd = true;
            wrapper.clear();
            skip_arg = false;
            prev_assign = false;
            continue;
        }
        prev_assign = t.text.ends_with('=') && is_assign(&t.text);
        if t.file || !expect_cmd {
            continue;
        }
        let w = t.text.as_str();
        if skip_arg {
            skip_arg = false;
            continue;
        }
        if !wrapper.is_empty() {
            if w.starts_with('-') {
                skip_arg = opt_arg(&wrapper, w);
                continue;
            }
            if is_assign(w) || is_num(w) {
                continue;
            }
            if wrapper == "flock" {
                // flock [opts] FILE CMD
                wrapper = "flock-file".to_string();
                continue;
            }
        }
        if is_assign(w) && wrapper.is_empty() {
            continue;
        }
        if KEYWORDS.contains(&w) {
            continue;
        }
        if let Some((_, is_bin)) = WRAPPERS.iter().find(|(n, _)| *n == w) {
            wrapper = w.to_string();
            if *is_bin && seen.insert(w.to_string()) {
                out.push(Word {
                    text: w.to_string(),
                });
            }
            continue;
        }
        expect_cmd = false;
        wrapper.clear();
        if BUILTINS.contains(&w) || w.is_empty() {
            continue;
        }
        if seen.insert(w.to_string()) {
            out.push(Word {
                text: w.to_string(),
            });
        }
    }
    for sub in subs {
        collect_words(&sub, seen, out, depth + 1);
    }
}

static VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)").unwrap());

/// The names of environment variables a command references (`$X` or `${X}`).
pub fn variables(cmd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in VAR_RE.captures_iter(cmd) {
        let name = c[1].to_string();
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

// `\s` is spelled as RE2's ASCII class so matching is the same as in Go.
static BASHISMS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (
            r"(^|[\t\n\f\r ;&|(])source[\t\n\f\r ]",
            "source (use . instead)",
        ),
        (r"\[\[", "[[ ... ]]"),
        (r"[<>]\(", "process substitution <(...)"),
        (
            r"(^|[\t\n\f\r ;&|])function[\t\n\f\r ]",
            "the function keyword",
        ),
        (
            r"\{[^{}\t\n\f\r ]*,[^{}\t\n\f\r ]*\}",
            "brace expansion {a,b}",
        ),
        (r"&>", "&> redirection"),
        (r"\$'", "$'...' strings"),
        (r"(^|[\t\n\f\r ])shopt[\t\n\f\r ]", "shopt"),
    ]
    .into_iter()
    .map(|(re, what)| (Regex::new(re).unwrap(), what))
    .collect()
});

/// bash/zsh-only syntax in `cmd` that /bin/sh (dash on Debian/Ubuntu) rejects.
pub fn bashisms(cmd: &str) -> Vec<String> {
    BASHISMS
        .iter()
        .filter(|(re, _)| re.is_match(cmd))
        .map(|(_, w)| w.to_string())
        .collect()
}

/// Whether `cmd` has a % that cron would turn into a newline.
pub fn unescaped_percent(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i] == b'%' {
            return true;
        }
        i += 1;
    }
    false
}

/// Escapes every unescaped % as \%.
pub(crate) fn escape_percent(cmd: &str) -> String {
    let b = cmd.as_bytes();
    let mut out = Vec::with_capacity(b.len() + 4);
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            out.extend_from_slice(&b[i..i + 2]);
            i += 2;
            continue;
        }
        if b[i] == b'%' {
            out.push(b'\\');
        }
        out.push(b[i]);
        i += 1;
    }
    lossy(&out)
}
