// Package crontab parses crontab files (user and system formats) with cronie-compatible semantics,
// including environment lines, CRON_TZ, the % convention, and "# tick:" annotations.
//
// # Lines
//
// Blank lines and lines whose first non-blank character is "#" are ignored, except
// "# tick:" annotation comments (see below). A line of the form NAME=value (spaces
// around "=" allowed; the name or the value may be quoted with matching ' or ", which
// are stripped) sets an environment variable for the entries that follow it, as in
// cronie. Every other line is a job: a schedule (5 fields, 6 fields with leading
// seconds, or an @keyword), then for [System] crontabs a user name, then the command.
// A leading "-" before the schedule (cronie's "don't syslog this job") is accepted and
// reported in [Entry.NoLog].
//
// # Six fields
//
// Classic cron has no seconds field: "* * * * * * cmd" means "every minute, run
// '* cmd'". Tick treats a line as 6-field when its first six tokens form a valid
// seconds-first expression and a command (and user, for system crontabs) still
// follows, and warns that classic cron would read it differently.
//
// # Time zones
//
// CRON_TZ applies to the entries after it, as in cronie. Per the Tick spec, TZ does
// too when no CRON_TZ is in effect (cronie itself only passes TZ to the job's
// environment); CRON_TZ wins when both are set. An empty value resets it.
//
// # Percent signs
//
// In the command, the first unescaped "%" ends the command; the rest becomes the job's
// standard input, with each further unescaped "%" turned into a newline. "\%" stands
// for a literal "%" (the backslash is removed). This mirrors cronie's do_command.c,
// including how a backslash escapes only the following character.
//
// # Annotations
//
// A comment "# tick: key=value key2="quoted value"" applies to the next job line;
// several consecutive annotation comments accumulate. Values may be double-quoted
// (with \" and \\ escapes) or single-quoted. Keys not in [KnownAnnotationKeys] are
// kept and produce a warning. Annotations not followed by a job produce a warning.
package crontab

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"maps"
	"path/filepath"
	"strings"
	"time"

	"tick/internal/cronexpr"
)

// Kind selects user vs system crontab format (system crontabs have a user column).
type Kind int

const (
	User   Kind = iota // crontab -e files: no user column
	System             // /etc/crontab, /etc/cron.d/*: user column after the schedule
)

func (k Kind) String() string {
	if k == System {
		return "system"
	}
	return "user"
}

// Entry is one job line.
type Entry struct {
	Line        int               // 1-based line number
	Raw         string            // original line
	Schedule    string            // schedule expression as written ("*/5 * * * *", "@daily", 6-field ok)
	User        string            // System kind only
	Command     string            // command with % converted: text before the first unescaped %
	Stdin       string            // text after the first unescaped %, with remaining % → newlines
	Env         map[string]string // environment in effect for this entry (accumulated env lines)
	Timezone    string            // from CRON_TZ / TZ in effect, "" if none
	Annotations map[string]string // from the preceding "# tick:" comment(s)

	Seconds bool // the schedule has a leading seconds field (6 fields)
	Reboot  bool // the schedule is @reboot
	NoLog   bool // the line started with "-" (cronie: don't syslog this job)
}

// Location returns the entry's time zone: Timezone if set, else def (time.Local if nil).
func (e *Entry) Location(def *time.Location) (*time.Location, error) {
	if e.Timezone == "" {
		if def == nil {
			def = time.Local
		}
		return def, nil
	}
	return time.LoadLocation(e.Timezone)
}

// Expr parses the entry's schedule in its time zone (see [Entry.Location]). For
// @reboot entries it returns cronexpr.ErrReboot.
func (e *Entry) Expr(def *time.Location) (cronexpr.Schedule, error) {
	loc, err := e.Location(def)
	if err != nil {
		return nil, err
	}
	return cronexpr.Parse(e.Schedule, cronexpr.WithLocation(loc))
}

