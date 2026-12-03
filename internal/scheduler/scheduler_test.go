package scheduler

import (
	"context"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"testing"
	"time"

	"tick/api"
	"tick/internal/executor"
)

// every fires at multiples of d since the Unix epoch.
type every time.Duration

func (e every) Next(t time.Time) time.Time {
	d := time.Duration(e)
	return t.Truncate(d).Add(d)
}

// daily fires once a day at hh:mm UTC.
type daily struct{ h, m int }

func (d daily) Next(t time.Time) time.Time {
	t = t.UTC()
	c := time.Date(t.Year(), t.Month(), t.Day(), d.h, d.m, 0, 0, time.UTC)
	if !c.After(t) {
		c = c.AddDate(0, 0, 1)
	}
	return c
}

// never fires.
type never struct{}

func (never) Next(time.Time) time.Time { return time.Time{} }

var base = time.Date(2026, 12, 3, 10, 0, 30, 0, time.UTC)

func times(due []Due) []string {
	var s []string
	for _, d := range due {
		tag := d.JobID + "@" + d.Scheduled.UTC().Format("15:04:05")
		if d.CatchUp {
			tag += "+catchup"
		}
		s = append(s, tag)
	}
	return s
}

func eq(a, b []string) bool { return strings.Join(a, ",") == strings.Join(b, ",") }

func TestPlannerNormalTicks(t *testing.T) {
	p := NewPlanner([]PlanJob{{ID: "m", Schedule: every(time.Minute)}}, base, nil)
	if w := p.NextWake(); !w.Equal(base.Add(30 * time.Second)) {
		t.Fatalf("next wake %v", w)
	}
	if due, _ := p.Step(base.Add(29 * time.Second)); len(due) != 0 {
		t.Fatalf("fired early: %v", times(due))
	}
	due, missed := p.Step(base.Add(30*time.Second + 2*time.Millisecond))
	if !eq(times(due), []string{"m@10:01:00"}) || len(missed) != 0 {
		t.Fatalf("got %v %v", times(due), missed)
	}
	// Same instant again: no double-fire.
	if due, _ := p.Step(base.Add(31 * time.Second)); len(due) != 0 {
		t.Fatalf("double fire: %v", times(due))
	}
}

func TestPlannerStartWithinFireSecond(t *testing.T) {
	start := time.Date(2026, 12, 3, 10, 0, 0, 300e6, time.UTC)
	p := NewPlanner([]PlanJob{{ID: "m", Schedule: every(time.Minute)}}, start, nil)
	due, _ := p.Step(start)
	if !eq(times(due), []string{"m@10:00:00"}) {
		t.Fatalf("got %v", times(due))
	}
}

func TestPlannerSmallJumpRunsEach(t *testing.T) {
	p := NewPlanner([]PlanJob{{ID: "m", Schedule: every(time.Minute)}}, base, nil)
	due, missed := p.Step(base.Add(3*time.Minute + time.Second)) // host paused ~3 min
	if !eq(times(due), []string{"m@10:01:00", "m@10:02:00", "m@10:03:00"}) || len(missed) != 0 {
		t.Fatalf("got %v %v", times(due), missed)
	}
}

func TestPlannerLargeJumpCatchUpOff(t *testing.T) {
	p := NewPlanner([]PlanJob{{ID: "d", Schedule: daily{2, 0}}}, base, nil)
	// Jump three days ahead to 10:00:30 → missed 3 dailies at 02:00 on Dec 4, 5, 6.
	due, missed := p.Step(base.Add(72 * time.Hour))
	if len(due) != 0 {
		t.Fatalf("ran without catch-up: %v", times(due))
	}
	if len(missed) != 1 || missed[0].Count != 3 || missed[0].CaughtUp ||
		!missed[0].First.Equal(time.Date(2026, 12, 4, 2, 0, 0, 0, time.UTC)) || !missed[0].Last.Equal(time.Date(2026, 12, 6, 2, 0, 0, 0, time.UTC)) {
		t.Fatalf("missed = %+v", missed)
	}
	if !p.NextFire("d").Equal(time.Date(2026, 12, 7, 2, 0, 0, 0, time.UTC)) {
		t.Fatalf("next = %v", p.NextFire("d"))
	}
}

