// Package shadow is Tick's zero-edit mode: it reads the CRON lines that cron already writes to
// syslog or the journal, turns them into observed runs, matches them to crontab entries, and
// finds fire times that never ran, without executing anything or touching the crontab.
//
// Recognized log formats:
//   - Debian/Ubuntu (vixie cron):  "Dec  3 02:00:01 web1 CRON[1234]: (root) CMD (/usr/local/bin/backup.sh)"
//   - RHEL/Fedora (cronie):        "Dec  3 02:00:01 web1 CROND[1234]: (root) CMD (/usr/local/bin/backup.sh)"
//   - old Debian:                  "... /USR/SBIN/CRON[1234]: (root) CMD (...)"
//   - rsyslog high precision:      "2026-12-03T02:00:01.123456+00:00 web1 CRON[1234]: ..."
//   - journalctl -o short-iso:     "2026-12-03T02:00:01+0000 web1 CRON[1234]: ..."
//   - journalctl (short):          "Dec 03 02:00:01 web1 CRON[1234]: ..."
//   - busybox crond:               "... crond[99]: USER root pid 1234 cmd /usr/bin/foo"
//
// Besides CMD lines, the parser uses what cron logs about the same child PID: Debian's
// "(CRON) error (grandchild #N failed with exit status S)" gives the exit status,
// "pam_unix(cron:session): session closed" and cronie's "CMDEND" give the end time, and
// "(CRON) info (No MTA installed, discarding output)" notes that output was lost.
package shadow

import (
	"bufio"
	"io"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"time"
)

// Observed is one job execution seen in the log.
type Observed struct {
	Time      time.Time // when cron started it (the CMD line)
	Ended     time.Time // zero if the log does not say
	Host      string
	PID       int // cron child PID
	User      string
	Command   string
	ExitCode  int
	ExitKnown bool // a log line reported the exit status (only failures are logged by Debian cron)
	Notes     []string
}

// Failed reports whether the log showed a non-zero exit status.
func (o Observed) Failed() bool { return o.ExitKnown && o.ExitCode != 0 }

// Parser turns log lines into observed runs. Feed it lines in log order.
type Parser struct {
	// Ref is "now" for year inference on timestamps without a year (default time.Now()).
	Ref time.Time
	// Loc is the time zone of timestamps without an offset (default time.Local).
	Loc *time.Location

	out  []*Observed
	open map[pidKey]*Observed
}

type pidKey struct {
	host string
	pid  int
}

var (
	procRe  = regexp.MustCompile(`^(\S+)\[(\d+)\]:\s?(.*)$`)
	msgRe   = regexp.MustCompile(`^\(([^)]*)\) (\S+) \((.*)\)\s*$`)
	exitRe  = regexp.MustCompile(`failed with exit status (\d+)`)
	bboxRe  = regexp.MustCompile(`^USER (\S+) pid +(\d+) cmd (.*)$`)
	pamEnd  = regexp.MustCompile(`^pam_unix\(cron[d]?:session\): session closed`)
	syslogT = regexp.MustCompile(`^[A-Z][a-z]{2} [ 0-3]\d \d\d:\d\d:\d\d `)
)

func (p *Parser) ref() time.Time {
	if p.Ref.IsZero() {
		return time.Now()
	}
	return p.Ref
}

func (p *Parser) loc() *time.Location {
	if p.Loc == nil {
		return time.Local
	}
	return p.Loc
}

