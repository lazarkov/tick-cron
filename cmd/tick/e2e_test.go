//go:build unix

package main

// End-to-end, in process: crontab text → loadJobs → scheduler (fake clock) → executor running
// real sh commands → journal + uplink → tickd's HTTP handler with the SQLite store →
// expected-schedule engine → webhook. Only httptest servers; nothing binds a fixed port.

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane"
	"tick/controlplane/sqlite"
	"tick/internal/crontab"
	"tick/internal/executor"
	"tick/internal/journal"
	"tick/internal/scheduler"
	"tick/internal/uplink"
)

// ---- fake clock (scheduler.Clock) ----

type fakeClock struct {
	mu      sync.Mutex
	now     time.Time
	waiters []fakeWaiter
	slept   chan struct{}
}

type fakeWaiter struct {
	at time.Time
	ch chan time.Time
}

func newFakeClock(t time.Time) *fakeClock {
	return &fakeClock{now: t, slept: make(chan struct{}, 1000)}
}

func (c *fakeClock) Now() time.Time { c.mu.Lock(); defer c.mu.Unlock(); return c.now }

func (c *fakeClock) After(d time.Duration) <-chan time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	ch := make(chan time.Time, 1)
	if d <= 0 {
		ch <- c.now
	} else {
		c.waiters = append(c.waiters, fakeWaiter{c.now.Add(d), ch})
	}
	select {
	case c.slept <- struct{}{}:
	default:
	}
	return ch
}

// Set moves the clock and fires every timer that is due.
func (c *fakeClock) Set(now time.Time) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.now = now
	kept := c.waiters[:0]
	for _, w := range c.waiters {
		if !w.at.After(now) {
			w.ch <- now
		} else {
			kept = append(kept, w)
		}
	}
	c.waiters = kept
}

// waitSleeping waits until the scheduler loop sleeps on the clock again.
func (c *fakeClock) waitSleeping(t *testing.T) {
	t.Helper()
	select {
	case <-c.slept:
	case <-time.After(10 * time.Second):
		t.Fatal("scheduler loop never slept")
	}
}

func (c *fakeClock) drainSleeps() {
	for {
		select {
		case <-c.slept:
		default:
			return
		}
	}
}

// eventually polls cond (real time) until it holds or 10s pass.
func eventually(t *testing.T, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", what)
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// ---- control plane fixture ----

type notification struct {
	Event, Kind, Job string
}

type tickd struct {
	store *sqlite.Store
	eng   *controlplane.Engine
	srv   *httptest.Server
	token string
	up    atomic.Bool

	mu        sync.Mutex
	delivered map[string]int // "runID/status" -> times accepted by the handler
	inventory int            // accepted inventory pushes
	hooks     []notification // received by the webhook
}

func newTickd(t *testing.T, clock *fakeClock) *tickd {
	t.Helper()
	d := &tickd{delivered: map[string]int{}}
	d.up.Store(true)
	hook := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var p controlplane.WebhookPayload
		if err := json.NewDecoder(r.Body).Decode(&p); err != nil {
			t.Errorf("webhook body: %v", err)
		}
		d.mu.Lock()
		d.hooks = append(d.hooks, notification{string(p.Event), string(p.Alert.Kind), p.Job.ID})
		d.mu.Unlock()
	}))
	t.Cleanup(hook.Close)

	store, err := sqlite.Open(filepath.Join(t.TempDir(), "tickd.db"), clock.Now)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { store.Close() })
	d.store = store
	d.eng = controlplane.NewEngine(controlplane.EngineConfig{
		Store:     store,
		Scheduler: controlplane.CronScheduler{},
		Notifier:  &controlplane.Router{Webhook: &controlplane.WebhookNotifier{URL: hook.URL}, Default: "webhook"},
		Clock:     controlplane.ClockFunc(clock.Now),
	})
	handler := controlplane.NewServer(controlplane.ServerConfig{Store: store, Engine: d.eng, AdminToken: "admin"})
	d.token = controlplane.NewToken("tkh_")
	if err := store.PutHostToken("web1", controlplane.HashToken(d.token), clock.Now()); err != nil {
		t.Fatal(err)
	}
	d.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !d.up.Load() {
			http.Error(w, "down for maintenance", http.StatusServiceUnavailable)
			return
		}
		body, _ := io.ReadAll(r.Body)
		r.Body = io.NopCloser(bytes.NewReader(body))
		rec := httptest.NewRecorder()
		handler.ServeHTTP(rec, r)
		if rec.Code == http.StatusOK {
			d.mu.Lock()
			switch {
			case r.URL.Path == "/v1/runs":
				var evs []api.RunEvent
				_ = json.Unmarshal(body, &evs)
				for _, ev := range evs {
					d.delivered[ev.Run.ID+"/"+string(ev.Run.Status)]++
				}
			case strings.HasSuffix(r.URL.Path, "/jobs"):
				d.inventory++
			}
			d.mu.Unlock()
		}
		for k, v := range rec.Header() {
			w.Header()[k] = v
		}
		w.WriteHeader(rec.Code)
		w.Write(rec.Body.Bytes())
	}))
	t.Cleanup(d.srv.Close)
	return d
}