// Severity of a diagnostic.
type Severity int

const (
	Warning Severity = iota
	Error
)

func (s Severity) String() string {
	if s == Error {
		return "error"
	}
	return "warning"
}

// Diagnostic is a parse warning or error tied to a line.
type Diagnostic struct {
	Line     int
	Severity Severity
	Message  string
}

func (d Diagnostic) String() string {
	return fmt.Sprintf("line %d: %s: %s", d.Line, d.Severity, d.Message)
}

// HasErrors reports whether any diagnostic is an error.
func HasErrors(diags []Diagnostic) bool {
	for _, d := range diags {
		if d.Severity == Error {
			return true
		}
	}
	return false
}

// File is a parsed crontab.
type File struct {
	Path    string
	Kind    Kind
	Env     map[string]string // env lines in file order, last value wins
	Entries []Entry
}

// KnownAnnotationKeys lists the "# tick:" keys Tick understands. Parse warns about
// other keys (and keeps them). Packages that add keys should register them here in
// an init function.
var KnownAnnotationKeys = map[string]bool{
	"name": true, "retries": true, "backoff": true, "timeout": true, "lock": true,
	"alert": true, "late": true, "grace": true, "jitter": true, "catchup": true,
	"disabled": true, "tags": true,
	"expect.file": true, "expect.newer": true, "expect.minsize": true, "expect.maxsize": true,
	"expect.exit": true, "expect.stdout~": true, "expect.stdout!~": true,
	"expect.stderr~": true, "expect.stderr!~": true,
}

// KindForPath returns System for /etc/crontab and files directly in /etc/cron.d,
// and User otherwise.
func KindForPath(path string) Kind {
	p := filepath.ToSlash(filepath.Clean(path))
	if p == "/etc/crontab" || filepath.ToSlash(filepath.Dir(p)) == "/etc/cron.d" {
		return System
	}
	return User
}

// Parse reads a crontab. It returns diagnostics for problems it could recover from;
// err is non-nil only for I/O failures.
func Parse(r io.Reader, path string, kind Kind) (*File, []Diagnostic, error) {
	p := &parser{
		f:   &File{Path: path, Kind: kind, Env: map[string]string{}},
		env: map[string]string{},
	}
	br := bufio.NewReader(r)
	n := 0
	for {
		line, err := br.ReadString('\n')
		if len(line) > 0 {
			n++
			p.line(n, line)
		}
		if err == io.EOF {
			break
		}
		if err != nil {
			p.finish()
			return p.f, p.diags, err
		}
	}
	p.finish()
	return p.f, p.diags, nil
}

type parser struct {
	f      *File
	diags  []Diagnostic
	env    map[string]string
	cronTZ string
	tz     string
	crlf   bool

	pending     map[string]string // annotations waiting for the next entry
	pendingLine int
}

func (p *parser) warn(line int, format string, args ...any) {
	p.diags = append(p.diags, Diagnostic{Line: line, Severity: Warning, Message: fmt.Sprintf(format, args...)})
}

func (p *parser) errorf(line int, format string, args ...any) {
	p.diags = append(p.diags, Diagnostic{Line: line, Severity: Error, Message: fmt.Sprintf(format, args...)})
}

func (p *parser) finish() {
	if p.pending != nil {
		p.warn(p.pendingLine, "tick annotation is not followed by a job line")
		p.pending = nil
	}
}

func (p *parser) line(n int, raw string) {
	hasNL := strings.HasSuffix(raw, "\n")
	raw = strings.TrimSuffix(raw, "\n")
	if strings.HasSuffix(raw, "\r") {
		raw = strings.TrimSuffix(raw, "\r")
		if !p.crlf {
			p.crlf = true
			p.warn(n, "CRLF (DOS) line endings: classic cron keeps the \\r as part of commands and values")
		}
	}
	text := strings.TrimLeft(raw, " \t")
	if text == "" {
		return
	}
	if text[0] == '#' {
		if body, ok := annotationBody(text); ok {
			p.annotation(n, body)
		}
		return
	}
	if !hasNL {
		p.warn(n, "missing newline at end of file: classic cron ignores this last line")
	}
	if name, value, ok := parseEnv(text); ok {
		p.setEnv(n, name, value)
		return
	}
	p.entry(n, raw, text)
}

