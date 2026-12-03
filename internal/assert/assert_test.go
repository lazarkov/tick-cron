package assert

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"tick/api"
)

func writeFile(t *testing.T, path string, size int, mtime time.Time) {
	t.Helper()
	if err := os.WriteFile(path, make([]byte, size), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Chtimes(path, mtime, mtime); err != nil {
		t.Fatal(err)
	}
}

func TestApply(t *testing.T) {
	dir := t.TempDir()
	now := time.Date(2026, 12, 3, 3, 0, 0, 0, time.UTC)
	writeFile(t, filepath.Join(dir, "db-old.sql.gz"), 5_000_000, now.Add(-48*time.Hour))
	writeFile(t, filepath.Join(dir, "db-new.sql.gz"), 0, now.Add(-time.Hour)) // exit-0 but empty
	writeFile(t, filepath.Join(dir, "good.tar"), 2_000_000, now.Add(-time.Hour))
	glob := filepath.Join(dir, "db-*.sql.gz")

	ok := api.Run{Status: api.RunSucceeded, StdoutTail: "dump done: OK\n"}
	exit1 := api.Run{Status: api.RunFailed, ExitCode: 1, Reason: "exit status 1"}

	tests := []struct {
		name       string
		run        api.Run
		expect     map[string]string
		wantStatus api.RunStatus
		wantReason string // substring
		wantN      int
	}{
		{"no assertions", ok, nil, api.RunSucceeded, "", 0},
		{"empty backup fails minsize", ok, map[string]string{"expect.file": glob, "expect.minsize": "1MB"}, api.RunFailed, "expect.minsize", 2},
		{"newest is fresh", ok, map[string]string{"expect.file": glob, "expect.newer": "25h"}, api.RunSucceeded, "", 2},
		{"good file all ok", ok, map[string]string{"expect.file": filepath.Join(dir, "*.tar"), "expect.newer": "2h", "expect.minsize": "1MiB"}, api.RunSucceeded, "", 3},
		{"stale file", ok, map[string]string{"expect.file": filepath.Join(dir, "db-old*"), "expect.newer": "1d"}, api.RunFailed, "expect.newer", 2},
		{"missing file", ok, map[string]string{"expect.file": filepath.Join(dir, "nope-*"), "expect.minsize": "1"}, api.RunFailed, "no file matches", 2},
		{"stdout match quoted", ok, map[string]string{"expect.stdout~": `"OK"`}, api.RunSucceeded, "", 1},
		{"stdout key with =", ok, map[string]string{"expect.stdout~=": `done: (OK|WARN)`}, api.RunSucceeded, "", 1},
		{"stdout mismatch", ok, map[string]string{"expect.stdout~": "SUCCESS"}, api.RunFailed, "does not match", 1},
		{"bad regex", ok, map[string]string{"expect.stdout~": "("}, api.RunFailed, "bad regex", 1},
		{"expect.exit makes 1 ok", exit1, map[string]string{"expect.exit": "0,1"}, api.RunSucceeded, "", 1},
		{"expect.exit mismatch on 0", ok, map[string]string{"expect.exit": "3"}, api.RunFailed, "expected 3", 1},
		{"exit failure keeps reason", exit1, map[string]string{"expect.stdout~": "x"}, api.RunFailed, "exit status 1; assertion failed", 1},
		{"newer without file", ok, map[string]string{"expect.newer": "1h"}, api.RunFailed, "needs expect.file", 1},
		{"timed out untouched", api.Run{Status: api.RunTimedOut, Reason: "timed out"}, map[string]string{"expect.exit": "0"}, api.RunTimedOut, "timed out", 0},
		{"start failure untouched", api.Run{Status: api.RunFailed, Reason: "start: no such file"}, map[string]string{"expect.exit": "0"}, api.RunFailed, "start:", 0},
		{"unknown key ignored", ok, map[string]string{"expect.colour": "blue", "name": "x"}, api.RunSucceeded, "", 0},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			r := tc.run
			Apply(&r, tc.expect, now)
			if r.Status != tc.wantStatus {
				t.Errorf("status = %s, want %s (reason %q)", r.Status, tc.wantStatus, r.Reason)
			}
			if !strings.Contains(r.Reason, tc.wantReason) {
				t.Errorf("reason = %q, want substring %q", r.Reason, tc.wantReason)
			}
			if tc.wantReason == "" && r.Reason != "" {
				t.Errorf("unexpected reason %q", r.Reason)
			}
			if len(r.Assertions) != tc.wantN {
				t.Errorf("got %d assertion results, want %d: %+v", len(r.Assertions), tc.wantN, r.Assertions)
			}
		})
	}
}