// Feed parses one log line; lines that are not from cron are ignored. It never panics.
func (p *Parser) Feed(line string) {
	line = strings.TrimRight(line, "\r\n")
	ts, rest, ok := p.timestamp(line)
	if !ok {
		return
	}
	host, rest, ok := strings.Cut(rest, " ")
	if !ok {
		return
	}
	m := procRe.FindStringSubmatch(rest)
	if m == nil {
		return
	}
	proc := strings.ToLower(filepath.Base(m[1]))
	if proc != "cron" && proc != "crond" {
		return
	}
	pid, _ := strconv.Atoi(m[2])
	msg := strings.TrimSpace(m[3])
	key := pidKey{host, pid}
	if p.open == nil {
		p.open = map[pidKey]*Observed{}
	}

	if bm := bboxRe.FindStringSubmatch(msg); bm != nil { // busybox: the job's own PID is in the message
		jpid, _ := strconv.Atoi(bm[2])
		p.add(&Observed{Time: ts, Host: host, PID: jpid, User: bm[1], Command: unescape(bm[3])}, pidKey{})
		return
	}
	if pamEnd.MatchString(msg) {
		if o := p.open[key]; o != nil {
			o.Ended = ts
			delete(p.open, key)
		}
		return
	}
	mm := msgRe.FindStringSubmatch(msg)
	if mm == nil {
		return
	}
	user, kind, body := mm[1], mm[2], mm[3]
	switch kind {
	case "CMD":
		p.add(&Observed{Time: ts, Host: host, PID: pid, User: user, Command: unescape(body)}, key)
	case "CMDEND":
		if o := p.open[key]; o != nil {
			o.Ended = ts
			delete(p.open, key)
		}
	case "error":
		if o := p.open[key]; o != nil {
			if em := exitRe.FindStringSubmatch(body); em != nil {
				o.ExitCode, _ = strconv.Atoi(em[1])
				o.ExitKnown = true
			} else {
				o.Notes = append(o.Notes, "cron error: "+body)
			}
		}
	case "info":
		if o := p.open[key]; o != nil && strings.Contains(body, "discarding output") {
			o.Notes = append(o.Notes, "output discarded (no MTA installed)")
		}
	case "MAIL":
		if o := p.open[key]; o != nil && strings.Contains(body, "status") {
			o.Notes = append(o.Notes, "mailing output failed: "+body)
		}
	}
}

func (p *Parser) add(o *Observed, key pidKey) {
	p.out = append(p.out, o)
	if key != (pidKey{}) {
		p.open[key] = o
	}
}

// Observed returns every run seen so far, in log order.
func (p *Parser) Observed() []Observed {
	out := make([]Observed, len(p.out))
	for i, o := range p.out {
		out[i] = *o
	}
	return out
}

// ParseLog reads a whole log and returns the observed runs.
func ParseLog(r io.Reader, ref time.Time, loc *time.Location) ([]Observed, error) {
	p := &Parser{Ref: ref, Loc: loc}
	sc := bufio.NewScanner(r)
	sc.Buffer(make([]byte, 64*1024), 1024*1024)
	for sc.Scan() {
		p.Feed(sc.Text())
	}
	return p.Observed(), sc.Err()
}

// timestamp parses the leading timestamp and returns the rest of the line.
func (p *Parser) timestamp(line string) (time.Time, string, bool) {
	if len(line) >= 16 && syslogT.MatchString(line) {
		stamp := []byte(line[:15])
		if stamp[4] == '0' { // journalctl pads the day with 0, syslog with a space
			stamp[4] = ' '
		}
		t, err := time.ParseInLocation("Jan _2 15:04:05", string(stamp), p.loc())
		if err != nil {
			return time.Time{}, "", false
		}
		ref := p.ref()
		mk := func(year int) time.Time {
			return time.Date(year, t.Month(), t.Day(), t.Hour(), t.Minute(), t.Second(), 0, p.loc())
		}
		year := ref.In(p.loc()).Year()
		if t = mk(year); t.After(ref.Add(24 * time.Hour)) { // December lines read in January
			t = mk(year - 1)
		}
		return t, strings.TrimLeft(line[16:], " "), true
	}
	field, rest, ok := strings.Cut(line, " ")
	if !ok || len(field) < 19 || field[4] != '-' || field[10] != 'T' {
		return time.Time{}, "", false
	}
	for _, layout := range []string{time.RFC3339Nano, "2006-01-02T15:04:05.999999999-0700", "2006-01-02T15:04:05"} {
		if t, err := time.ParseInLocation(layout, field, p.loc()); err == nil {
			return t, strings.TrimLeft(rest, " "), true
		}
	}
	return time.Time{}, "", false
}

// unescape undoes rsyslog's #NNN octal escaping of control characters.
func unescape(s string) string {
	if !strings.Contains(s, "#0") {
		return s
	}
	var b strings.Builder
	for i := 0; i < len(s); i++ {
		if s[i] == '#' && i+3 < len(s) && isOctal(s[i+1]) && isOctal(s[i+2]) && isOctal(s[i+3]) {
			n, _ := strconv.ParseUint(s[i+1:i+4], 8, 8)
			b.WriteByte(byte(n))
			i += 3
			continue
		}
		b.WriteByte(s[i])
	}
	return b.String()
}

func isOctal(c byte) bool { return c >= '0' && c <= '7' }
