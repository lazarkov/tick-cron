//go:build unix

package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"tick/api"
	"tick/internal/crontab"
	"tick/internal/journal"
	"tick/internal/scheduler"
)

// stopped makes commands see an already-canceled signal context, so "tick run" starts,
// loads, and shuts down at once.
func stopped(t *testing.T) {
	old := signalContext
	t.Cleanup(func() { signalContext = old })
	signalContext = func() (context.Context, context.CancelFunc) {
		ctx, cancel := context.WithCancel(context.Background())
		cancel()
		return ctx, cancel
	}
}

func TestCmdRunStartsAndStops(t *testing.T) {
	dir := t.TempDir()
	cp := newMemTickd(t)
	cp.env(t, dir)
	stopped(t)
	tab := filepath.Join(dir, "crontab")
	os.WriteFile(tab, []byte("CRON_TZ=UTC\n# tick: name=nightly late=30m\n0 2 * * * /bin/true\n@reboot /bin/true\n"), 0o600)
	if code := cmdRun([]string{"--crontab", tab, "--lock-dir", filepath.Join(dir, "locks")}); code != 0 {
		t.Fatalf("exit %d", code)
	}
	// The inventory queued at load is pushed by the shutdown flush.
	rec, ok, _ := cp.store.Job("web1:nightly")
	if !ok || rec.Spec.Timezone != "UTC" || rec.Spec.Annotations["late"] != "30m" {
		t.Fatalf("inventory: %+v ok=%v", rec, ok)
	}
	jobs, _ := cp.store.Jobs()
	if len(jobs) != 2 {
		t.Fatalf("jobs = %+v", jobs)
	}
}

func TestCmdRunErrors(t *testing.T) {
	dir := t.TempDir()
	stopped(t)
	t.Setenv(EnvToken, "")
	t.Setenv(EnvTokenFile, "")
	cases := []struct {
		args []string
		code int
	}{
		{[]string{"--nope"}, 2},
		{[]string{"--server", "http://x"}, 1},                                     // no token
		{[]string{"--server", "ftp://x", "--token", "t", "--spool", dir}, 1},      // bad URL
		{[]string{"--journal", filepath.Join(dir, "no", "such", "\x00", "j")}, 1}, // journal cannot open
	}
	for _, tc := range cases {
		if code := cmdRun(tc.args); code != tc.code {
			t.Errorf("%q: exit %d, want %d", tc.args, code, tc.code)
		}
	}
}

func TestDaemonWithoutServer(t *testing.T) {
	dir := t.TempDir()
	tab := filepath.Join(dir, "crontab")
	os.WriteFile(tab, []byte("CRON_TZ=UTC\n# tick: name=tock\n*/5 * * * * echo tock\n"), 0o600)
	clock := newFakeClock(time.Date(2026, 3, 2, 10, 3, 0, 0, time.UTC))
	logs := make(chan string, 100)
	hup := make(chan os.Signal, 1)
	d := &daemon{
		srcs: []source{{path: tab, kind: crontab.User}}, journalPath: filepath.Join(dir, "j.db"),
		lockDir: filepath.Join(dir, "locks"), host: "h", clock: clock, hup: hup,
		logf:    func(f string, a ...any) { logs <- strings.TrimSpace(fmt.Sprintf(f, a...)) },
		started: make(chan *scheduler.Scheduler, 1),
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error)
	go func() { done <- d.run(ctx) }()
	<-d.started
	clock.waitSleeping(t)
	clock.drainSleeps()
	clock.Set(time.Date(2026, 3, 2, 10, 5, 0, 0, time.UTC))
	clock.waitSleeping(t)

	// SIGHUP reloads the edited crontab without a restart.
	os.WriteFile(tab, []byte("CRON_TZ=UTC\n# tick: name=tock\n*/5 * * * * echo tock\n# tick: name=tick\n0 * * * * echo tick\n"), 0o600)
	hup <- os.Interrupt
	waitLog(t, logs, "scheduler: reloaded 2 job(s)")

	cancel()
	if err := <-done; err != nil {
		t.Fatal(err)
	}
	store, err := journal.Open(d.journalPath)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	runs, _ := store.Runs(journal.Query{JobID: "tock"})
	if len(runs) != 1 || runs[0].Status != api.RunSucceeded || runs[0].Host != "h" || strings.TrimSpace(runs[0].StdoutTail) != "tock" {
		t.Fatalf("runs = %+v", runs)
	}
}