// final returns the job's latest finished run on tickd.
func (d *tickd) final(jobID string) (api.Run, bool) {
	r, ok, err := d.store.LastRun(jobID)
	if err != nil || !ok || r.Status == api.RunStarted {
		return api.Run{}, false
	}
	return r, true
}

func (d *tickd) openAlerts(t *testing.T) map[string][]api.AlertKind {
	t.Helper()
	alerts, err := d.store.Alerts(true)
	if err != nil {
		t.Fatal(err)
	}
	out := map[string][]api.AlertKind{}
	for _, a := range alerts {
		out[a.JobID] = append(out[a.JobID], a.Kind)
	}
	for _, ks := range out {
		sort.Slice(ks, func(i, j int) bool { return ks[i] < ks[j] })
	}
	return out
}

func (d *tickd) hooksFor(job string) []notification {
	d.mu.Lock()
	defer d.mu.Unlock()
	var out []notification
	for _, n := range d.hooks {
		if n.Job == job {
			out = append(out, n)
		}
	}
	return out
}

// ---- agent fixture ----

type agent struct {
	t       *testing.T
	d       *daemon
	clock   *fakeClock
	spool   string
	cancel  context.CancelFunc
	done    chan struct{}
	logMu   sync.Mutex
	logs    []string
	running bool
	cpURL   string
	token   string
}

func newAgent(t *testing.T, dir, crontabText string, clock *fakeClock, cp *tickd) *agent {
	t.Helper()
	path := filepath.Join(dir, "crontab")
	if err := os.WriteFile(path, []byte(crontabText), 0o600); err != nil {
		t.Fatal(err)
	}
	a := &agent{t: t, clock: clock, spool: filepath.Join(dir, "spool"), cpURL: cp.srv.URL, token: cp.token}
	a.d = &daemon{
		srcs:          []source{{path: path, kind: crontab.User}},
		journalPath:   filepath.Join(dir, "journal.db"),
		lockDir:       filepath.Join(dir, "locks"),
		reloadEvery:   time.Hour,
		host:          "web1",
		clock:         clock,
		shutdownGrace: 5 * time.Second,
		uplinkTimeout: 2 * time.Second,
		logf: func(f string, args ...any) {
			a.logMu.Lock()
			a.logs = append(a.logs, fmt.Sprintf(f, args...))
			a.logMu.Unlock()
		},
	}
	t.Cleanup(a.stop)
	return a
}

func (a *agent) start() {
	a.t.Helper()
	rep, err := newReporter(uplink.Config{
		URL: a.cpURL, Host: "web1", Token: a.token, SpoolDir: a.spool,
		Attempts: 1, BaseBackoff: time.Millisecond, MaxBackoff: time.Millisecond,
	}, 10*time.Millisecond, a.d.logf)
	if err != nil {
		a.t.Fatal(err)
	}
	a.d.up = rep
	a.d.started = make(chan *scheduler.Scheduler, 1)
	ctx, cancel := context.WithCancel(context.Background())
	a.cancel, a.done, a.running = cancel, make(chan struct{}), true
	a.clock.drainSleeps()
	go func() {
		defer close(a.done)
		if err := a.d.run(ctx); err != nil {
			a.t.Errorf("daemon: %v", err)
		}
	}()
	select {
	case <-a.d.started:
	case <-time.After(10 * time.Second):
		a.t.Fatal("daemon did not start")
	}
	a.clock.waitSleeping(a.t)
}

