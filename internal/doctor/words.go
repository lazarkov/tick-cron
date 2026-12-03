package doctor

import (
	"regexp"
	"strings"
)

// Word is a command word found in a shell command line: the program each simple command runs.
type Word struct {
	Text string // as written, quotes removed (may contain $VAR)
}

var builtins = map[string]bool{
	".": true, ":": true, "[": true, "[[": true, "alias": true, "bg": true, "break": true, "builtin": true, "case": true,
	"cd": true, "command": true, "continue": true, "declare": true, "do": true, "done": true, "echo": true, "elif": true,
	"else": true, "esac": true, "eval": true, "exit": true, "export": true, "false": true, "fg": true, "fi": true,
	"for": true, "function": true, "getopts": true, "hash": true, "if": true, "in": true, "jobs": true, "kill": true,
	"let": true, "local": true, "printf": true, "pwd": true, "read": true, "readonly": true, "return": true, "select": true,
	"set": true, "shift": true, "source": true, "test": true, "then": true, "time": true, "trap": true, "true": true,
	"type": true, "typeset": true, "ulimit": true, "umask": true, "unalias": true, "unset": true, "until": true,
	"wait": true, "while": true, "{": true, "}": true, "!": true,
}

// keywords after which the next word starts a new command.
var keywords = map[string]bool{"if": true, "then": true, "else": true, "elif": true, "do": true, "while": true, "until": true, "!": true, "{": true, "time": true}

// wrappers run their argument as a command (options starting with "-" and plain numbers are
// skipped). The value says whether the wrapper is itself a binary to resolve (false: builtin).
var wrappers = map[string]bool{
	"sudo": true, "env": true, "nice": true, "nohup": true, "exec": false, "timeout": true, "ionice": true,
	"flock": true, "chronic": true, "setsid": true, "stdbuf": true, "xargs": true, "command": false, "builtin": false,
}

// options of wrappers that take a separate argument.
var optArg = map[string]map[string]bool{
	"sudo":    {"-u": true, "-g": true, "-C": true, "-D": true},
	"nice":    {"-n": true},
	"ionice":  {"-c": true, "-n": true},
	"timeout": {"-s": true, "-k": true},
	"flock":   {"-w": true, "-E": true},
	"stdbuf":  {"-i": true, "-o": true, "-e": true},
	"xargs":   {"-n": true, "-I": true, "-P": true, "-d": true},
}

var assignRe = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*=`)
var numRe = regexp.MustCompile(`^[0-9.]+[smhd]?$`)

type token struct {
	text string
	op   bool // ; | & && || ( ) newline
	file bool // redirect target, never a command
}

// lex splits a command line into words and operators with basic sh quoting rules.
// Command substitutions inside double quotes are returned in subs for separate analysis.
// It never fails: unbalanced quotes simply end at the end of input.
func lex(s string) (toks []token, subs []string) {
	inBacktick := false
	var buf strings.Builder
	inWord, nextIsFile := false, false
	flush := func() {
		if inWord {
			toks = append(toks, token{text: buf.String(), file: nextIsFile})
			nextIsFile = false
		}
		buf.Reset()
		inWord = false
	}
	op := func(o string) { flush(); toks = append(toks, token{text: o, op: true}) }
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c == '\\' && i+1 < len(s):
			buf.WriteByte(s[i+1])
			inWord = true
			i++
		case c == '\'':
			j := strings.IndexByte(s[i+1:], '\'')
			if j < 0 {
				j = len(s) - i - 1
			}
			buf.WriteString(s[i+1 : i+1+j])
			inWord = true
			i += j + 1
		case c == '"':
			j := i + 1
			for j < len(s) && s[j] != '"' {
				if s[j] == '\\' && j+1 < len(s) {
					j++
				}
				j++
			}
			quoted := s[i+1 : min(j, len(s))]
			subs = append(subs, substitutions(quoted)...)
			buf.WriteString(strings.ReplaceAll(quoted, `\"`, `"`))
			inWord = true
			i = j
		case c == '$' && i+1 < len(s) && s[i+1] == '(':
			op("(")
			i++
		case c == '`':
			if inBacktick {
				op(")")
			} else {
				op("(")
			}
			inBacktick = !inBacktick
		case c == ' ' || c == '\t':
			flush()
		case c == '\n' || c == ';' || c == '(' || c == ')':
			op(string(c))
		case c == '|' || c == '&':
			if c == '&' && i+1 < len(s) && s[i+1] == '>' { // &> file
				flush()
				i++
				nextIsFile = true
				continue
			}
			if i+1 < len(s) && s[i+1] == c {
				i++
			}
			op(string(c))
		case c == '>' || c == '<':
			// A pure-digit word right before is a fd number: "2>&1".
			if inWord && isDigits(buf.String()) {
				buf.Reset()
				inWord = false
			}
			flush()
			for i+1 < len(s) && (s[i+1] == '>' || s[i+1] == '<' || s[i+1] == '|') {
				i++
			}
			if i+1 < len(s) && s[i+1] == '&' {
				i++
				for i+1 < len(s) && (s[i+1] >= '0' && s[i+1] <= '9' || s[i+1] == '-') {
					i++
				}
				continue
			}
			if i+1 < len(s) && s[i+1] == '(' { // process substitution <(cmd)
				continue
			}
			nextIsFile = true
		default:
			buf.WriteByte(c)
			inWord = true
		}
	}
	flush()
	return toks, subs
}