func waitLog(t *testing.T, logs <-chan string, want string) {
	t.Helper()
	deadline := time.After(10 * time.Second)
	for {
		select {
		case l := <-logs:
			if strings.Contains(l, want) {
				return
			}
		case <-deadline:
			t.Fatalf("no log line %q", want)
		}
	}
}

func TestDoctorCLI(t *testing.T) {
	dir := t.TempDir()
	tab := filepath.Join(dir, "crontab")
	os.WriteFile(tab, []byte("# tick: name=report\n0 1 * * * echo report\n"), 0o600)
	out := captureStdout(t, func() {
		if code := cmdDoctor([]string{"--static", "--current-env", "--crontab", tab, "--job", "report"}); code != 0 {
			t.Errorf("doctor --job exit %d", code)
		}
	})
	if !strings.Contains(out, "job report (") {
		t.Errorf("doctor output:\n%s", out)
	}
	captureStdout(t, func() {
		if code := cmdDoctor([]string{"--current-env", "--timeout", "10s", "echo", "hi"}); code != 0 {
			t.Errorf("doctor command exit %d", code)
		}
	})
	for _, tc := range []struct {
		args []string
		code int
	}{
		{nil, 2},
		{[]string{"--nope"}, 2},
		{[]string{"--static", "--crontab", tab, "--job", "missing"}, 1},
		{[]string{"--static", "--crontab", filepath.Join(dir, "none"), "--job", "x"}, 1},
	} {
		if code := cmdDoctor(tc.args); code != tc.code {
			t.Errorf("doctor %q: exit %d, want %d", tc.args, code, tc.code)
		}
	}
}

func TestLogsAndStatusCLI(t *testing.T) {
	dir := t.TempDir()
	jpath := filepath.Join(dir, "j.db")
	store, err := journal.Open(jpath)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	store.Put(api.Run{ID: "1", JobID: "backup", Host: "h", Started: now.Add(-time.Hour), Finished: now.Add(-time.Hour + time.Second),
		Status: api.RunFailed, ExitCode: 2, Attempt: 2, Reason: "exit status 2", StdoutTail: "line1\nline2\n", StderrTail: "oops",
		Assertions: []api.AssertionResult{{Key: "expect.file", OK: false, Detail: "no file"}, {Key: "expect.exit", OK: true}}})
	store.Put(api.Run{ID: "2", JobID: "backup", Host: "h", Started: now.Add(-time.Minute), Finished: now, Status: api.RunSucceeded, Attempt: 1})
	store.Close()

	out := captureStdout(t, func() {
		if code := cmdLogs([]string{"backup", "--journal", jpath, "--output"}); code != 0 {
			t.Errorf("exit %d", code)
		}
	})
	for _, want := range []string{"attempt 2", "FAIL expect.file: no file", "ok   expect.exit", "--- stdout", "    line2", "--- stderr"} {
		if !strings.Contains(out, want) {
			t.Errorf("logs output lacks %q:\n%s", want, out)
		}
	}
	out = captureStdout(t, func() { cmdLogs([]string{"--journal", jpath, "--json", "--failed"}) })
	var r api.Run
	if err := json.Unmarshal([]byte(strings.TrimSpace(out)), &r); err != nil || r.ID != "1" {
		t.Errorf("json output %q: %v", out, err)
	}
	out = captureStdout(t, func() { cmdLogs([]string{"nothing", "--journal", jpath}) })
	if !strings.Contains(out, "no runs match") {
		t.Errorf("empty logs: %q", out)
	}
	for _, args := range [][]string{
		{"a", "b", "--journal", jpath},
		{"--since", "later", "--journal", jpath},
		{"--journal", filepath.Join(dir, "missing.db")},
		{"--bogus"},
	} {
		if code := cmdLogs(args); code == 0 {
			t.Errorf("logs %q: exit 0", args)
		}
	}

	tab := filepath.Join(dir, "crontab")
	os.WriteFile(tab, []byte("# tick: name=backup\n0 2 * * * /b.sh\n@reboot /start.sh\n61 * * * * /bad\n"), 0o600)
	out = captureStdout(t, func() {
		if code := cmdStatus([]string{"--journal", jpath, "--crontab", tab}); code != 0 {
			t.Errorf("status exit %d", code)
		}
	})
	for _, want := range []string{"backup", "0 2 * * *", "@reboot", "succeeded"} {
		if !strings.Contains(out, want) {
			t.Errorf("status output lacks %q:\n%s", want, out)
		}
	}
	if code := cmdStatus([]string{"--bogus"}); code != 2 {
		t.Errorf("status bad flag: %d", code)
	}
}