func (a *agent) stop() {
	if !a.running {
		return
	}
	a.running = false
	a.cancel()
	select {
	case <-a.done:
	case <-time.After(15 * time.Second):
		a.t.Error("daemon did not stop")
	}
}

// fire moves the clock to at and waits for the scheduler to dispatch and sleep again.
func (a *agent) fire(at time.Time) {
	a.t.Helper()
	a.clock.drainSleeps()
	a.clock.Set(at)
	a.clock.waitSleeping(a.t)
}

func (a *agent) log() string {
	a.logMu.Lock()
	defer a.logMu.Unlock()
	return strings.Join(a.logs, "\n")
}

// holdLock takes the overlap lock of a job the way a still-running previous run would.
func holdLock(t *testing.T, lockDir, job string) (release func()) {
	t.Helper()
	path := executor.LockPath(lockDir, job)
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	f, err := os.OpenFile(path, os.O_RDWR|os.O_CREATE, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	if err := syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		t.Fatal(err)
	}
	return func() { syscall.Flock(int(f.Fd()), syscall.LOCK_UN); f.Close() }
}

const e2eCrontab = `# Integration fixture: a plain cronie crontab with tick annotations.
CRON_TZ=UTC
# tick: name=ok expect.stdout~=hello
*/5 * * * * echo hello
# tick: name=bad
*/5 * * * * echo boom >&2; exit 3
# tick: name=assert-bad expect.stdout~=OK
*/5 * * * * echo nope
# tick: name=locked
*/5 * * * * echo locked-run
# tick: name=hourly late=10m alert=webhook
0 * * * * echo hourly
`