func TestPlannerLargeJumpCatchUpOn(t *testing.T) {
	p := NewPlanner([]PlanJob{{ID: "d", Schedule: daily{2, 0}, CatchUp: true}}, base, nil)
	due, missed := p.Step(base.Add(72 * time.Hour))
	if !eq(times(due), []string{"d@02:00:00+catchup"}) || len(missed) != 1 || !missed[0].CaughtUp {
		t.Fatalf("got %v %+v", times(due), missed)
	}
	if !due[0].Scheduled.Equal(time.Date(2026, 12, 6, 2, 0, 0, 0, time.UTC)) {
		t.Fatalf("catch-up scheduled %v, want the latest missed", due[0].Scheduled)
	}
	if due, _ := p.Step(base.Add(72*time.Hour + time.Minute)); len(due) != 0 {
		t.Fatalf("caught up twice: %v", times(due))
	}
}

func TestPlannerMissedAndOnTimeCoalesce(t *testing.T) {
	p := NewPlanner([]PlanJob{{ID: "m", Schedule: every(time.Minute)}}, base, nil)
	due, missed := p.Step(base.Add(time.Hour)) // 60 fires; only the last ~5 are on time
	if len(due) != 5 || len(missed) != 1 || missed[0].Count != 55 || !missed[0].CaughtUp {
		t.Fatalf("due %v missed %+v", times(due), missed)
	}
}

func TestPlannerMaxBurst(t *testing.T) {
	p := NewPlanner([]PlanJob{{ID: "s", Schedule: every(time.Second)}}, base, nil)
	p.MaxBurst = 10
	due, missed := p.Step(base.Add(time.Minute))
	if len(due) != 10 || len(missed) != 1 || missed[0].Count != 51 { // 10:00:30 .. 10:01:30 inclusive
		t.Fatalf("due %d missed %+v", len(due), missed)
	}
	if !due[9].Scheduled.Equal(base.Add(time.Minute).Truncate(time.Second)) {
		t.Fatalf("burst should keep the newest fires, last = %v", due[9].Scheduled)
	}
}

func TestPlannerBackwardJumpNoDoubleFire(t *testing.T) {
	start := time.Date(2026, 12, 3, 10, 59, 30, 0, time.UTC)
	p := NewPlanner([]PlanJob{{ID: "h", Schedule: every(time.Hour)}, {ID: "m", Schedule: every(time.Minute)}}, start, nil)
	due, _ := p.Step(time.Date(2026, 12, 3, 11, 0, 1, 0, time.UTC))
	if len(due) != 2 { // h@11:00 and m@11:00
		t.Fatalf("got %v", times(due))
	}
	// Clock steps back 30 minutes (NTP correction): nothing that already ran runs again.
	for _, at := range []time.Time{
		time.Date(2026, 12, 3, 10, 30, 0, 0, time.UTC),
		time.Date(2026, 12, 3, 10, 45, 0, 0, time.UTC),
		time.Date(2026, 12, 3, 11, 0, 30, 0, time.UTC),
	} {
		if due, missed := p.Step(at); len(due) != 0 || len(missed) != 0 {
			t.Fatalf("at %v: due %v missed %v", at, times(due), missed)
		}
	}
	due, _ = p.Step(time.Date(2026, 12, 3, 11, 1, 0, 0, time.UTC))
	if !eq(times(due), []string{"m@11:01:00"}) {
		t.Fatalf("after catching up with the clock: %v", times(due))
	}
}