func TestSources(t *testing.T) {
	srcs := sourcesFromFlags([]string{"/u"}, []string{"/s"})
	if len(srcs) != 2 || srcs[0].kind != crontab.User || srcs[1].kind != crontab.System {
		t.Fatalf("srcs = %+v", srcs)
	}
	def := defaultSources()
	if len(def) == 0 {
		t.Fatal("no default sources")
	}
	if os.Geteuid() != 0 && def[0].path != "crontab -l" {
		t.Errorf("non-root default = %+v", def)
	}
	// "crontab -l" never fails the load: no crontab is an empty one, a missing binary a warning.
	t.Setenv("PATH", t.TempDir())
	if _, err := (source{path: "crontab -l"}).read(); err == nil || !strings.Contains(err.Error(), "crontab -l") {
		t.Errorf("crontab -l without crontab binary: %v", err)
	}
}

func TestLoadJobsDetails(t *testing.T) {
	dir := t.TempDir()
	sys := filepath.Join(dir, "system")
	os.WriteFile(sys, []byte("CRON_TZ=Nowhere/Land\n0 1 * * * root /a.sh\nCRON_TZ=UTC\n# tick: name=dup retries=x\n0 2 * * * root /b.sh\n# tick: name=dup\n0 3 * * * daemon /c.sh\n"), 0o600)
	loaded, warns, err := loadJobs([]source{{path: sys, kind: crontab.System}})
	if err != nil {
		t.Fatal(err)
	}
	sortLoaded(loaded)
	all := strings.Join(warns, "\n")
	for _, want := range []string{"retries=\"x\"", "job name \"dup\" is used more than once"} {
		if !strings.Contains(all, want) {
			t.Errorf("warnings lack %q:\n%s", want, all)
		}
	}
	if len(loaded) != 3 {
		t.Fatalf("loaded %d", len(loaded))
	}
	var badTZ *loadedJob
	for i := range loaded {
		if loaded[i].Entry.Command == "/a.sh" {
			badTZ = &loaded[i]
		}
		if strings.HasPrefix(loaded[i].ID, "dup@") && loaded[i].Owner != "root" && loaded[i].Owner != "daemon" {
			t.Errorf("owner from user column: %+v", loaded[i])
		}
	}
	if badTZ == nil || badTZ.Err == nil || !strings.Contains(badTZ.Err.Error(), "CRON_TZ=Nowhere/Land") {
		t.Fatalf("bad CRON_TZ job = %+v", badTZ)
	}
	var logged []string
	jobs := schedulerJobs(loaded, dir, func(f string, a ...any) { logged = append(logged, fmt.Sprintf(f, a...)) })
	if len(jobs) != 2 || len(logged) != 1 || !strings.Contains(logged[0], "not scheduled") {
		t.Fatalf("jobs=%d logged=%v", len(jobs), logged)
	}
}