func TestEndToEnd(t *testing.T) {
	dir := t.TempDir()
	t0 := time.Date(2026, 3, 2, 10, 2, 30, 0, time.UTC)
	clock := newFakeClock(t0)
	cp := newTickd(t, clock)
	a := newAgent(t, dir, e2eCrontab, clock, cp)
	a.d.procs = func() ([]process, error) { return []process{{PID: 4242, Name: "crond"}}, nil }

	release := holdLock(t, a.d.lockDir, "locked")
	a.start()
	if !strings.Contains(a.log(), "crond (pid 4242) is running") {
		t.Errorf("no crond warning in log:\n%s", a.log())
	}

	// The inventory arrives with wire IDs and an explicit zone.
	eventually(t, "inventory", func() bool { js, _ := cp.store.Jobs(); return len(js) == 5 })
	jobs, _ := cp.store.Jobs()
	for _, j := range jobs {
		if !strings.HasPrefix(j.ID, "web1:") || j.Host != "web1" || j.Timezone != "UTC" || j.Source == "" {
			t.Errorf("inventory job %+v", j)
		}
	}

	fire := time.Date(2026, 3, 2, 10, 5, 0, 0, time.UTC)
	a.fire(fire)
	for _, id := range []string{"ok", "bad", "assert-bad", "locked"} {
		eventually(t, "final run of "+id, func() bool { _, ok := cp.final("web1:" + id); return ok })
	}
	release()

	want := map[string]api.RunStatus{"ok": api.RunSucceeded, "bad": api.RunFailed, "assert-bad": api.RunFailed, "locked": api.RunSkipped}
	for id, st := range want {
		r, _ := cp.final("web1:" + id)
		if r.Status != st || !r.Scheduled.Equal(fire) || r.Host != "web1" {
			t.Errorf("%s: run %+v, want status %s scheduled %s", id, r, st, fire)
		}
	}
	if r, _ := cp.final("web1:bad"); r.ExitCode != 3 || !strings.Contains(r.StderrTail, "boom") {
		t.Errorf("bad run = %+v", r)
	}
	if r, _ := cp.final("web1:assert-bad"); len(r.Assertions) != 1 || r.Assertions[0].OK || r.ExitCode != 0 {
		t.Errorf("assert-bad run = %+v", r)
	}
	if r, _ := cp.final("web1:ok"); len(r.Assertions) != 1 || !r.Assertions[0].OK || strings.TrimSpace(r.StdoutTail) != "hello" {
		t.Errorf("ok run = %+v", r)
	}
	if r, _ := cp.final("web1:locked"); !strings.Contains(r.Reason, "overlap") {
		t.Errorf("locked run = %+v", r)
	}
	// Runs were journaled locally too, under the local names.
	store, err := journal.Open(a.d.journalPath)
	if err != nil {
		t.Fatal(err)
	}
	local, _ := store.Runs(journal.Query{JobID: "bad"})
	store.Close()
	if len(local) != 1 || local[0].Status != api.RunFailed {
		t.Errorf("local journal for bad = %+v", local)
	}

	eventually(t, "failed alerts", func() bool { return len(cp.openAlerts(t)) == 2 })
	open := cp.openAlerts(t)
	for _, id := range []string{"web1:bad", "web1:assert-bad"} {
		if fmt.Sprint(open[id]) != "[failed]" {
			t.Errorf("%s alerts = %v (all open: %v)", id, open[id], open)
		}
	}
	eventually(t, "failed webhooks", func() bool { return len(cp.hooksFor("web1:bad")) == 1 && len(cp.hooksFor("web1:assert-bad")) == 1 })
	if n := cp.hooksFor("web1:bad")[0]; n.Event != "opened" || n.Kind != "failed" {
		t.Errorf("webhook = %+v", n)
	}

	// The agent goes down. Without runs, tickd notices the missed fire times: the */5 jobs
	// after the default 5m grace, the hourly job only after its late=10m.
	a.stop()
	ctx := context.Background()
	clock.Set(time.Date(2026, 3, 2, 11, 9, 0, 0, time.UTC))
	if err := cp.eng.Evaluate(ctx, clock.Now()); err != nil {
		t.Fatal(err)
	}
	open = cp.openAlerts(t)
	if fmt.Sprint(open["web1:ok"]) != "[missed]" || len(open["web1:hourly"]) != 0 {
		t.Fatalf("at 11:09 alerts = %v", open)
	}
	clock.Set(time.Date(2026, 3, 2, 11, 11, 0, 0, time.UTC))
	if err := cp.eng.Evaluate(ctx, clock.Now()); err != nil {
		t.Fatal(err)
	}
	open = cp.openAlerts(t)
	if fmt.Sprint(open["web1:hourly"]) != "[missed]" || fmt.Sprint(open["web1:bad"]) != "[failed missed]" {
		t.Fatalf("at 11:11 alerts = %v", open)
	}
	eventually(t, "missed webhook", func() bool { return len(cp.hooksFor("web1:hourly")) == 1 })

	// The agent comes back at 11:59:30. The 11:55 fire is within the scheduler's 5m jump
	// threshold, so it runs late right away (covering the downtime; catch-up is off, so the
	// older fire times are not run). Those successes resolve their jobs' alerts.
	clock.Set(time.Date(2026, 3, 2, 11, 59, 30, 0, time.UTC))
	a.start()
	late := time.Date(2026, 3, 2, 11, 55, 0, 0, time.UTC)
	for _, id := range []string{"ok", "bad", "assert-bad", "locked"} {
		eventually(t, "late run of "+id, func() bool {
			r, ok := cp.final("web1:" + id)
			return ok && r.Scheduled.Equal(late)
		})
	}
	eventually(t, "late successes resolve", func() bool {
		o := cp.openAlerts(t)
		return len(o["web1:ok"]) == 0 && len(o["web1:locked"]) == 0
	})
	if got := fmt.Sprint(cp.openAlerts(t)["web1:hourly"]); got != "[missed]" {
		t.Errorf("hourly alerts before its run = %s", got)
	}

	// 12:00: the hourly job succeeds and its missed alert resolves; bad keeps failing.
	noon := time.Date(2026, 3, 2, 12, 0, 0, 0, time.UTC)
	a.fire(noon)
	eventually(t, "hourly success", func() bool {
		r, ok := cp.final("web1:hourly")
		return ok && r.Status == api.RunSucceeded && r.Scheduled.Equal(noon)
	})
	eventually(t, "bad failed again", func() bool {
		r, ok := cp.final("web1:bad")
		return ok && r.Scheduled.Equal(noon) && r.Status == api.RunFailed
	})
	eventually(t, "hourly resolved", func() bool { return len(cp.openAlerts(t)["web1:hourly"]) == 0 })
	if got := fmt.Sprint(cp.openAlerts(t)["web1:bad"]); got != "[failed missed]" {
		t.Errorf("bad still failing, alerts = %s", got)
	}
	eventually(t, "resolved webhook", func() bool { return len(cp.hooksFor("web1:hourly")) == 2 })
	if n := cp.hooksFor("web1:hourly")[1]; n.Event != "resolved" || n.Kind != "missed" {
		t.Errorf("hourly webhooks = %+v", cp.hooksFor("web1:hourly"))
	}
	a.stop()
	audit, _ := cp.store.AuditLog("web1", 0)
	if len(audit) != 5 { // five "added"; the second push changed nothing
		t.Errorf("audit = %+v", audit)
	}
}

