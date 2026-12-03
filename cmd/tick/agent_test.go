//go:build unix

package main

import (
	"bytes"
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane"
	"tick/internal/crontab"
	"tick/internal/executor"
	"tick/internal/journal"
	"tick/internal/uplink"
)

// captureStdout runs fn with os.Stdout redirected and returns what it printed.
func captureStdout(t *testing.T, fn func()) string {
	t.Helper()
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	old := os.Stdout
	os.Stdout = w
	done := make(chan []byte)
	go func() { b, _ := io.ReadAll(r); done <- b }()
	defer func() { os.Stdout = old }()
	fn()
	w.Close()
	os.Stdout = old
	return string(<-done)
}

// memTickd is a control plane on the in-memory store for CLI tests.
type memTickd struct {
	store *controlplane.MemStore
	srv   *httptest.Server
	token string
	mu    sync.Mutex
	down  bool
}

func newMemTickd(t *testing.T) *memTickd {
	t.Helper()
	m := &memTickd{store: controlplane.NewMemStore(nil), token: controlplane.NewToken("tkh_")}
	eng := controlplane.NewEngine(controlplane.EngineConfig{Store: m.store, Scheduler: controlplane.CronScheduler{}})
	h := controlplane.NewServer(controlplane.ServerConfig{Store: m.store, Engine: eng})
	if err := m.store.PutHostToken("web1", controlplane.HashToken(m.token), time.Now()); err != nil {
		t.Fatal(err)
	}
	m.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		m.mu.Lock()
		down := m.down
		m.mu.Unlock()
		if down {
			http.Error(w, "down", http.StatusBadGateway)
			return
		}
		h.ServeHTTP(w, r)
	}))
	t.Cleanup(m.srv.Close)
	return m
}

func (m *memTickd) setDown(d bool) { m.mu.Lock(); m.down = d; m.mu.Unlock() }

func (m *memTickd) env(t *testing.T, dir string) {
	t.Setenv(EnvServer, m.srv.URL)
	t.Setenv(EnvToken, m.token)
	t.Setenv(EnvTokenFile, "")
	t.Setenv(EnvHost, "web1")
	t.Setenv(EnvSpool, "")
	t.Setenv(journal.EnvPath, filepath.Join(dir, "journal.db"))
}

func TestUplinkConfig(t *testing.T) {
	dir := t.TempDir()
	tokFile := filepath.Join(dir, "tok")
	os.WriteFile(tokFile, []byte("  tkh_fromfile\n"), 0o600)
	cases := []struct {
		name      string
		args      []string
		ok        bool
		err       string
		tok, host string
		spool     string
	}{
		{name: "no server", args: nil},
		{name: "server without token", args: []string{"--server", "http://x"}, err: "needs a token"},
		{name: "token flag", args: []string{"--server", "http://x", "--token", "t1", "--host", "h1"}, ok: true, tok: "t1", host: "h1", spool: filepath.Join(dir, "spool")},
		{name: "token file wins", args: []string{"--server", "http://x", "--token", "t1", "--token-file", tokFile, "--spool", "/sp"}, ok: true, tok: "tkh_fromfile", host: hostname(), spool: "/sp"},
		{name: "missing token file", args: []string{"--server", "http://x", "--token-file", filepath.Join(dir, "nope")}, err: "--token-file"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			for _, k := range []string{EnvServer, EnvToken, EnvTokenFile, EnvHost, EnvSpool} {
				t.Setenv(k, "")
			}
			fs := flag.NewFlagSet("x", flag.ContinueOnError)
			f := addUplinkFlags(fs)
			if err := fs.Parse(tc.args); err != nil {
				t.Fatal(err)
			}
			cfg, ok, err := f.config(filepath.Join(dir, "journal.db"))
			if tc.err != "" {
				if err == nil || !strings.Contains(err.Error(), tc.err) {
					t.Fatalf("err = %v, want %q", err, tc.err)
				}
				return
			}
			if err != nil || ok != tc.ok {
				t.Fatalf("ok=%v err=%v", ok, err)
			}
			if ok && (cfg.Token != tc.tok || cfg.Host != tc.host || cfg.SpoolDir != tc.spool) {
				t.Fatalf("cfg = %+v", cfg)
			}
		})
	}
	// Environment variables are the flag defaults.
	t.Setenv(EnvServer, "https://tick.example")
	t.Setenv(EnvToken, "envtok")
	fs := flag.NewFlagSet("x", flag.ContinueOnError)
	cfg, ok, err := addUplinkFlags(fs).config("/var/lib/tick/journal.db")
	if !ok || err != nil || cfg.URL != "https://tick.example" || cfg.Token != "envtok" || cfg.SpoolDir != "/var/lib/tick/spool" {
		t.Fatalf("env cfg = %+v ok=%v err=%v", cfg, ok, err)
	}
}