func TestEvaluatePicksNewestMatch(t *testing.T) {
	dir := t.TempDir()
	now := time.Now()
	writeFile(t, filepath.Join(dir, "a.log"), 10, now.Add(-3*time.Hour))
	writeFile(t, filepath.Join(dir, "b.log"), 20, now.Add(-time.Minute))
	res := Evaluate(map[string]string{"expect.file": filepath.Join(dir, "*.log")}, api.Run{}, now)
	if len(res) != 1 || !res[0].OK || !strings.Contains(res[0].Detail, "b.log") {
		t.Fatalf("got %+v", res)
	}
}

func TestParseSize(t *testing.T) {
	tests := map[string]int64{
		"100": 100, "1B": 1, "1k": 1024, "1KB": 1000, "1KiB": 1024, "1MB": 1_000_000,
		"1M": 1 << 20, "2mib": 2 << 20, "1.5GB": 1_500_000_000, "1 MB": 1_000_000,
	}
	for in, want := range tests {
		got, err := ParseSize(in)
		if err != nil || got != want {
			t.Errorf("ParseSize(%q) = %d, %v; want %d", in, got, err, want)
		}
	}
	for _, bad := range []string{"", "MB", "1XB", "-1"} {
		if _, err := ParseSize(bad); err == nil {
			t.Errorf("ParseSize(%q) succeeded, want error", bad)
		}
	}
}

func TestParseDuration(t *testing.T) {
	tests := map[string]time.Duration{
		"25h": 25 * time.Hour, "90m": 90 * time.Minute, "2d": 48 * time.Hour, "1d12h": 36 * time.Hour, "30s": 30 * time.Second,
	}
	for in, want := range tests {
		got, err := ParseDuration(in)
		if err != nil || got != want {
			t.Errorf("ParseDuration(%q) = %v, %v; want %v", in, got, err, want)
		}
	}
	for _, bad := range []string{"", "d", "xd", "5x", "-1h"} {
		if _, err := ParseDuration(bad); err == nil {
			t.Errorf("ParseDuration(%q) succeeded, want error", bad)
		}
	}
}

func TestValidate(t *testing.T) {
	w := Validate(map[string]string{
		"expect.newer":   "soon",
		"expect.minsize": "1MB",
		"expect.colour":  "x",
		"expect.stdout~": "ok",
	})
	joined := strings.Join(w, "\n")
	for _, want := range []string{"unknown assertion", "expect.newer=\"soon\"", "needs expect.file"} {
		if !strings.Contains(joined, want) {
			t.Errorf("warnings %q missing %q", joined, want)
		}
	}
	if w := Validate(map[string]string{"expect.file": "/x/*", "expect.minsize": "1MB"}); len(w) != 0 {
		t.Errorf("unexpected warnings %v", w)
	}
}

func FuzzParseSize(f *testing.F) {
	for _, s := range []string{"1MB", "10k", "", "1.5GiB", "...", "9999999999999999999999TB"} {
		f.Add(s)
	}
	f.Fuzz(func(t *testing.T, s string) {
		_, _ = ParseSize(s)
		_, _ = ParseDuration(s)
	})
}
