package storetest

// The suite tests the stores; this tests the suite. Each mutant is the in-memory store with
// one deliberate bug, and the named check must catch it.

import (
	"errors"
	"fmt"
	"runtime"
	"sync"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane"
)

// recorder is a testing.TB that records failures; Fatal ends the check's goroutine.
type recorder struct {
	testing.TB // nil: methods not overridden here must not be called
	mu         sync.Mutex
	failures   []string
}

func (r *recorder) Helper() {}
func (r *recorder) fail(msg string) {
	r.mu.Lock()
	r.failures = append(r.failures, msg)
	r.mu.Unlock()
}
func (r *recorder) Error(args ...any)                 { r.fail(fmt.Sprint(args...)) }
func (r *recorder) Errorf(format string, args ...any) { r.fail(fmt.Sprintf(format, args...)) }
func (r *recorder) Fatal(args ...any)                 { r.fail(fmt.Sprint(args...)); runtime.Goexit() }
func (r *recorder) Fatalf(format string, args ...any) {
	r.fail(fmt.Sprintf(format, args...))
	runtime.Goexit()
}

// check runs one suite check against s and returns its failures.
func check(name string, s controlplane.Store) []string {
	for _, c := range cases {
		if c.name != name {
			continue
		}
		r := &recorder{}
		done := make(chan struct{})
		go func() { defer close(done); c.fn(r, s) }()
		<-done
		return r.failures
	}
	panic("no check " + name)
}

// mutant overrides single methods of a MemStore.
type mutant struct {
	*controlplane.MemStore
	upsert       func(host string, jobs []api.JobSpec, at time.Time) (controlplane.JobDiff, error)
	upsertLegacy func(host string, jobs []api.JobSpec) (a, r, c []api.JobSpec, err error)
	records      func() ([]controlplane.JobRecord, error)
	putRun       func(api.Run) error
	runs         func(job string, since time.Time, limit int) ([]api.Run, error)
	byPing       func(string) (api.JobSpec, bool, error)
	durations    func(string, int) ([]time.Duration, error)
	openAlert    func(api.Alert) (api.Alert, bool, error)
	auditLog     func(string, int) ([]api.AuditEntry, error)
	byToken      func(string) (string, bool, error)
	resolveKind  func(string, api.AlertKind, time.Time) error
	lastRun      func(string) (api.Run, bool, error)
}

func (m *mutant) ResolveAlertKind(j string, k api.AlertKind, at time.Time) error {
	if m.resolveKind != nil {
		return m.resolveKind(j, k, at)
	}
	return m.MemStore.ResolveAlertKind(j, k, at)
}
func (m *mutant) LastRun(j string) (api.Run, bool, error) {
	if m.lastRun != nil {
		return m.lastRun(j)
	}
	return m.MemStore.LastRun(j)
}

func (m *mutant) UpsertJobsDiff(h string, js []api.JobSpec, at time.Time) (controlplane.JobDiff, error) {
	if m.upsert != nil {
		return m.upsert(h, js, at)
	}
	return m.MemStore.UpsertJobsDiff(h, js, at)
}
func (m *mutant) UpsertJobs(h string, js []api.JobSpec) ([]api.JobSpec, []api.JobSpec, []api.JobSpec, error) {
	if m.upsertLegacy != nil {
		return m.upsertLegacy(h, js)
	}
	return m.MemStore.UpsertJobs(h, js)
}
func (m *mutant) JobRecords() ([]controlplane.JobRecord, error) {
	if m.records != nil {
		return m.records()
	}
	return m.MemStore.JobRecords()
}
func (m *mutant) PutRun(r api.Run) error {
	if m.putRun != nil {
		return m.putRun(r)
	}
	return m.MemStore.PutRun(r)
}
func (m *mutant) Runs(j string, since time.Time, limit int) ([]api.Run, error) {
	if m.runs != nil {
		return m.runs(j, since, limit)
	}
	return m.MemStore.Runs(j, since, limit)
}
func (m *mutant) JobByPingToken(t string) (api.JobSpec, bool, error) {
	if m.byPing != nil {
		return m.byPing(t)
	}
	return m.MemStore.JobByPingToken(t)
}
func (m *mutant) RecentDurations(j string, n int) ([]time.Duration, error) {
	if m.durations != nil {
		return m.durations(j, n)
	}
	return m.MemStore.RecentDurations(j, n)
}
func (m *mutant) OpenAlert(a api.Alert) (api.Alert, bool, error) {
	if m.openAlert != nil {
		return m.openAlert(a)
	}
	return m.MemStore.OpenAlert(a)
}
func (m *mutant) AuditLog(h string, n int) ([]api.AuditEntry, error) {
	if m.auditLog != nil {
		return m.auditLog(h, n)
	}
	return m.MemStore.AuditLog(h, n)
}
func (m *mutant) HostByTokenHash(h string) (string, bool, error) {
	if m.byToken != nil {
		return m.byToken(h)
	}
	return m.MemStore.HostByTokenHash(h)
}