func TestPlannerLargeBackwardJumpResets(t *testing.T) {
	future := time.Date(2027, 6, 1, 0, 0, 30, 0, time.UTC) // clock was wildly wrong
	p := NewPlanner([]PlanJob{{ID: "m", Schedule: every(time.Minute)}}, future, nil)
	p.Step(future.Add(30 * time.Second))
	due, _ := p.Step(base) // corrected back to December
	if len(due) != 0 {
		t.Fatalf("got %v", times(due))
	}
	due, _ = p.Step(base.Add(30 * time.Second))
	if !eq(times(due), []string{"m@10:01:00"}) {
		t.Fatalf("job stalled after reset: %v", times(due))
	}
}

func TestPlannerHistoryAcrossRestart(t *testing.T) {
	// Last run at 10:00:00; agent restarts at 10:00:30: 10:00 must not run again.
	last := map[string]time.Time{"m": time.Date(2026, 12, 3, 10, 0, 0, 0, time.UTC)}
	start := time.Date(2026, 12, 3, 10, 0, 0, 500e6, time.UTC)
	p := NewPlanner([]PlanJob{{ID: "m", Schedule: every(time.Minute)}}, start, last)
	if due, _ := p.Step(start); len(due) != 0 {
		t.Fatalf("double fire after restart: %v", times(due))
	}
	// Daily job down for 2 days with catch-up: one catch-up run on start.
	last = map[string]time.Time{"d": time.Date(2026, 12, 1, 2, 0, 0, 0, time.UTC)}
	p = NewPlanner([]PlanJob{{ID: "d", Schedule: daily{2, 0}, CatchUp: true}}, base, last)
	due, missed := p.Step(base)
	if !eq(times(due), []string{"d@02:00:00+catchup"}) || missed[0].Count != 2 {
		t.Fatalf("got %v %+v", times(due), missed)
	}
	// Same without catch-up: the downtime is reported, not run.
	p = NewPlanner([]PlanJob{{ID: "d", Schedule: daily{2, 0}}}, base, last)
	due, missed = p.Step(base)
	if len(due) != 0 || len(missed) != 1 || missed[0].CaughtUp {
		t.Fatalf("got %v %+v", times(due), missed)
	}
}

func TestPlannerNeverAndNil(t *testing.T) {
	p := NewPlanner([]PlanJob{{ID: "n", Schedule: never{}}, {ID: "r"}}, base, nil)
	if due, _ := p.Step(base.Add(24 * time.Hour)); len(due) != 0 || !p.NextWake().IsZero() {
		t.Fatal("never-firing jobs fired")
	}
}

// fakeClock: After channels fire when Advance passes their deadline.
type fakeClock struct {
	mu      sync.Mutex
	now     time.Time
	waiters []fakeWaiter
	newWait chan struct{}
}

type fakeWaiter struct {
	at time.Time
	ch chan time.Time
}

func newFakeClock(t time.Time) *fakeClock {
	return &fakeClock{now: t, newWait: make(chan struct{}, 100)}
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
	c.newWait <- struct{}{}
	return ch
}

// waitBlocked waits until the loop is sleeping on the clock.
func (c *fakeClock) waitBlocked(t *testing.T) {
	t.Helper()
	select {
	case <-c.newWait:
	case <-time.After(5 * time.Second):
		t.Fatal("scheduler loop did not sleep")
	}
}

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

type fakeExec struct {
	mu    sync.Mutex
	calls []string
}

func (f *fakeExec) Run(ctx context.Context, s executor.Spec, scheduled time.Time) api.Run {
	f.mu.Lock()
	f.calls = append(f.calls, s.JobID+"@"+scheduled.UTC().Format("15:04:05"))
	f.mu.Unlock()
	return api.Run{ID: s.JobID + scheduled.String(), JobID: s.JobID, Scheduled: scheduled, Status: api.RunSucceeded, Attempt: 1}
}

func (f *fakeExec) snapshot() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.calls...)
}