func TestDetectZone(t *testing.T) {
	noLink := func(string) (string, error) { return "", os.ErrNotExist }
	noFile := func(string) ([]byte, error) { return nil, os.ErrNotExist }
	env := func(v string) func(string) string { return func(string) string { return v } }
	link := func(v string) func(string) (string, error) { return func(string) (string, error) { return v, nil } }
	file := func(v string) func(string) ([]byte, error) {
		return func(string) ([]byte, error) { return []byte(v), nil }
	}
	fixed := time.FixedZone("CET", 3600)
	cases := []struct {
		name  string
		env   func(string) string
		link  func(string) (string, error)
		file  func(string) ([]byte, error)
		local *time.Location
		want  string
	}{
		{"TZ", env("Europe/Belgrade"), noLink, noFile, fixed, "Europe/Belgrade"},
		{"TZ with colon", env(":America/New_York"), noLink, noFile, fixed, "America/New_York"},
		{"bad TZ falls through to symlink", env("Mars/Base"), link("/usr/share/zoneinfo/Asia/Tokyo"), noFile, fixed, "Asia/Tokyo"},
		{"macOS symlink", env(""), link("/var/db/timezone/zoneinfo/Europe/Paris"), noFile, fixed, "Europe/Paris"},
		{"symlink without zoneinfo", env(""), link("/etc/somewhere"), file("Australia/Sydney\n"), fixed, "Australia/Sydney"},
		{"absolute TZ path ignored", env("/usr/share/zoneinfo/UTC"), noLink, file("bogus"), fixed, ""},
		{"UTC fallback", env(""), noLink, noFile, time.UTC, "UTC"},
		{"unknown", env(""), noLink, noFile, fixed, ""},
	}
	for _, tc := range cases {
		if got := detectZone(tc.env, tc.link, tc.file, tc.local); got != tc.want {
			t.Errorf("%s: got %q, want %q", tc.name, got, tc.want)
		}
	}
	if z := localZoneName(); z != "" {
		if _, err := time.LoadLocation(z); err != nil {
			t.Errorf("localZoneName() = %q, not loadable: %v", z, err)
		}
	}
}

func TestJobSpec(t *testing.T) {
	lj := loadedJob{ID: "backup", Source: "/etc/crontab:3", Owner: "root",
		Entry: crontab.Entry{Schedule: "0 2 * * *", Command: "/b.sh", Annotations: map[string]string{"late": "1h"}}}
	js := lj.jobSpec("web1", "Europe/Belgrade")
	if js.ID != "web1:backup" || js.Name != "backup" || js.Host != "web1" || js.Timezone != "Europe/Belgrade" ||
		js.User != "root" || js.Source != "/etc/crontab:3" || js.Annotations["late"] != "1h" {
		t.Fatalf("spec = %+v", js)
	}
	lj.Entry.Timezone = "UTC"
	if js := lj.jobSpec("web1", "Europe/Belgrade"); js.Timezone != "UTC" {
		t.Fatalf("CRON_TZ not kept: %+v", js)
	}
}