func TestSuiteCatchesBrokenStores(t *testing.T) {
	errBroken := errors.New("broken")
	mutants := []struct {
		check, bug string
		mutate     func(m *mutant)
	}{
		{"UpsertDiff", "reports no diff", func(m *mutant) {
			m.upsert = func(h string, js []api.JobSpec, at time.Time) (controlplane.JobDiff, error) {
				_, err := m.MemStore.UpsertJobsDiff(h, js, at)
				return controlplane.JobDiff{}, err
			}
		}},
		{"UpsertDiff", "fails", func(m *mutant) {
			m.upsert = func(string, []api.JobSpec, time.Time) (controlplane.JobDiff, error) {
				return controlplane.JobDiff{}, errBroken
			}
		}},
		{"UpsertConflict", "lets a host take over another's job", func(m *mutant) {
			m.upsert = func(h string, js []api.JobSpec, at time.Time) (controlplane.JobDiff, error) {
				d, err := m.MemStore.UpsertJobsDiff(h, js, at)
				if errors.Is(err, controlplane.ErrConflict) {
					return d, nil
				}
				return d, err
			}
		}},
		{"ScheduleChangedTimestamp", "never updates ScheduleChanged", func(m *mutant) {
			m.records = func() ([]controlplane.JobRecord, error) {
				recs, err := m.MemStore.JobRecords()
				for i := range recs {
					recs[i].ScheduleChanged = time.Time{}
				}
				return recs, err
			}
		}},
		{"LegacyUpsertJobs", "reports nothing added", func(m *mutant) {
			m.upsertLegacy = func(h string, js []api.JobSpec) (a, r, c []api.JobSpec, err error) {
				_, _, _, err = m.MemStore.UpsertJobs(h, js)
				return nil, nil, nil, err
			}
		}},
		{"PingToken", "never finds a ping token", func(m *mutant) {
			m.byPing = func(string) (api.JobSpec, bool, error) { return api.JobSpec{}, false, nil }
		}},
		{"RunsOrderingAndLimits", "ignores the limit", func(m *mutant) {
			m.runs = func(j string, since time.Time, _ int) ([]api.Run, error) { return m.MemStore.Runs(j, since, 0) }
		}},
		{"RunNoRegression", "ignores updates to a known run ID", func(m *mutant) {
			seen := map[string]bool{}
			m.putRun = func(r api.Run) error {
				if seen[r.ID] {
					return nil
				}
				seen[r.ID] = true
				return m.MemStore.PutRun(r)
			}
		}},
		{"RunValidation", "accepts runs without IDs", func(m *mutant) {
			m.putRun = func(api.Run) error { return nil }
		}},
		{"Durations", "returns no durations", func(m *mutant) {
			m.durations = func(string, int) ([]time.Duration, error) { return nil, nil }
		}},
		{"AlertDedupeResolve", "never dedupes", func(m *mutant) {
			n := 0
			m.openAlert = func(a api.Alert) (api.Alert, bool, error) {
				n++
				a.ID = fmt.Sprint("a", n)
				return a, false, nil
			}
		}},
		{"AlertDedupeResolve", "cannot resolve one kind", func(m *mutant) {
			m.resolveKind = func(string, api.AlertKind, time.Time) error { return nil }
		}},
		{"RunsOrderingAndLimits", "ignores since", func(m *mutant) {
			m.runs = func(j string, _ time.Time, limit int) ([]api.Run, error) {
				return m.MemStore.Runs(j, time.Time{}, limit)
			}
		}},
		{"RunsOrderingAndLimits", "LastRun returns the oldest run", func(m *mutant) {
			m.lastRun = func(j string) (api.Run, bool, error) {
				rs, err := m.MemStore.Runs(j, time.Time{}, 0)
				if err != nil || len(rs) == 0 {
					return api.Run{}, false, err
				}
				return rs[len(rs)-1], true, nil
			}
		}},
		{"PingToken", "matches the empty token", func(m *mutant) {
			m.byPing = func(tok string) (api.JobSpec, bool, error) {
				if tok == "" {
					return api.JobSpec{ID: "x"}, true, nil
				}
				return m.MemStore.JobByPingToken(tok)
			}
		}},
		{"UpsertDiff", "reports unchanged jobs as changed", func(m *mutant) {
			m.upsert = func(h string, js []api.JobSpec, at time.Time) (controlplane.JobDiff, error) {
				d, err := m.MemStore.UpsertJobsDiff(h, js, at)
				if len(d.Added) == 0 && len(js) > 0 {
					d.Changed = append(d.Changed, controlplane.JobChange{Old: js[0], New: js[0]})
				}
				return d, err
			}
		}},
		{"Audit", "loses the audit log", func(m *mutant) {
			m.auditLog = func(string, int) ([]api.AuditEntry, error) { return nil, nil }
		}},
		{"HostTokens", "rejects every token", func(m *mutant) {
			m.byToken = func(string) (string, bool, error) { return "", false, nil }
		}},
	}
	for _, mu := range mutants {
		m := &mutant{MemStore: controlplane.NewMemStore(nil)}
		mu.mutate(m)
		if failures := check(mu.check, m); len(failures) == 0 {
			t.Errorf("check %s passed a store that %s", mu.check, mu.bug)
		}
	}
	// And the unmodified store passes every check.
	for _, c := range cases {
		if failures := check(c.name, controlplane.NewMemStore(nil)); len(failures) > 0 {
			t.Errorf("check %s fails on MemStore: %v", c.name, failures)
		}
	}
}
