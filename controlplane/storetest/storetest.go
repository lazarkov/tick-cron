// Package storetest is a conformance suite every controlplane.Store implementation must pass.
package storetest

import (
	"errors"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane"
)

// T0 is the fixed reference time used by the suite.
var T0 = time.Date(2026, 1, 2, 3, 0, 0, 0, time.UTC)

// cases are the suite's checks, in order.
var cases = []struct {
	name string
	fn   func(testing.TB, controlplane.Store)
}{
	{"UpsertDiff", testUpsertDiff},
	{"UpsertConflict", testUpsertConflict},
	{"ScheduleChangedTimestamp", testScheduleChangedTimestamp},
	{"LegacyUpsertJobs", testLegacyUpsert},
	{"PingToken", testPingToken},
	{"RunsOrderingAndLimits", testRuns},
	{"RunNoRegression", testRunNoRegression},
	{"RunValidation", testRunValidation},
	{"Durations", testDurations},
	{"AlertDedupeResolve", testAlerts},
	{"Audit", testAudit},
	{"HostTokens", testTokens},
}

// Run runs the suite. newStore must return a fresh, empty store for each call.
func Run(t *testing.T, newStore func(t *testing.T) controlplane.Store) {
	t.Helper()
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			s := newStore(t)
			t.Cleanup(func() { s.Close() })
			tc.fn(t, s)
		})
	}
}

func job(host, id, sched string) api.JobSpec {
	return api.JobSpec{ID: id, Host: host, Name: id, Schedule: sched, Command: "/bin/" + id, Source: "/etc/crontab:1"}
}