// annotationBody returns the text after "# tick:" (any blanks around "#" allowed).
func annotationBody(comment string) (string, bool) {
	s := strings.TrimLeft(comment[1:], " \t")
	if !strings.HasPrefix(s, "tick:") {
		return "", false
	}
	return s[len("tick:"):], true
}

// parseEnv recognizes cronie environment lines: NAME=value, with optional blanks
// around "=", and an optionally quoted name or value.
func parseEnv(s string) (name, value string, ok bool) {
	var rest string
	if s[0] == '"' || s[0] == '\'' {
		end := strings.IndexByte(s[1:], s[0])
		if end < 0 {
			return "", "", false
		}
		name, rest = s[1:1+end], s[2+end:]
	} else {
		i := strings.IndexAny(s, " \t=")
		if i < 0 {
			return "", "", false
		}
		name, rest = s[:i], s[i:]
	}
	rest = strings.TrimLeft(rest, " \t")
	if name == "" || !strings.HasPrefix(rest, "=") {
		return "", "", false
	}
	value = strings.TrimSpace(rest[1:])
	if len(value) >= 2 && (value[0] == '"' || value[0] == '\'') && value[len(value)-1] == value[0] {
		value = value[1 : len(value)-1]
	}
	return name, value, true
}

func (p *parser) setEnv(n int, name, value string) {
	p.env[name] = value
	p.f.Env[name] = value
	if strings.Contains(value, "$") && name != "CRON_TZ" && name != "TZ" {
		p.warn(n, "%s contains \"$\": cron does not expand variables in environment lines", name)
	}
	switch name {
	case "CRON_TZ":
		if value != "" {
			if _, err := time.LoadLocation(value); err != nil {
				p.errorf(n, "CRON_TZ=%s: unknown time zone", value)
			}
		}
		p.cronTZ = value
	case "TZ":
		p.tz = value
		if value != "" {
			if _, err := time.LoadLocation(value); err != nil {
				// TZ may be a POSIX string ("JST-9"); it still reaches the job's environment.
				p.warn(n, "TZ=%s is not an IANA zone name: following entries are scheduled in local time (use CRON_TZ to set the schedule's zone)", value)
				p.tz = ""
			}
		}
	}
}

func (p *parser) timezone() string {
	if p.cronTZ != "" {
		return p.cronTZ
	}
	return p.tz
}

// token returns the next blank-separated token of s and the text after it.
func token(s string) (tok, rest string) {
	s = strings.TrimLeft(s, " \t")
	i := strings.IndexAny(s, " \t")
	if i < 0 {
		return s, ""
	}
	return s[:i], s[i:]
}

func countTokens(s string, max int) int {
	n := 0
	for n < max {
		var t string
		if t, s = token(s); t == "" {
			break
		}
		n++
	}
	return n
}

