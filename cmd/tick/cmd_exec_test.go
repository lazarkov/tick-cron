//go:build unix

package main

import (
	"flag"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"tick/api"
	"tick/internal/crontab"
	"tick/internal/journal"
)

func TestParseFlags(t *testing.T) {
	fs := flag.NewFlagSet("x", flag.ContinueOnError)
	failed := fs.Bool("failed", false, "")
	since := fs.String("since", "", "")
	pos, err := parseFlags(fs, []string{"backup", "--failed", "--since", "24h", "--", "ls", "-la"})
	if err != nil || !*failed || *since != "24h" || strings.Join(pos, " ") != "backup ls -la" {
		t.Fatalf("pos=%v failed=%v since=%q err=%v", pos, *failed, *since, err)
	}
}

func TestShellCommand(t *testing.T) {
	tests := map[string][]string{
		"echo hi | tr a-z A-Z":          {"echo hi | tr a-z A-Z"},
		"ls -la /tmp":                   {"ls", "-la", "/tmp"},
		`sh -c 'echo "$1"' x 'it'\''s'`: {"sh", "-c", `echo "$1"`, "x", "it's"},
		"printf '' done":                {"printf", "", "done"},
	}
	for want, in := range tests {
		if got := shellCommand(in); got != want {
			t.Errorf("shellCommand(%q) = %q, want %q", in, got, want)
		}
	}
}

func TestParseSince(t *testing.T) {
	now := time.Date(2026, 12, 3, 12, 0, 0, 0, time.Local)
	if got, _ := parseSince("2d", now); !got.Equal(now.Add(-48 * time.Hour)) {
		t.Error(got)
	}
	if got, _ := parseSince("2026-12-01", now); got.Day() != 1 {
		t.Error(got)
	}
	if _, err := parseSince("yesterday", now); err == nil {
		t.Error("accepted junk")
	}
}

func TestDirSources(t *testing.T) {
	dir := t.TempDir()
	for _, n := range []string{"alice", ".hidden", "bob~", "x.dpkg-old", "carol"} {
		os.WriteFile(filepath.Join(dir, n), nil, 0o600)
	}
	os.Mkdir(filepath.Join(dir, "sub"), 0o700)
	var names []string
	for _, s := range dirSources(dir, crontab.User) {
		names = append(names, s.owner)
	}
	if strings.Join(names, ",") != "alice,carol" {
		t.Fatalf("got %v", names)
	}
}

func TestLoadJobsReportsUnreadable(t *testing.T) {
	_, warns, err := loadJobs([]source{{path: filepath.Join(t.TempDir(), "missing"), kind: crontab.User}})
	if err == nil || len(warns) != 1 {
		t.Fatalf("err=%v warns=%v", err, warns)
	}
}

func TestExecEndToEnd(t *testing.T) {
	dir := t.TempDir()
	jpath := filepath.Join(dir, "j.db")
	t.Setenv(journal.EnvPath, jpath)
	out := filepath.Join(dir, "out")
	code := cmdExec([]string{"--job", "e2e", "--quiet", "--retries", "1", "--backoff", "1ms", "--", "sh", "-c", "echo run >> " + out + "; exit 4"})
	if code != 4 {
		t.Fatalf("exit code %d, want 4", code)
	}
	code = cmdExec([]string{"--job", "e2e-timeout", "--quiet", "--timeout", "100ms", "--", "sleep 5"})
	if code != 124 {
		t.Fatalf("timeout exit code %d, want 124", code)
	}
	store, err := journal.Open(jpath)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	runs, _ := store.Runs(journal.Query{JobID: "e2e"})
	if len(runs) != 2 || runs[0].Attempt != 2 || runs[1].Attempt != 1 || runs[0].Status != api.RunFailed || runs[0].Host == "" {
		t.Fatalf("runs = %+v", runs)
	}
	if b, _ := os.ReadFile(out); string(b) != "run\nrun\n" {
		t.Fatalf("command ran %q", b)
	}
	if code := cmdLogs([]string{"e2e", "--failed", "--journal", jpath}); code != 0 {
		t.Fatalf("logs exit %d", code)
	}
	if code := cmdStatus([]string{"--journal-only", "--journal", jpath}); code != 0 {
		t.Fatalf("status exit %d", code)
	}
}