func TestSchedulerLoop(t *testing.T) {
	clk := newFakeClock(base)
	fx := &fakeExec{}
	var mu sync.Mutex
	var records []api.Run
	rebootState := filepath.Join(t.TempDir(), "boot")
	s := &Scheduler{
		Jobs: []Job{
			{ID: "m", Schedule: every(time.Minute), Spec: executor.Spec{JobID: "m"}},
			{ID: "boot", Reboot: true, Spec: executor.Spec{JobID: "boot"}},
			{ID: "d", Schedule: daily{2, 0}, Spec: executor.Spec{JobID: "d"}},
		},
		Exec:      fx,
		Clock:     clk,
		Host:      "h",
		Record:    func(r api.Run) { mu.Lock(); records = append(records, r); mu.Unlock() },
		RunReboot: RebootOnce(rebootState, func() (string, error) { return "boot-1", nil }),
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error)
	go func() { done <- s.Run(ctx) }()

	clk.waitBlocked(t)
	clk.Set(base.Add(30 * time.Second)) // 10:01:00
	clk.waitBlocked(t)
	clk.Set(base.Add(90 * time.Second)) // 10:02:00
	clk.waitBlocked(t)
	clk.Set(base.Add(25 * time.Hour)) // suspended a day: d@02:00 missed, m mostly missed
	clk.waitBlocked(t)
	cancel()
	if err := <-done; err != context.Canceled {
		t.Fatal(err)
	}
	calls := strings.Join(fx.snapshot(), ",")
	for _, want := range []string{"boot@10:00:30", "m@10:01:00", "m@10:02:00", "m@11:00:00"} {
		if !strings.Contains(calls, want) {
			t.Errorf("calls %s missing %s", calls, want)
		}
	}
	if strings.Contains(calls, "d@") {
		t.Errorf("missed daily ran without catch-up: %s", calls)
	}
	mu.Lock()
	var skipped []api.Run
	for _, r := range records {
		if r.Status == api.RunSkipped {
			skipped = append(skipped, r)
		}
	}
	mu.Unlock()
	if len(skipped) != 1 || skipped[0].JobID != "d" || !strings.Contains(skipped[0].Reason, "catchup=true") || skipped[0].Host != "h" {
		t.Fatalf("skipped records = %+v", skipped)
	}

	// Second start in the same boot: @reboot does not run again.
	fx2 := &fakeExec{}
	s2 := &Scheduler{Jobs: s.Jobs[1:2], Exec: fx2, Clock: newFakeClock(base), RunReboot: s.RunReboot}
	ctx2, cancel2 := context.WithCancel(context.Background())
	cancel2()
	s2.Run(ctx2)
	if len(fx2.snapshot()) != 0 {
		t.Fatalf("@reboot ran twice in one boot: %v", fx2.snapshot())
	}
}

type slowExec struct{ started chan struct{} }

func (e slowExec) Run(ctx context.Context, s executor.Spec, scheduled time.Time) api.Run {
	close(e.started)
	<-ctx.Done()
	return api.Run{ID: "x", JobID: s.JobID, Status: api.RunFailed, Reason: "canceled"}
}

func TestSchedulerShutdownCancelsAfterGrace(t *testing.T) {
	ex := slowExec{started: make(chan struct{})}
	var got api.Run
	s := &Scheduler{
		Jobs:          []Job{{ID: "b", Reboot: true, Spec: executor.Spec{JobID: "b"}}},
		Exec:          ex,
		Clock:         newFakeClock(base),
		ShutdownGrace: 50 * time.Millisecond,
		Record:        func(r api.Run) { got = r },
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { s.Run(ctx); close(done) }()
	<-ex.started
	cancel()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("shutdown hung")
	}
	if got.Status != api.RunFailed {
		t.Fatalf("running job not recorded: %+v", got)
	}
}

