// Package crontab parses crontab files (user and system formats) with cronie-compatible semantics,
// including environment lines, CRON_TZ, the % convention, and "# tick:" annotations.
package crontab

import (
	"errors"
	"io"
)

// Kind selects user vs system crontab format (system crontabs have a user column).
type Kind int

const (
	User   Kind = iota // crontab -e files: no user column
	System             // /etc/crontab, /etc/cron.d/*: user column after the schedule
)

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
}

// Severity of a diagnostic.
type Severity int

const (
	Warning Severity = iota
	Error
)

// Diagnostic is a parse warning or error tied to a line.
type Diagnostic struct {
	Line     int
	Severity Severity
	Message  string
}

// File is a parsed crontab.
type File struct {
	Path    string
	Kind    Kind
	Env     map[string]string // env lines in file order, last value wins
	Entries []Entry
}

// Parse reads a crontab. It returns diagnostics for problems it could recover from;
// err is non-nil only for I/O failures.
func Parse(r io.Reader, path string, kind Kind) (*File, []Diagnostic, error) {
	return nil, nil, errors.New("crontab: not implemented")
}