func TestReporterInventoryLatestWins(t *testing.T) {
	cp := newMemTickd(t)
	var logs []string
	var mu sync.Mutex
	logf := func(f string, a ...any) { mu.Lock(); logs = append(logs, fmt.Sprintf(f, a...)); mu.Unlock() }
	rep, err := newReporter(uplinkTestConfig(cp, t.TempDir()), 0, logf)
	if err != nil {
		t.Fatal(err)
	}
	if rep.every != 10*time.Second {
		t.Errorf("default flush interval %s", rep.every)
	}
	rep.SetInventory([]api.JobSpec{{ID: "web1:old"}})
	rep.SetInventory([]api.JobSpec{{ID: "web1:new"}})
	rep.Stop(5 * time.Second) // never started: Stop still pushes the queued inventory
	jobs, _ := cp.store.Jobs()
	if len(jobs) != 1 || jobs[0].ID != "web1:new" {
		t.Fatalf("jobs = %+v", jobs)
	}
	// A rejected inventory (duplicate IDs) is logged, not spooled.
	rep.pushInventory(context.Background(), []api.JobSpec{{ID: "web1:x"}, {ID: "web1:x"}})
	mu.Lock()
	defer mu.Unlock()
	if !strings.Contains(strings.Join(logs, "\n"), "inventory rejected") {
		t.Errorf("logs = %q", logs)
	}
	if _, err := newReporter(uplinkTestConfig(cp, ""), 0, logf); err == nil {
		t.Error("reporter without a spool dir")
	}
}

func uplinkTestConfig(cp *memTickd, spool string) (cfg uplink.Config) {
	cfg.URL, cfg.Host, cfg.Token, cfg.SpoolDir = cp.srv.URL, "web1", cp.token, spool
	cfg.Attempts, cfg.BaseBackoff, cfg.MaxBackoff = 1, time.Millisecond, time.Millisecond
	return cfg
}

func TestExecReportsToControlPlane(t *testing.T) {
	dir := t.TempDir()
	cp := newMemTickd(t)
	cp.env(t, dir)

	before := time.Now().Truncate(time.Minute)
	if code := cmdExec([]string{"--job", "nightly", "--quiet", "--", "sh", "-c", "echo done"}); code != 0 {
		t.Fatalf("exit %d", code)
	}
	r, ok, _ := cp.store.LastRun("web1:nightly")
	if !ok || r.Status != api.RunSucceeded || r.Host != "web1" || strings.TrimSpace(r.StdoutTail) != "done" {
		t.Fatalf("run on tickd = %+v", r)
	}
	if r.Scheduled.Second() != 0 || r.Scheduled.Before(before) {
		t.Errorf("scheduled %s: want the start minute", r.Scheduled)
	}

	// Control plane down: the job still runs with its own exit code; reports are spooled.
	cp.setDown(true)
	if code := cmdExec([]string{"--job", "nightly", "--quiet", "--uplink-timeout", "2s", "--", "exit 5"}); code != 5 {
		t.Fatalf("exit %d while tickd down", code)
	}
	spooled, _ := filepath.Glob(filepath.Join(dir, "spool", "runs-*.jsonl"))
	if len(spooled) == 0 {
		t.Fatal("nothing spooled while tickd was down")
	}
	// Back up: the next exec drains the spool along with its own run.
	cp.setDown(false)
	if code := cmdExec([]string{"--job", "other", "--quiet", "--", "true"}); code != 0 {
		t.Fatalf("exit %d", code)
	}
	if r, ok, _ := cp.store.LastRun("web1:nightly"); !ok || r.Status != api.RunFailed || r.ExitCode != 5 {
		t.Fatalf("spooled failure not delivered: %+v", r)
	}
	if left, _ := filepath.Glob(filepath.Join(dir, "spool", "runs-*.jsonl")); len(left) != 0 {
		t.Fatalf("spool not drained: %v", left)
	}
	alerts, _ := cp.store.JobAlerts("web1:nightly", true)
	if len(alerts) != 1 || alerts[0].Kind != api.AlertFailed {
		t.Fatalf("alerts = %+v", alerts)
	}
}

func TestExecBadUplinkConfigStillRuns(t *testing.T) {
	dir := t.TempDir()
	t.Setenv(journal.EnvPath, filepath.Join(dir, "j.db"))
	t.Setenv(EnvToken, "")
	t.Setenv(EnvTokenFile, "")
	for _, args := range [][]string{
		{"--server", "http://127.0.0.1:1"},                     // no token
		{"--server", "ftp://x", "--token", "t", "--host", "h"}, // invalid URL
	} {
		args = append(args, "--job", "j", "--quiet", "--", "true")
		if code := cmdExec(args); code != 0 {
			t.Errorf("%v: exit %d", args, code)
		}
	}
}