func (p *parser) entry(n int, raw, text string) {
	annotations := p.pending
	p.pending = nil

	e := Entry{Line: n, Raw: raw}
	if text[0] == '-' && len(text) > 1 && strings.IndexByte("0123456789*@?", text[1]) >= 0 {
		e.NoLog = true
		text = text[1:]
	}
	first, _ := token(text)
	if strings.IndexByte("0123456789*@?", first[0]) < 0 {
		p.errorf(n, "not a job or environment line")
		return
	}

	var rest string
	if first[0] == '@' {
		e.Schedule, rest = token(text)
		if _, err := cronexpr.Parse(e.Schedule); err != nil {
			if !errors.Is(err, cronexpr.ErrReboot) {
				p.errorf(n, "invalid schedule: %s", scheduleMessage(err))
				return
			}
			e.Reboot = true
		}
	} else {
		var toks [6]string
		var rests [7]string
		rests[0] = text
		count := 0
		for count < 6 {
			t, r := token(rests[count])
			if t == "" {
				break
			}
			toks[count] = t
			count++
			rests[count] = r
		}
		for i := 0; i < count && i < 5; i++ {
			if !cronCharset(toks[i]) {
				p.errorf(n, "not a job or environment line")
				return
			}
		}
		if count < 5 {
			p.errorf(n, "incomplete schedule: expected 5 time fields and a command, got %d field(s)", count)
			return
		}
		need := 1 // tokens that must follow the schedule
		if p.f.Kind == System {
			need = 2
		}
		_, err5 := cronexpr.Parse(strings.Join(toks[:5], " "), cronexpr.WithLocation(time.UTC))
		use6 := false
		if count == 6 && countTokens(rests[6], need) == need {
			if _, err6 := cronexpr.Parse(strings.Join(toks[:6], " "), cronexpr.WithLocation(time.UTC)); err6 == nil {
				use6 = true
			}
		}
		switch {
		case use6:
			e.Seconds = true
			e.Schedule = strings.Join(toks[:6], " ")
			rest = rests[6]
			p.warn(n, "6-field schedule (leading seconds): Tick runs it with seconds, classic cron would treat %q as part of the command", toks[5])
		case err5 != nil:
			for i, t := range toks[:5] {
				if t[0] == '/' || strings.HasPrefix(t, "./") || strings.HasPrefix(t, "~/") {
					p.errorf(n, "incomplete schedule: field %d %q looks like the start of the command (expected 5 time fields)", i+1, t)
					return
				}
			}
			p.errorf(n, "invalid schedule: %s", scheduleMessage(err5))
			return
		default:
			e.Schedule = strings.Join(toks[:5], " ")
			rest = rests[5]
		}
	}

	if p.f.Kind == System {
		e.User, rest = token(rest)
		if e.User == "" {
			p.errorf(n, "missing user and command (system crontab lines need a user column)")
			return
		}
		if strings.ContainsAny(e.User, "*/,?=") {
			p.errorf(n, "invalid user %q in the user column", e.User)
			return
		}
	}
	cmd := strings.TrimLeft(rest, " \t")
	if cmd == "" {
		if p.f.Kind == System {
			p.errorf(n, "missing command after user %q", e.User)
		} else {
			p.errorf(n, "missing command")
		}
		return
	}
	var hasStdin bool
	e.Command, e.Stdin, hasStdin = splitPercent(cmd)
	if strings.TrimSpace(e.Command) == "" {
		p.errorf(n, "missing command: the command starts with an unescaped %% (cron reads the rest as stdin)")
		return
	}
	if hasStdin {
		p.warn(n, "unescaped %% in command: cron ends the command there and sends the rest as stdin (write \\%% for a literal %%)")
	}
	if p.f.Kind == User {
		if w, _ := token(cmd); w == "root" {
			p.warn(n, "command starts with \"root\": is this a system crontab line (user column)? Use --system for /etc/crontab-style files")
		}
	}
	e.Timezone = p.timezone()
	e.Env = maps.Clone(p.env)
	e.Annotations = annotations
	p.f.Entries = append(p.f.Entries, e)
}

// cronCharset reports whether tok uses only characters that can appear in a cron
// time field, or looks like a command path (diagnosed separately).
func cronCharset(tok string) bool {
	if tok[0] == '/' || strings.HasPrefix(tok, "./") || strings.HasPrefix(tok, "~/") {
		return true
	}
	for i := 0; i < len(tok); i++ {
		c := tok[i]
		if !('0' <= c && c <= '9' || 'a' <= c && c <= 'z' || 'A' <= c && c <= 'Z' || strings.IndexByte("*,/-?#~", c) >= 0) {
			return false
		}
	}
	return true
}