// substitutions returns the bodies of $(...) and `...` in s (no quote handling: s is the
// inside of a double-quoted string).
func substitutions(s string) []string {
	var out []string
	for i := 0; i < len(s); i++ {
		switch {
		case s[i] == '\\':
			i++
		case s[i] == '$' && i+1 < len(s) && s[i+1] == '(':
			depth, j := 1, i+2
			for ; j < len(s) && depth > 0; j++ {
				if s[j] == '(' {
					depth++
				} else if s[j] == ')' {
					depth--
				}
			}
			end := j
			if depth == 0 {
				end = j - 1
			}
			out = append(out, s[i+2:end])
			i = j - 1
		case s[i] == '`':
			j := strings.IndexByte(s[i+1:], '`')
			if j < 0 {
				j = len(s) - i - 1
			}
			out = append(out, s[i+1:i+1+j])
			i += j + 1
		}
	}
	return out
}

func isDigits(s string) bool {
	if s == "" {
		return false
	}
	for _, r := range s {
		if r < '0' || r > '9' {
			return false
		}
	}
	return true
}

// CommandWords returns the program words of every simple command in a shell command line,
// in order and de-duplicated, skipping builtins, keywords, variable assignments, redirect
// targets and wrapper options ("sudo -u x", "timeout 60", "env A=1").
func CommandWords(cmd string) []Word {
	var out []Word
	seen := map[string]bool{}
	commandWords(cmd, seen, &out, 0)
	return out
}

func commandWords(cmd string, seen map[string]bool, out *[]Word, depth int) {
	if depth > 8 {
		return
	}
	toks, subs := lex(cmd)
	expectCmd := true
	wrapper := ""
	skipArg := false
	// For each open "(": whether a command is still expected after the matching ")".
	// "$(cmd) arg" and "(sub) arg": no (the substitution was the command);
	// "VAR=$(cmd) prog": yes (it was an assignment value).
	var stack []bool
	prevAssign := false
	for _, t := range toks {
		if t.op {
			switch t.text {
			case "(":
				stack = append(stack, expectCmd && prevAssign)
			case ")":
				if n := len(stack); n > 0 {
					expectCmd, stack = stack[n-1], stack[:n-1]
					wrapper, skipArg, prevAssign = "", false, false
					continue
				}
			}
			expectCmd, wrapper, skipArg, prevAssign = true, "", false, false
			continue
		}
		prevAssign = strings.HasSuffix(t.text, "=") && assignRe.MatchString(t.text)
		if t.file || !expectCmd {
			continue
		}
		w := t.text
		if skipArg {
			skipArg = false
			continue
		}
		if wrapper != "" {
			if strings.HasPrefix(w, "-") {
				skipArg = optArg[wrapper][w]
				continue
			}
			if assignRe.MatchString(w) || numRe.MatchString(w) {
				continue
			}
			if wrapper == "flock" { // flock [opts] FILE CMD
				wrapper = "flock-file"
				continue
			}
		}
		if assignRe.MatchString(w) && wrapper == "" {
			continue
		}
		if keywords[w] {
			continue
		}
		if isBin, ok := wrappers[w]; ok {
			wrapper = w
			if isBin && !seen[w] {
				seen[w] = true
				*out = append(*out, Word{Text: w})
			}
			continue
		}
		expectCmd, wrapper = false, ""
		if builtins[w] || w == "" {
			continue
		}
		if !seen[w] {
			seen[w] = true
			*out = append(*out, Word{Text: w})
		}
	}
	for _, sub := range subs {
		commandWords(sub, seen, out, depth+1)
	}
}

var varRe = regexp.MustCompile(`\$\{?([A-Za-z_][A-Za-z0-9_]*)`)

// Variables returns the names of environment variables a command references ($X or ${X}).
func Variables(cmd string) []string {
	var out []string
	seen := map[string]bool{}
	for _, m := range varRe.FindAllStringSubmatch(cmd, -1) {
		if !seen[m[1]] {
			seen[m[1]] = true
			out = append(out, m[1])
		}
	}
	return out
}

var bashismRes = []struct {
	re   *regexp.Regexp
	what string
}{
	{regexp.MustCompile(`(^|[\s;&|(])source\s`), "source (use . instead)"},
	{regexp.MustCompile(`\[\[`), "[[ ... ]]"},
	{regexp.MustCompile(`[<>]\(`), "process substitution <(...)"},
	{regexp.MustCompile(`(^|[\s;&|])function\s`), "the function keyword"},
	{regexp.MustCompile(`\{[^{}\s]*,[^{}\s]*\}`), "brace expansion {a,b}"},
	{regexp.MustCompile(`&>`), "&> redirection"},
	{regexp.MustCompile(`\$'`), "$'...' strings"},
	{regexp.MustCompile(`(^|\s)shopt\s`), "shopt"},
}

// Bashisms lists bash/zsh-only syntax in cmd that /bin/sh (dash on Debian/Ubuntu) rejects.
func Bashisms(cmd string) []string {
	var out []string
	for _, b := range bashismRes {
		if b.re.MatchString(cmd) {
			out = append(out, b.what)
		}
	}
	return out
}

// UnescapedPercent reports whether cmd has a % that cron would turn into a newline.
func UnescapedPercent(cmd string) bool {
	for i := 0; i < len(cmd); i++ {
		if cmd[i] == '\\' {
			i++
			continue
		}
		if cmd[i] == '%' {
			return true
		}
	}
	return false
}