func must(t testing.TB, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func ids(js []api.JobSpec) []string {
	var out []string
	for _, j := range js {
		out = append(out, j.ID)
	}
	return out
}

func eq(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func testUpsertDiff(t testing.TB, s controlplane.Store) {
	a, b, c := job("h1", "a", "* * * * *"), job("h1", "b", "0 * * * *"), job("h1", "c", "@daily")
	a.Annotations = map[string]string{"late": "10m"}
	d, err := s.UpsertJobsDiff("h1", []api.JobSpec{c, a, b}, T0)
	must(t, err)
	if !eq(ids(d.Added), []string{"a", "b", "c"}) || len(d.Removed)+len(d.Changed) != 0 {
		t.Fatalf("first push diff = %+v", d)
	}
	// Same push again: no diff.
	d, err = s.UpsertJobsDiff("h1", []api.JobSpec{a, b, c}, T0.Add(time.Minute))
	must(t, err)
	if len(d.Added)+len(d.Removed)+len(d.Changed) != 0 {
		t.Fatalf("idempotent push diff = %+v", d)
	}
	// Change b's schedule, change a's annotations, drop c, add e.
	b2 := b
	b2.Schedule = "*/5 * * * *"
	a2 := a
	a2.Annotations = map[string]string{"late": "20m"}
	e := job("h1", "e", "@hourly")
	d, err = s.UpsertJobsDiff("h1", []api.JobSpec{a2, b2, e}, T0.Add(2*time.Minute))
	must(t, err)
	if !eq(ids(d.Added), []string{"e"}) || !eq(ids(d.Removed), []string{"c"}) || len(d.Changed) != 2 {
		t.Fatalf("diff = %+v", d)
	}
	if d.Changed[0].New.ID != "a" || d.Changed[0].Old.Annotations["late"] != "10m" || d.Changed[0].New.Annotations["late"] != "20m" {
		t.Errorf("changed[0] = %+v", d.Changed[0])
	}
	if d.Changed[1].Old.Schedule != "0 * * * *" || d.Changed[1].New.Schedule != "*/5 * * * *" {
		t.Errorf("changed[1] = %+v", d.Changed[1])
	}
	jobs, err := s.Jobs()
	must(t, err)
	if !eq(ids(jobs), []string{"a", "b", "e"}) {
		t.Fatalf("jobs = %v", ids(jobs))
	}
	if jobs[0].Annotations["late"] != "20m" || jobs[1].Schedule != "*/5 * * * *" {
		t.Errorf("stored jobs not updated: %+v", jobs)
	}
	// Other hosts are untouched by h1's push.
	_, err = s.UpsertJobsDiff("h2", []api.JobSpec{job("h2", "x", "@daily")}, T0)
	must(t, err)
	_, err = s.UpsertJobsDiff("h1", nil, T0.Add(3*time.Minute))
	must(t, err)
	jobs, _ = s.Jobs()
	if !eq(ids(jobs), []string{"x"}) {
		t.Fatalf("after empty h1 push jobs = %v", ids(jobs))
	}
}

func testUpsertConflict(t testing.TB, s controlplane.Store) {
	_, err := s.UpsertJobsDiff("h1", []api.JobSpec{job("h1", "a", "@daily")}, T0)
	must(t, err)
	_, err = s.UpsertJobsDiff("h2", []api.JobSpec{job("h2", "b", "@daily"), job("h2", "a", "@daily")}, T0)
	if !errors.Is(err, controlplane.ErrConflict) {
		t.Fatalf("err = %v, want ErrConflict", err)
	}
	jobs, _ := s.Jobs()
	if !eq(ids(jobs), []string{"a"}) || jobs[0].Host != "h1" {
		t.Fatalf("conflicting push must not partially apply: %+v", jobs)
	}
}

func testScheduleChangedTimestamp(t testing.TB, s controlplane.Store) {
	a := job("h1", "a", "@daily")
	_, err := s.UpsertJobsDiff("h1", []api.JobSpec{a}, T0)
	must(t, err)
	a.Command = "/bin/other"
	_, err = s.UpsertJobsDiff("h1", []api.JobSpec{a}, T0.Add(time.Hour))
	must(t, err)
	r, ok, err := s.Job("a")
	must(t, err)
	if !ok || !r.FirstSeen.Equal(T0) || !r.ScheduleChanged.Equal(T0) {
		t.Fatalf("command change must not move timestamps: %+v", r)
	}
	a.Schedule = "@hourly"
	_, err = s.UpsertJobsDiff("h1", []api.JobSpec{a}, T0.Add(2*time.Hour))
	must(t, err)
	r, _, _ = s.Job("a")
	if !r.FirstSeen.Equal(T0) || !r.ScheduleChanged.Equal(T0.Add(2*time.Hour)) {
		t.Fatalf("schedule change timestamps: %+v", r)
	}
	recs, err := s.JobRecords()
	must(t, err)
	if len(recs) != 1 || recs[0].Spec.Schedule != "@hourly" || !recs[0].FirstSeen.Equal(T0) || !recs[0].ScheduleChanged.Equal(T0.Add(2*time.Hour)) {
		t.Fatalf("records = %+v", recs)
	}
	if _, ok, _ := s.Job("nope"); ok {
		t.Fatal("Job(nope) found")
	}
}

func testLegacyUpsert(t testing.TB, s controlplane.Store) {
	added, removed, changed, err := s.UpsertJobs("h1", []api.JobSpec{job("h1", "a", "@daily")})
	must(t, err)
	if len(added) != 1 || len(removed)+len(changed) != 0 {
		t.Fatalf("got %v %v %v", added, removed, changed)
	}
	j := job("h1", "a", "@hourly")
	_, _, changed, err = s.UpsertJobs("h1", []api.JobSpec{j})
	must(t, err)
	if len(changed) != 1 || changed[0].Schedule != "@hourly" {
		t.Fatalf("changed = %+v", changed)
	}
}

func testPingToken(t testing.TB, s controlplane.Store) {
	a := job("gha", "deploy", "0 4 * * *")
	a.Annotations = map[string]string{"ping": "tok123"}
	_, err := s.UpsertJobsDiff("gha", []api.JobSpec{a, job("gha", "other", "@daily")}, T0)
	must(t, err)
	got, ok, err := s.JobByPingToken("tok123")
	must(t, err)
	if !ok || got.ID != "deploy" {
		t.Fatalf("JobByPingToken = %+v %v", got, ok)
	}
	if _, ok, _ := s.JobByPingToken("nope"); ok {
		t.Fatal("unknown token matched")
	}
	if _, ok, _ := s.JobByPingToken(""); ok {
		t.Fatal("empty token matched")
	}
}

func run(id, job string, started time.Time, st api.RunStatus) api.Run {
	r := api.Run{ID: id, JobID: job, Host: "h1", Scheduled: started, Started: started, Status: st, Attempt: 1}
	if st != api.RunStarted {
		r.Finished = started.Add(time.Minute)
	}
	return r
}

func testRuns(t testing.TB, s controlplane.Store) {
	for i := 0; i < 5; i++ {
		must(t, s.PutRun(run(string(rune('a'+i)), "j", T0.Add(time.Duration(i)*time.Hour), api.RunSucceeded)))
	}
	r := run("z", "other", T0, api.RunFailed)
	r.Assertions = []api.AssertionResult{{Key: "expect.file", OK: false, Detail: "missing"}}
	r.StdoutTail, r.StderrTail, r.ExitCode, r.Reason = "out", "err", 3, "exit 3"
	must(t, s.PutRun(r))

	all, err := s.Runs("j", time.Time{}, 0)
	must(t, err)
	if len(all) != 5 || all[0].ID != "e" || all[4].ID != "a" {
		t.Fatalf("runs newest first: %+v", all)
	}
	lim, _ := s.Runs("j", time.Time{}, 2)
	if len(lim) != 2 || lim[1].ID != "d" {
		t.Fatalf("limit: %+v", lim)
	}
	since, _ := s.Runs("j", T0.Add(3*time.Hour), 0)
	if len(since) != 2 {
		t.Fatalf("since: %+v", since)
	}
	last, ok, err := s.LastRun("j")
	must(t, err)
	if !ok || last.ID != "e" || !last.Started.Equal(T0.Add(4*time.Hour)) || !last.Finished.Equal(T0.Add(4*time.Hour+time.Minute)) {
		t.Fatalf("last = %+v", last)
	}
	if _, ok, _ := s.LastRun("none"); ok {
		t.Fatal("LastRun(none) found")
	}
	got, _, _ := s.LastRun("other")
	if got.ExitCode != 3 || got.Reason != "exit 3" || got.StdoutTail != "out" || got.StderrTail != "err" ||
		len(got.Assertions) != 1 || got.Assertions[0].Detail != "missing" || got.Status != api.RunFailed || got.Attempt != 1 {
		t.Fatalf("round trip = %+v", got)
	}
	// LastStartedRun
	must(t, s.PutRun(run("s1", "j", T0.Add(5*time.Hour), api.RunStarted)))
	sr, ok, _ := s.LastStartedRun("j")
	if !ok || sr.ID != "s1" || !sr.Finished.IsZero() {
		t.Fatalf("LastStartedRun = %+v %v", sr, ok)
	}
	if _, ok, _ := s.LastStartedRun("other"); ok {
		t.Fatal("LastStartedRun(other) found")
	}
}

func testRunNoRegression(t testing.TB, s controlplane.Store) {
	must(t, s.PutRun(run("r", "j", T0, api.RunStarted)))
	must(t, s.PutRun(run("r", "j", T0, api.RunSucceeded)))
	must(t, s.PutRun(run("r", "j", T0, api.RunStarted))) // late duplicate start
	got, _, _ := s.LastRun("j")
	if got.Status != api.RunSucceeded || got.Finished.IsZero() {
		t.Fatalf("regressed: %+v", got)
	}
	// Finished → finished (e.g. retried attempt result) replaces.
	f := run("r", "j", T0, api.RunFailed)
	must(t, s.PutRun(f))
	got, _, _ = s.LastRun("j")
	if got.Status != api.RunFailed {
		t.Fatalf("finished overwrite: %+v", got)
	}
}

func testRunValidation(t testing.TB, s controlplane.Store) {
	if err := s.PutRun(api.Run{JobID: "j"}); err == nil {
		t.Error("run without id accepted")
	}
	if err := s.PutRun(api.Run{ID: "x"}); err == nil {
		t.Error("run without job_id accepted")
	}
}

func testDurations(t testing.TB, s controlplane.Store) {
	for i := 0; i < 4; i++ {
		r := run(string(rune('a'+i)), "j", T0.Add(time.Duration(i)*time.Hour), api.RunSucceeded)
		r.Finished = r.Started.Add(time.Duration(i+1) * time.Second)
		must(t, s.PutRun(r))
	}
	must(t, s.PutRun(run("f", "j", T0.Add(10*time.Hour), api.RunFailed)))
	must(t, s.PutRun(run("s", "j", T0.Add(11*time.Hour), api.RunStarted)))
	ds, err := s.RecentDurations("j", 3)
	must(t, err)
	if len(ds) != 3 || ds[0] != 4*time.Second || ds[2] != 2*time.Second {
		t.Fatalf("durations = %v", ds)
	}
}

func testAlerts(t testing.TB, s controlplane.Store) {
	a1, existed, err := s.OpenAlert(api.Alert{JobID: "j", Kind: api.AlertFailed, Opened: T0, Message: "boom"})
	must(t, err)
	if existed || a1.ID == "" {
		t.Fatalf("first open: %+v existed=%v", a1, existed)
	}
	a2, existed, err := s.OpenAlert(api.Alert{JobID: "j", Kind: api.AlertFailed, Opened: T0.Add(time.Minute), Message: "again"})
	must(t, err)
	if !existed || a2.ID != a1.ID || a2.Message != "boom" || !a2.Opened.Equal(T0) {
		t.Fatalf("dedupe: %+v existed=%v", a2, existed)
	}
	m, _, err := s.OpenAlert(api.Alert{JobID: "j", Kind: api.AlertMissed, Opened: T0.Add(2 * time.Minute)})
	must(t, err)
	_, _, err = s.OpenAlert(api.Alert{JobID: "k", Kind: api.AlertFailed, Opened: T0.Add(3 * time.Minute)})
	must(t, err)

	open, _ := s.Alerts(true)
	if len(open) != 3 || open[0].JobID != "k" {
		t.Fatalf("open = %+v", open)
	}
	must(t, s.ResolveAlertKind("j", api.AlertMissed, T0.Add(time.Hour)))
	ja, _ := s.JobAlerts("j", true)
	if len(ja) != 1 || ja[0].Kind != api.AlertFailed {
		t.Fatalf("after kind resolve = %+v", ja)
	}
	must(t, s.ResolveAlerts("j", T0.Add(2*time.Hour)))
	open, _ = s.Alerts(true)
	if len(open) != 1 || open[0].JobID != "k" {
		t.Fatalf("after resolve = %+v", open)
	}
	all, _ := s.Alerts(false)
	if len(all) != 3 {
		t.Fatalf("all = %+v", all)
	}
	jall, _ := s.JobAlerts("j", false)
	for _, a := range jall {
		if a.Resolved.IsZero() {
			t.Errorf("unresolved: %+v", a)
		}
		if a.ID == m.ID && !a.Resolved.Equal(T0.Add(time.Hour)) {
			t.Errorf("missed resolved at %v", a.Resolved)
		}
	}
	// A new alert of a resolved kind opens fresh.
	a3, existed, _ := s.OpenAlert(api.Alert{JobID: "j", Kind: api.AlertFailed, Opened: T0.Add(3 * time.Hour)})
	if existed || a3.ID == a1.ID {
		t.Fatalf("reopen after resolve: %+v existed=%v", a3, existed)
	}
}

func testAudit(t testing.TB, s controlplane.Store) {
	must(t, s.Audit("h1", T0, "legacy"))
	must(t, s.AddAudit(api.AuditEntry{Host: "h2", At: T0.Add(time.Minute), Actor: "admin", JobID: "x", Action: "added", Message: "added x"}))
	must(t, s.AddAudit(api.AuditEntry{Host: "h1", At: T0.Add(2 * time.Minute), Actor: "host:h1", JobID: "a", Action: "removed", Message: "removed a"}))
	all, err := s.AuditLog("", 0)
	must(t, err)
	if len(all) != 3 || all[0].Message != "removed a" || all[2].Message != "legacy" || all[0].ID <= all[1].ID {
		t.Fatalf("audit = %+v", all)
	}
	h1, _ := s.AuditLog("h1", 1)
	if len(h1) != 1 || h1[0].Actor != "host:h1" || h1[0].JobID != "a" || h1[0].Action != "removed" || !h1[0].At.Equal(T0.Add(2*time.Minute)) {
		t.Fatalf("h1 audit = %+v", h1)
	}
}

func testTokens(t testing.TB, s controlplane.Store) {
	must(t, s.PutHostToken("web1", "hash1", T0))
	h, ok, err := s.HostByTokenHash("hash1")
	must(t, err)
	if !ok || h != "web1" {
		t.Fatalf("got %q %v", h, ok)
	}
	if _, ok, _ := s.HostByTokenHash("nope"); ok {
		t.Fatal("unknown hash matched")
	}
}