func TestEndToEndOutage(t *testing.T) {
	dir := t.TempDir()
	clock := newFakeClock(time.Date(2026, 3, 2, 10, 2, 30, 0, time.UTC))
	cp := newTickd(t, clock)
	cp.up.Store(false)
	a := newAgent(t, dir, "CRON_TZ=UTC\n# tick: name=a\n*/5 * * * * echo a\n# tick: name=b\n*/5 * * * * exit 1\n", clock, cp)
	a.start()

	// Outage while running: runs and the inventory go to the spool.
	a.fire(time.Date(2026, 3, 2, 10, 5, 0, 0, time.UTC))
	eventually(t, "spooled runs", func() bool { n, _ := a.d.up.c.Pending(); return n == 4 }) // 2 started + 2 finished
	if _, err := os.Stat(filepath.Join(a.spool, "inventory.json")); err != nil {
		t.Errorf("inventory not spooled: %v", err)
	}
	// Recovery while running: the loop drains the spool.
	cp.up.Store(true)
	eventually(t, "drained", func() bool { n, _ := a.d.up.c.Pending(); _, ok := cp.final("web1:b"); return n == 0 && ok })

	// Outage at shutdown: the final flush spools; the next start drains it.
	cp.up.Store(false)
	a.fire(time.Date(2026, 3, 2, 10, 10, 0, 0, time.UTC))
	eventually(t, "second round spooled", func() bool { n, _ := a.d.up.c.Pending(); return n == 4 })
	a.stop()
	if n, _ := a.d.up.c.Pending(); n != 4 {
		t.Fatalf("after stop pending = %d", n)
	}
	cp.up.Store(true)
	a.start()
	eventually(t, "drained after restart", func() bool {
		n, _ := a.d.up.c.Pending()
		r, ok := cp.final("web1:a")
		return n == 0 && ok && r.Scheduled.Minute() == 10
	})
	a.stop()

	cp.mu.Lock()
	defer cp.mu.Unlock()
	if len(cp.delivered) != 8 {
		t.Errorf("delivered %d distinct events, want 8: %v", len(cp.delivered), cp.delivered)
	}
	for k, n := range cp.delivered {
		if n != 1 {
			t.Errorf("event %s delivered %d times", k, n)
		}
	}
	for _, id := range []string{"web1:a", "web1:b"} {
		runs, _ := cp.store.Runs(id, time.Time{}, 100)
		if len(runs) != 2 {
			t.Errorf("%s: %d runs stored, want 2: %+v", id, len(runs), runs)
		}
	}
	if cp.inventory < 1 {
		t.Error("inventory never delivered")
	}
	if open := cp.openAlerts(t); fmt.Sprint(open["web1:b"]) != "[failed]" || len(open["web1:a"]) != 0 {
		t.Errorf("alerts = %v", open)
	}
}