// shadowLogText is a syslog excerpt with two runs of a crontab job (as the current user,
// the owner shadow assumes for a user crontab) and one unknown command, in the last hour.
func shadowLogText() string {
	user := executor.CurrentAccount().Name
	t1 := time.Now().Add(-20 * time.Minute).Truncate(5 * time.Minute).Add(time.Second)
	t2 := t1.Add(5 * time.Minute)
	line := func(t time.Time, pid int, user, cmd string) string {
		return fmt.Sprintf("%s web1 CRON[%d]: (%s) CMD (%s)\n", t.Format(time.Stamp), pid, user, cmd)
	}
	return line(t1, 100, user, "/opt/report.sh") + line(t2, 101, user, "/opt/report.sh") + line(t2, 102, "alice", "/usr/bin/unknown")
}

func TestShadowPush(t *testing.T) {
	dir := t.TempDir()
	cp := newMemTickd(t)
	cp.env(t, dir)
	logPath := filepath.Join(dir, "syslog")
	os.WriteFile(logPath, []byte(shadowLogText()), 0o600)
	tab := filepath.Join(dir, "crontab")
	os.WriteFile(tab, []byte("# tick: name=report late=5m\n*/5 * * * * /opt/report.sh\n"), 0o600)

	since := "1h"
	var code int
	out := captureStdout(t, func() {
		code = cmdShadow([]string{"--log", logPath, "--crontab", tab, "--since", since, "--push", "--record"})
	})
	if code != 0 {
		t.Fatalf("exit %d: %s", code, out)
	}
	for _, want := range []string{"report", "pushed inventory and 2 observed run(s)", "1x (alice) /usr/bin/unknown", "recorded"} {
		if !strings.Contains(out, want) {
			t.Errorf("output lacks %q:\n%s", want, out)
		}
	}
	rec, ok, _ := cp.store.Job("web1:report")
	if !ok || rec.Spec.Annotations["late"] != "5m" || rec.Spec.Timezone == "" && localZoneName() != "" {
		t.Fatalf("inventory = %+v ok=%v", rec, ok)
	}
	runs, _ := cp.store.Runs("web1:report", time.Time{}, 10)
	if len(runs) != 2 {
		t.Fatalf("runs = %+v", runs)
	}
	for _, r := range runs {
		if r.Status != api.RunObserved || r.Host != "web1" {
			t.Errorf("run = %+v", r)
		}
	}
	// Pushing again is idempotent: observed runs have stable IDs.
	captureStdout(t, func() { cmdShadow([]string{"--log", logPath, "--crontab", tab, "--since", since, "--push"}) })
	if runs, _ := cp.store.Runs("web1:report", time.Time{}, 10); len(runs) != 2 {
		t.Fatalf("after second push runs = %d", len(runs))
	}

	t.Setenv(EnvServer, "")
	if code := cmdShadow([]string{"--log", logPath, "--crontab", tab, "--push"}); code != 1 {
		t.Errorf("--push without server: exit %d", code)
	}
}

func TestShadowErrors(t *testing.T) {
	dir := t.TempDir()
	t.Setenv(journal.EnvPath, filepath.Join(dir, "j.db"))
	cases := [][]string{
		{"--since", "whenever", "--log", "/dev/null"},
		{"--log", filepath.Join(dir, "missing.log")},
		{"--nope"},
	}
	for _, args := range cases {
		code := cmdShadow(args)
		if code == 0 {
			t.Errorf("%v: exit 0", args)
		}
	}
	// No crontab readable: the log lines are still listed.
	logPath := filepath.Join(dir, "syslog")
	os.WriteFile(logPath, []byte(shadowLogText()), 0o600)
	out := captureStdout(t, func() {
		if code := cmdShadow([]string{"--log", logPath, "--crontab", filepath.Join(dir, "none"), "--since", "1h"}); code != 0 {
			t.Errorf("exit %d", code)
		}
	})
	if !strings.Contains(out, "3 run(s) of commands not in the crontab") {
		t.Errorf("output:\n%s", out)
	}
}

func TestReadCronLogsStdin(t *testing.T) {
	r, w, _ := os.Pipe()
	old := os.Stdin
	os.Stdin = r
	defer func() { os.Stdin = old }()
	go func() { w.WriteString(shadowLogText()); w.Close() }()
	b, used, err := readCronLogs([]string{"-"}, time.Time{})
	if err != nil || len(used) != 1 || used[0] != "-" || !bytes.Contains(b, []byte("report.sh")) {
		t.Fatalf("b=%q used=%v err=%v", b, used, err)
	}
}