// scheduleMessage strips the package prefix from cronexpr errors.
func scheduleMessage(err error) string {
	return strings.TrimPrefix(err.Error(), "cronexpr: ")
}

// splitPercent applies cronie's % rules (do_command.c): the first unescaped % ends the
// command; in the remainder (stdin) unescaped % become newlines. "\%" is a literal %.
func splitPercent(s string) (cmd, stdin string, hasStdin bool) {
	var b strings.Builder
	escaped := false
	i := 0
	for ; i < len(s); i++ {
		ch := s[i]
		if escaped {
			escaped = false
			if ch == '%' {
				str := b.String()
				b.Reset()
				b.WriteString(str[:len(str)-1]) // replace the backslash
			}
			b.WriteByte(ch)
			continue
		}
		if ch == '%' {
			hasStdin = true
			break
		}
		escaped = ch == '\\'
		b.WriteByte(ch)
	}
	cmd = b.String()
	if !hasStdin {
		return cmd, "", false
	}
	var in strings.Builder
	escaped = false
	for _, ch := range []byte(s[i+1:]) {
		if escaped {
			if ch != '%' {
				in.WriteByte('\\')
			}
		} else if ch == '%' {
			ch = '\n'
		}
		escaped = ch == '\\'
		if !escaped {
			in.WriteByte(ch)
		}
	}
	if escaped {
		in.WriteByte('\\')
	}
	return cmd, in.String(), true
}

func (p *parser) annotation(n int, body string) {
	pairs, problems := parseAnnotation(body)
	for _, msg := range problems {
		p.warn(n, "tick annotation: %s", msg)
	}
	if len(pairs) == 0 {
		return
	}
	if p.pending == nil {
		p.pending = map[string]string{}
		p.pendingLine = n
	}
	for _, kv := range pairs {
		if _, dup := p.pending[kv[0]]; dup {
			p.warn(n, "tick annotation: duplicate key %q (last value wins)", kv[0])
		}
		if !KnownAnnotationKeys[kv[0]] {
			p.warn(n, "tick annotation: unknown key %q (kept)", kv[0])
		}
		p.pending[kv[0]] = kv[1]
	}
}

// parseAnnotation splits "k=v k2="v 2" k3='v3'" into pairs. Keys run up to the first
// "=" (so "expect.stdout~=OK" has key "expect.stdout~").
func parseAnnotation(s string) (pairs [][2]string, problems []string) {
	i := 0
	for {
		for i < len(s) && (s[i] == ' ' || s[i] == '\t') {
			i++
		}
		if i >= len(s) {
			return
		}
		start := i
		for i < len(s) && s[i] != '=' && s[i] != ' ' && s[i] != '\t' {
			i++
		}
		key := s[start:i]
		if i >= len(s) || s[i] != '=' {
			problems = append(problems, fmt.Sprintf("expected key=value, got %q (ignored)", key))
			continue
		}
		if key == "" {
			problems = append(problems, "missing key before \"=\"")
		}
		i++ // '='
		var val strings.Builder
		if i < len(s) && (s[i] == '"' || s[i] == '\'') {
			q := s[i]
			i++
			closed := false
			for i < len(s) {
				c := s[i]
				if c == q {
					closed = true
					i++
					break
				}
				if q == '"' && c == '\\' && i+1 < len(s) && (s[i+1] == '"' || s[i+1] == '\\') {
					c = s[i+1]
					i++
				}
				val.WriteByte(c)
				i++
			}
			if !closed {
				problems = append(problems, fmt.Sprintf("unterminated quote in value of %q", key))
			}
		} else {
			for i < len(s) && s[i] != ' ' && s[i] != '\t' {
				val.WriteByte(s[i])
				i++
			}
		}
		if key != "" {
			pairs = append(pairs, [2]string{key, val.String()})
		}
	}
}
