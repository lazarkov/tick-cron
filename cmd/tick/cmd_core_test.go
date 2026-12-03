package main

import (
	"bytes"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func fixture(name string) string { return filepath.Join("..", "..", "testdata", "crontab", name) }

func TestValidate(t *testing.T) {
	cases := []struct {
		name     string
		args     []string
		stdin    string
		exit     int
		stdout   []string // substrings, in order
		noStdout bool
	}{
		{"clean user file", []string{fixture("system.crontab"), "--system"}, "", 0, nil, true},
		{"warnings only", []string{fixture("user.crontab")}, "", 0, []string{"user.crontab:17: warning: unescaped %"}, false},
		{"errors exit 1", []string{fixture("invalid.crontab")}, "", 1, []string{
			"invalid.crontab:2: error: invalid schedule: minute field",
			"invalid.crontab:5: error: not a job or environment line",
			"invalid.crontab:10: warning: tick annotation: unknown key \"retires\"",
		}, false},
		{"missing newline", []string{"-q", fixture("no-newline.crontab")}, "", 0, []string{"no-newline.crontab:2: warning: missing newline"}, false},
		{"stdin", nil, "0 0 * * * root /x\n", 0, []string{"<stdin>:1: warning: command starts with \"root\""}, false},
		{"stdin system", []string{"--system", "-"}, "0 0 * * * root /x\n", 0, nil, true},
		{"missing file", []string{"/nonexistent/crontab"}, "", 1, nil, true},
		{"conflicting flags", []string{"--system", "--user"}, "", 2, nil, true},
		{"bad flag", []string{"--nope"}, "", 2, nil, true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var out, errOut bytes.Buffer
			exit := runValidate(tc.args, strings.NewReader(tc.stdin), &out, &errOut)
			if exit != tc.exit {
				t.Errorf("exit = %d, want %d\nstdout:\n%s\nstderr:\n%s", exit, tc.exit, out.String(), errOut.String())
			}
			if tc.noStdout && out.Len() != 0 {
				t.Errorf("unexpected stdout:\n%s", out.String())
			}
			rest := out.String()
			for _, want := range tc.stdout {
				i := strings.Index(rest, want)
				if i < 0 {
					t.Errorf("stdout missing %q (in order); got:\n%s", want, out.String())
					break
				}
				rest = rest[i+len(want):]
			}
		})
	}
}

func TestNextCommand(t *testing.T) {
	fixed := func() time.Time { return time.Date(2026, 12, 3, 10, 0, 0, 0, time.UTC) }
	cases := []struct {
		name string
		args []string
		exit int
		want string // exact stdout, or substring when contains is set
		sub  bool
	}{
		{"expression", []string{"-n", "3", "--tz", "UTC", "*/15 * * * *"}, 0,
			"2026-12-03 10:15:00 +00:00 UTC Thu\n2026-12-03 10:30:00 +00:00 UTC Thu\n2026-12-03 10:45:00 +00:00 UTC Thu\n", false},
		{"split args and flags after", []string{"0", "2", "*", "*", "*", "--tz", "Europe/Berlin", "--n", "2"}, 0,
			"2026-12-04 02:00:00 +01:00 CET Fri\n2026-12-05 02:00:00 +01:00 CET Sat\n", false},
		{"DST from flag", []string{"--from", "2026-03-07T12:00:00-05:00", "--tz", "America/New_York", "-n", "2", "30 2 * * *"}, 0,
			"2026-03-08 03:00:00 -04:00 EDT Sun\n2026-03-09 02:30:00 -04:00 EDT Mon\n", false},
		{"never", []string{"--tz", "UTC", "0 0 30 2 *"}, 0, "never (no matching time within 10 years)\n", false},
		{"reboot", []string{"@reboot"}, 0, "@reboot: runs once", true},
		{"invalid", []string{"61 * * * *"}, 1, "", false},
		{"no args", nil, 2, "", false},
		{"bad tz", []string{"--tz", "Nope/Zone", "* * * * *"}, 2, "", false},
		{"file", []string{"--tz", "UTC", "-n", "1", fixture("user.crontab")}, 0,
			"user.crontab:16: 30 8 * * mon-fri", true},
		{"file default count", []string{"--tz", "UTC", fixture("no-newline.crontab")}, 0,
			"  2026-12-03 11:00:00 +00:00 UTC Thu\n  2026-12-03 12:00:00 +00:00 UTC Thu\n  2026-12-03 13:00:00 +00:00 UTC Thu\n  2026-12-03 14:00:00 +00:00 UTC Thu\n  2026-12-03 15:00:00 +00:00 UTC Thu\n\n", true},
		{"file with errors exits 1", []string{fixture("invalid.crontab")}, 1, "/bin/ok-but-annotated", true},
		{"system file", []string{"--system", "--tz", "UTC", "-n", "1", fixture("system.crontab")}, 0, "system.crontab:6: 17 * * * * root cd /", true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var out, errOut bytes.Buffer
			exit := runNext(tc.args, &out, &errOut, fixed)
			if exit != tc.exit {
				t.Errorf("exit = %d, want %d\nstdout:\n%s\nstderr:\n%s", exit, tc.exit, out.String(), errOut.String())
			}
			got := out.String()
			if tc.sub {
				if !strings.Contains(got, tc.want) {
					t.Errorf("stdout missing %q; got:\n%s", tc.want, got)
				}
			} else if got != tc.want {
				t.Errorf("stdout = %q, want %q (stderr %q)", got, tc.want, errOut.String())
			}
		})
	}
}