func TestFindCronDaemons(t *testing.T) {
	procs := []process{{1, "systemd"}, {50, "cron"}, {51, "crond"}, {52, "cronolog"}, {53, "tick"}, {54, "cronie"}}
	got := findCronDaemons(procs, 51)
	if fmt.Sprint(got) != "[{50 cron} {54 cronie}]" {
		t.Fatalf("got %v", got)
	}
	var logged []string
	logf := func(f string, a ...any) { logged = append(logged, fmt.Sprintf(f, a...)) }
	warnIfCronRunning(func() ([]process, error) { return nil, errors.New("no ps") }, logf)
	warnIfCronRunning(func() ([]process, error) { return []process{{1, "init"}}, nil }, logf)
	warnIfCronRunning(nil, logf)
	if len(logged) != 0 {
		t.Fatalf("warned without crond: %v", logged)
	}
	warnIfCronRunning(func() ([]process, error) { return procs, nil }, logf)
	if len(logged) != 1 || !strings.Contains(logged[0], "cron (pid 50), crond (pid 51), cronie (pid 54) is running") {
		t.Fatalf("logged %v", logged)
	}
}

func TestParsePS(t *testing.T) {
	out := []byte("    1 /sbin/launchd\n  312 /usr/sbin/cron\n  400 /Applications/Some App.app/Contents/MacOS/Some App\nbogus line\n\n 77\n")
	got := parsePS(out)
	if fmt.Sprint(got) != "[{1 launchd} {312 cron} {400 Some App}]" {
		t.Fatalf("got %v", got)
	}
}

func TestProcProcesses(t *testing.T) {
	root := t.TempDir()
	for pid, comm := range map[string]string{"1": "systemd\n", "812": "cron\n"} {
		os.MkdirAll(filepath.Join(root, pid), 0o700)
		os.WriteFile(filepath.Join(root, pid, "comm"), []byte(comm), 0o600)
	}
	os.MkdirAll(filepath.Join(root, "999"), 0o700) // exited: no comm
	os.MkdirAll(filepath.Join(root, "self"), 0o700)
	os.WriteFile(filepath.Join(root, "uptime"), nil, 0o600)
	procs, err := procProcesses(root)
	if err != nil || len(findCronDaemons(procs, 0)) != 1 || len(procs) != 2 {
		t.Fatalf("procs=%v err=%v", procs, err)
	}
	if _, err := procProcesses(t.TempDir()); err == nil {
		t.Error("empty dir is not a /proc")
	}
	if _, err := procProcesses(filepath.Join(root, "missing")); err == nil {
		t.Error("missing dir")
	}
	// The real lister works on this machine (via /proc or ps) and sees this process.
	procs, err = listProcesses()
	if err != nil {
		t.Skipf("no process table here: %v", err)
	}
	found := false
	for _, p := range procs {
		found = found || p.PID == os.Getpid()
	}
	if !found {
		t.Errorf("listProcesses did not list pid %d", os.Getpid())
	}
}

func TestRunMain(t *testing.T) {
	var buf bytes.Buffer
	if code := runMain(nil, &buf); code != 2 || !strings.Contains(buf.String(), "usage: tick <command>") {
		t.Errorf("no args: %d %q", code, buf.String())
	}
	buf.Reset()
	if code := runMain([]string{"bogus"}, &buf); code != 2 || !strings.Contains(buf.String(), `unknown command "bogus"`) {
		t.Errorf("unknown: %d %q", code, buf.String())
	}
	buf.Reset()
	if code := runMain([]string{"help"}, &buf); code != 0 {
		t.Errorf("help: %d", code)
	}
	for _, name := range []string{"exec", "logs", "next", "run", "shadow", "status", "validate", "doctor"} {
		if !strings.Contains(buf.String(), "  "+name) {
			t.Errorf("usage lacks %s", name)
		}
	}
	out := captureStdout(t, func() {
		if code := runMain([]string{"next", "0 12 * * *", "-n", "1"}, &buf); code != 0 {
			t.Errorf("next: %d", code)
		}
	})
	if !strings.Contains(out, "12:00") {
		t.Errorf("next output %q", out)
	}
}
