package controlplane

import (
	"context"
	"strings"
	"testing"
	"time"

	"tick/api"
)

type engineFixture struct {
	store *MemStore
	rec   *recorder
	eng   *Engine
	clock *fakeClock
}

func newEngineFixture(t *testing.T, jobs ...api.JobSpec) *engineFixture {
	t.Helper()
	clock := &fakeClock{t: t0}
	f := &engineFixture{store: NewMemStore(clock.Now), rec: &recorder{}, clock: clock}
	f.eng = NewEngine(EngineConfig{Store: f.store, Scheduler: everySched, Notifier: f.rec, Clock: clock})
	if len(jobs) > 0 {
		if _, err := f.store.UpsertJobsDiff(jobs[0].Host, jobs, t0); err != nil {
			t.Fatal(err)
		}
	}
	return f
}

func (f *engineFixture) eval(t *testing.T, at time.Time) {
	t.Helper()
	if err := f.eng.Evaluate(context.Background(), at); err != nil {
		t.Fatalf("Evaluate(%v): %v", at, err)
	}
}

func (f *engineFixture) put(t *testing.T, r api.Run) {
	t.Helper()
	if err := f.store.PutRun(r); err != nil {
		t.Fatal(err)
	}
	if err := f.eng.ObserveRun(context.Background(), r); err != nil {
		t.Fatal(err)
	}
}

func (f *engineFixture) open(t *testing.T) map[api.AlertKind]api.Alert {
	t.Helper()
	as, err := f.store.Alerts(true)
	if err != nil {
		t.Fatal(err)
	}
	m := map[api.AlertKind]api.Alert{}
	for _, a := range as {
		m[a.Kind] = a
	}
	return m
}

func hourly(ann map[string]string) api.JobSpec {
	return api.JobSpec{ID: "web1:backup", Host: "web1", Name: "backup", Schedule: "every 1h", Annotations: ann}
}

func succeeded(id string, start time.Time, d time.Duration) api.Run {
	return api.Run{ID: id, JobID: "web1:backup", Host: "web1", Scheduled: start, Started: start, Finished: start.Add(d), Status: api.RunSucceeded, Attempt: 1}
}