func TestExecExitCode(t *testing.T) {
	cases := []struct {
		r    api.Run
		want int
	}{
		{api.Run{Status: api.RunSucceeded}, 0},
		{api.Run{Status: api.RunSkipped}, 0},
		{api.Run{Status: api.RunTimedOut, ExitCode: 143}, 124},
		{api.Run{Status: api.RunFailed, ExitCode: 0, Reason: "assertion failed"}, 1},
		{api.Run{Status: api.RunFailed, ExitCode: -1}, 1},
		{api.Run{Status: api.RunFailed, ExitCode: 7}, 7},
	}
	for _, c := range cases {
		if got := execExitCode(c.r); got != c.want {
			t.Errorf("%+v → %d, want %d", c.r, got, c.want)
		}
	}
}

// TestLoadJobsWithRealParser is the crontab → job integration check. It skips while
// internal/crontab and internal/cronexpr are stubs and runs once feat/core is merged.
func TestLoadJobsWithRealParser(t *testing.T) {
	path := filepath.Join(t.TempDir(), "crontab")
	os.WriteFile(path, []byte(`SHELL=/bin/bash
PATH=/usr/local/bin:/usr/bin:/bin
# tick: name=nightly-db retries=3 backoff=30s timeout=2h catchup=true
# tick: expect.file=/backups/db-*.sql.gz expect.newer=25h expect.minsize=1MB
0 2 * * * /usr/local/bin/backup.sh
*/5 * * * * echo hi
@reboot /opt/start.sh
`), 0o600)
	loaded, warns, err := loadJobs([]source{{path: path, kind: crontab.User}})
	if err != nil {
		if len(warns) > 0 && strings.Contains(warns[0], "not implemented") {
			t.Skip("crontab parser not merged yet")
		}
		t.Fatal(err, warns)
	}
	if len(loaded) != 3 {
		t.Fatalf("loaded %d jobs (%v)", len(loaded), warns)
	}
	byID := map[string]loadedJob{}
	for _, lj := range loaded {
		if lj.Err != nil && strings.Contains(lj.Err.Error(), "not implemented") {
			t.Skip("cronexpr not merged yet")
		}
		byID[lj.ID] = lj
	}
	db, ok := byID["nightly-db"]
	if !ok || db.Err != nil || db.Schedule == nil || db.Opts.Retries != 3 || !db.Opts.CatchUp || len(db.Opts.Expect) != 3 {
		t.Fatalf("nightly-db = %+v", db)
	}
	if next := db.Schedule.Next(time.Date(2026, 12, 3, 12, 0, 0, 0, time.Local)); next.Hour() != 2 || next.Day() != 4 {
		t.Errorf("next = %v", next)
	}
	jobs := schedulerJobs(loaded, t.TempDir(), t.Logf)
	if len(jobs) != 3 {
		t.Fatalf("scheduler jobs = %d", len(jobs))
	}
	for _, j := range jobs {
		if j.Spec.Env["PATH"] != "/usr/local/bin:/usr/bin:/bin" || j.Spec.Env["SHELL"] != "/bin/bash" || !j.Spec.Lock {
			t.Errorf("%s spec env/lock wrong: %+v", j.ID, j.Spec)
		}
		if j.ID == "nightly-db" && (j.Spec.Timeout != 2*time.Hour || !j.CatchUp) {
			t.Errorf("nightly-db spec: %+v", j.Spec)
		}
		if strings.HasPrefix(j.ID, "start.sh-") && !j.Reboot {
			t.Errorf("@reboot not detected: %+v", j)
		}
		if strings.HasPrefix(j.ID, "echo-") && j.Schedule == nil {
			t.Errorf("echo job has no schedule")
		}
	}
}