func TestParseOptions(t *testing.T) {
	o, w := ParseOptions(map[string]string{
		"name": "nightly-db", "retries": "3", "backoff": "30s", "timeout": "2h", "lock": "false", "catchup": "true",
		"expect.file": "/backups/db-*.sql.gz", "expect.minsize": "1MB", "alert": "slack:#ops", "late": "15m", "colour": "x",
	})
	if o.Name != "nightly-db" || o.Retries != 3 || o.Backoff != 30*time.Second || o.Timeout != 2*time.Hour || o.Lock || !o.CatchUp || len(o.Expect) != 2 {
		t.Fatalf("%+v", o)
	}
	if len(w) != 1 || !strings.Contains(w[0], "colour") {
		t.Fatalf("warnings %v", w)
	}
	o, w = ParseOptions(map[string]string{"retries": "lots", "timeout": "soon", "lock": "maybe"})
	if o.Retries != 0 || o.Timeout != 0 || !o.Lock || len(w) != 3 {
		t.Fatalf("%+v %v", o, w)
	}
	s := o.Apply(executor.Spec{Command: "x"})
	if !s.Lock || s.Command != "x" {
		t.Fatalf("%+v", s)
	}
}

func TestProgramAndDeriveName(t *testing.T) {
	tests := map[string]string{
		"/usr/local/bin/backup.sh":                                  "backup.sh",
		"cd /srv/app && php artisan schedule:run >> /dev/null 2>&1": "php",
		"FOO=1 timeout 60 /opt/x/run --flag":                        "run",
		"sudo -u www-data /usr/bin/python3 /opt/job.py":             "python3",
		"bash -c 'echo hi'":                                         "echo",
		"":                                                          "job",
	}
	for in, want := range tests {
		if got := Program(in); got != want {
			t.Errorf("Program(%q) = %q, want %q", in, got, want)
		}
	}
	a, b := DeriveName("", "0 2 * * *", "/usr/local/bin/backup.sh"), DeriveName("", "0 3 * * *", "/usr/local/bin/backup.sh")
	if a == b || !strings.HasPrefix(a, "backup.sh-") || a != DeriveName("", "0 2 * * *", "/usr/local/bin/backup.sh") {
		t.Fatalf("%s %s", a, b)
	}
}

func TestRebootOnceWithoutBootID(t *testing.T) {
	f := RebootOnce(filepath.Join(t.TempDir(), "b"), func() (string, error) { return "", os.ErrNotExist })
	if !f() || !f() {
		t.Fatal("without a boot ID @reboot should run on every start")
	}
}

func TestSchedulerReload(t *testing.T) {
	clk := newFakeClock(base)
	fx := &fakeExec{}
	s := &Scheduler{
		Jobs:  []Job{{ID: "m", Schedule: every(time.Minute), Spec: executor.Spec{JobID: "m"}}},
		Exec:  fx,
		Clock: clk,
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error)
	go func() { done <- s.Run(ctx) }()
	clk.waitBlocked(t)
	clk.Set(base.Add(30 * time.Second)) // m@10:01:00
	clk.waitBlocked(t)
	// Reload within the same minute, adding a job: m@10:01 must not fire again.
	if err := s.Reload(ctx, []Job{
		{ID: "m", Schedule: every(time.Minute), Spec: executor.Spec{JobID: "m"}},
		{ID: "n", Schedule: every(time.Minute), Spec: executor.Spec{JobID: "n"}},
	}); err != nil {
		t.Fatal(err)
	}
	clk.waitBlocked(t)
	clk.Set(base.Add(90 * time.Second)) // 10:02:00
	clk.waitBlocked(t)
	cancel()
	<-done
	calls := fx.snapshot()
	sort.Strings(calls)
	// n is new and the clock sits exactly on 10:01:00, so it fires then too; m does not repeat.
	if got := strings.Join(calls, ","); got != "m@10:01:00,m@10:02:00,n@10:01:00,n@10:02:00" {
		t.Fatalf("calls = %s", got)
	}
}