func TestMissedAlertLifecycle(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	// First seen 03:00 → expects 04:00, grace 5m.
	f.eval(t, t0.Add(time.Hour+5*time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatal("alert at exactly expected+grace")
	}
	f.eval(t, t0.Add(time.Hour+5*time.Minute+time.Second))
	a, ok := f.open(t)[api.AlertMissed]
	if !ok {
		t.Fatal("no missed alert after grace")
	}
	if !strings.Contains(a.Message, "2026-03-01T04:00:00Z") || !strings.Contains(a.Message, "never seen running") {
		t.Errorf("message = %q", a.Message)
	}
	// Dedupe: repeated evaluation (even past the next fire time) does not notify again.
	f.eval(t, t0.Add(90*time.Minute))
	f.eval(t, t0.Add(3*time.Hour))
	if n := f.rec.all(); len(n) != 1 || n[0].Event != EventOpened || n[0].Job.Name != "backup" {
		t.Fatalf("notifications = %+v", n)
	}
	// A successful run resolves it.
	f.put(t, succeeded("r1", t0.Add(3*time.Hour+10*time.Minute), time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatal("success did not resolve missed alert")
	}
	n := f.rec.all()
	if len(n) != 2 || n[1].Event != EventResolved || n[1].Alert.Kind != api.AlertMissed || n[1].Alert.Resolved.IsZero() {
		t.Fatalf("resolve notification = %+v", n)
	}
	// Next expected is 07:00 now; 06:50 is fine.
	f.eval(t, t0.Add(3*time.Hour+50*time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatal("re-alerted right after resolution")
	}
}

func TestMissedRespectsLateAnnotation(t *testing.T) {
	f := newEngineFixture(t, hourly(map[string]string{"late": "30m"}))
	f.eval(t, t0.Add(time.Hour+20*time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatal("alerted inside late= window")
	}
	f.eval(t, t0.Add(time.Hour+31*time.Minute))
	if _, ok := f.open(t)[api.AlertMissed]; !ok {
		t.Fatal("no missed alert after late= window")
	}
	if g := f.eng.Grace(hourly(map[string]string{"late": "garbage"})); g != DefaultGrace {
		t.Errorf("invalid late= should fall back to default, got %v", g)
	}
}

func TestMissedUsesScheduledTimeNotStart(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	// Agent clock 2s fast: started before the fire time it answers.
	r := succeeded("r1", t0.Add(time.Hour-2*time.Second), time.Minute)
	r.Scheduled = t0.Add(time.Hour)
	f.put(t, r)
	f.eval(t, t0.Add(time.Hour+30*time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatalf("false missed alert: %+v", f.open(t))
	}
	next, _ := f.eng.NextExpected(JobRecord{Spec: hourly(nil), ScheduleChanged: t0})
	if !next.Equal(t0.Add(2 * time.Hour)) {
		t.Errorf("NextExpected = %v", next)
	}
}

func TestMissedBaselineMovesOnScheduleChange(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	f.eval(t, t0.Add(2*time.Hour))
	if _, ok := f.open(t)[api.AlertMissed]; !ok {
		t.Fatal("expected missed alert")
	}
	// Schedule changes at 05:00 to every 4h: the stale missed alert resolves and the
	// baseline restarts from the change (next expected 08:00).
	j := hourly(nil)
	j.Schedule = "every 4h"
	d, err := f.store.UpsertJobsDiff("web1", []api.JobSpec{j}, t0.Add(2*time.Hour))
	if err != nil || len(d.Changed) != 1 {
		t.Fatal(d, err)
	}
	if err := f.eng.ScheduleChanged(context.Background(), j, t0.Add(2*time.Hour)); err != nil {
		t.Fatal(err)
	}
	if len(f.open(t)) != 0 {
		t.Fatal("schedule change did not resolve missed alert")
	}
	f.eval(t, t0.Add(5*time.Hour+4*time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatal("alerted before new expected time + grace")
	}
	f.eval(t, t0.Add(5*time.Hour+6*time.Minute))
	if len(f.open(t)) != 1 {
		t.Fatal("no alert after new expected time + grace")
	}
}

func TestUnschedulableJobsAreSkipped(t *testing.T) {
	f := newEngineFixture(t,
		api.JobSpec{ID: "a", Host: "h", Schedule: "@reboot"},
		api.JobSpec{ID: "b", Host: "h", Schedule: "not a schedule"},
		api.JobSpec{ID: "c", Host: "h", Schedule: ""},
	)
	f.eval(t, t0.Add(48*time.Hour))
	f.eval(t, t0.Add(49*time.Hour))
	if len(f.open(t)) != 0 || len(f.rec.all()) != 0 {
		t.Fatal("alerts for unschedulable jobs")
	}
}

func TestFailedAlerts(t *testing.T) {
	for _, tc := range []struct {
		name string
		run  func(api.Run) api.Run
		want string
	}{
		{"exit code", func(r api.Run) api.Run {
			r.Status, r.ExitCode, r.Reason = api.RunFailed, 2, "pg_dump: connection refused"
			return r
		}, "exit code 2; pg_dump: connection refused"},
		{"timeout", func(r api.Run) api.Run { r.Status = api.RunTimedOut; return r }, "timed out"},
		{"assertion", func(r api.Run) api.Run {
			r.Assertions = []api.AssertionResult{{Key: "expect.minsize", OK: false, Detail: "0 B < 1MB"}, {Key: "expect.file", OK: true}}
			return r
		}, "assertions failed: expect.minsize: 0 B < 1MB"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := newEngineFixture(t, hourly(nil))
			r := tc.run(succeeded("r1", t0.Add(time.Hour), time.Minute))
			f.put(t, r)
			a, ok := f.open(t)[api.AlertFailed]
			if !ok || !strings.Contains(a.Message, tc.want) {
				t.Fatalf("alert = %+v, want message containing %q", a, tc.want)
			}
			// A second failure (next run) is deduped.
			r2 := tc.run(succeeded("r2", t0.Add(2*time.Hour), time.Minute))
			f.put(t, r2)
			if n := f.rec.all(); len(n) != 1 {
				t.Fatalf("notifications = %d, want 1", len(n))
			}
			f.put(t, succeeded("r3", t0.Add(3*time.Hour), time.Minute))
			if len(f.open(t)) != 0 {
				t.Fatal("success did not resolve")
			}
		})
	}
}

func TestObservedResolvesOnlyMissed(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	fail := succeeded("r1", t0.Add(10*time.Minute), time.Minute)
	fail.Status = api.RunFailed
	f.put(t, fail)
	f.eval(t, t0.Add(3*time.Hour))
	if len(f.open(t)) != 2 {
		t.Fatalf("want failed+missed, got %+v", f.open(t))
	}
	obs := api.Run{ID: "o1", JobID: "web1:backup", Host: "web1", Started: t0.Add(3 * time.Hour), Status: api.RunObserved}
	f.put(t, obs)
	open := f.open(t)
	if _, ok := open[api.AlertMissed]; ok || len(open) != 1 {
		t.Fatalf("after observed: %+v", open)
	}
}

func TestStaleEventDoesNotAlert(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	f.put(t, succeeded("new", t0.Add(2*time.Hour), time.Minute))
	old := succeeded("old", t0.Add(time.Hour), time.Minute)
	old.Status = api.RunFailed
	f.put(t, old) // drained from a spool after the newer success
	if len(f.open(t)) != 0 {
		t.Fatalf("stale failure alerted: %+v", f.open(t))
	}
	if runs, _ := f.store.Runs("web1:backup", time.Time{}, 0); len(runs) != 2 {
		t.Fatal("stale run not kept in history")
	}
}

func TestTooLongTimeoutAnnotation(t *testing.T) {
	f := newEngineFixture(t, hourly(map[string]string{"timeout": "10m"}))
	start := t0.Add(time.Hour)
	f.put(t, api.Run{ID: "r1", JobID: "web1:backup", Host: "web1", Scheduled: start, Started: start, Status: api.RunStarted})
	f.eval(t, start.Add(10*time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatal("too_long at exactly the timeout")
	}
	f.eval(t, start.Add(11*time.Minute))
	a, ok := f.open(t)[api.AlertTooLong]
	if !ok || !strings.Contains(a.Message, "timeout=10m0s") {
		t.Fatalf("alert = %+v", a)
	}
	// Finishing successfully resolves it.
	f.put(t, succeeded("r1", start, 12*time.Minute))
	if len(f.open(t)) != 0 {
		t.Fatal("not resolved")
	}
}

func TestTooLongP95(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	for i := 0; i < 4; i++ {
		f.put(t, succeeded(string(rune('a'+i)), t0.Add(time.Duration(i)*time.Hour), time.Duration(i+1)*time.Minute))
	}
	start := t0.Add(10 * time.Hour)
	f.put(t, api.Run{ID: "s", JobID: "web1:backup", Host: "web1", Scheduled: start, Started: start, Status: api.RunStarted})
	f.eval(t, start.Add(time.Hour))
	if _, ok := f.open(t)[api.AlertTooLong]; ok {
		t.Fatal("too_long with fewer than MinSamples successes")
	}

	f = newEngineFixture(t, hourly(nil))
	for i := 0; i < 5; i++ { // durations 1..5m: p95 = 5m, threshold 15m
		f.put(t, succeeded(string(rune('a'+i)), t0.Add(time.Duration(i)*time.Hour), time.Duration(i+1)*time.Minute))
	}
	f.put(t, api.Run{ID: "s", JobID: "web1:backup", Host: "web1", Scheduled: start, Started: start, Status: api.RunStarted})
	f.eval(t, start.Add(14*time.Minute))
	if _, ok := f.open(t)[api.AlertTooLong]; ok {
		t.Fatal("too_long below 3x p95")
	}
	f.eval(t, start.Add(16*time.Minute))
	a, ok := f.open(t)[api.AlertTooLong]
	if !ok || !strings.Contains(a.Message, "3× p95 5m0s") {
		t.Fatalf("alert = %+v", a)
	}
}

func TestJobRemovedResolves(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	f.eval(t, t0.Add(3*time.Hour))
	if err := f.eng.JobRemoved(context.Background(), hourly(nil), t0.Add(4*time.Hour)); err != nil {
		t.Fatal(err)
	}
	if len(f.open(t)) != 0 {
		t.Fatal("removed job still alerting")
	}
}

func TestNotifierErrorDoesNotFailIngest(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	f.rec.err = context.DeadlineExceeded
	f.eval(t, t0.Add(3*time.Hour))
	if len(f.open(t)) != 1 {
		t.Fatal("alert not stored when delivery fails")
	}
}

func TestEvaluateHonoursContext(t *testing.T) {
	f := newEngineFixture(t, hourly(nil))
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := f.eng.Evaluate(ctx, t0.Add(3*time.Hour)); err == nil {
		t.Fatal("Evaluate ignored a cancelled context")
	}
}

func TestP95(t *testing.T) {
	ms := func(xs ...int) []time.Duration {
		var out []time.Duration
		for _, x := range xs {
			out = append(out, time.Duration(x)*time.Millisecond)
		}
		return out
	}
	for _, tc := range []struct {
		in   []time.Duration
		want time.Duration
	}{
		{ms(7), 7 * time.Millisecond},
		{ms(5, 1, 3, 2, 4), 5 * time.Millisecond},
		{ms(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 100), 19 * time.Millisecond},
	} {
		if got := P95(tc.in); got != tc.want {
			t.Errorf("P95(%v) = %v, want %v", tc.in, got, tc.want)
		}
	}
}

func TestParseDuration(t *testing.T) {
	for _, tc := range []struct {
		in   string
		want time.Duration
		ok   bool
	}{
		{"15m", 15 * time.Minute, true},
		{"2h30m", 150 * time.Minute, true},
		{"1d", 24 * time.Hour, true},
		{"1d12h", 36 * time.Hour, true},
		{" 25h ", 25 * time.Hour, true},
		{"xd", 0, false},
		{"1d1x", 0, false},
		{"soon", 0, false},
	} {
		got, err := ParseDuration(tc.in)
		if (err == nil) != tc.ok || (tc.ok && got != tc.want) {
			t.Errorf("ParseDuration(%q) = %v, %v", tc.in, got, err)
		}
	}
}
