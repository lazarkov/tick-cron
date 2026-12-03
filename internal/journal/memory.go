package journal

import (
	"errors"
	"sort"
	"sync"
	"time"

	"tick/api"
)

// Memory is an in-memory Store for tests. Put with an existing ID replaces the run.
type Memory struct {
	mu   sync.Mutex
	runs map[string]api.Run
}

// NewMemory returns an empty in-memory store.
func NewMemory() *Memory { return &Memory{runs: map[string]api.Run{}} }

var (
	_ Store     = (*Memory)(nil)
	_ Pruner    = (*Memory)(nil)
	_ JobLister = (*Memory)(nil)
)

// ErrNoID is returned by Put for a run without an ID.
var ErrNoID = errors.New("journal: run has no ID")

// Put inserts or replaces r.
func (m *Memory) Put(r api.Run) error {
	if r.ID == "" {
		return ErrNoID
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	r.Assertions = append([]api.AssertionResult(nil), r.Assertions...)
	m.runs[r.ID] = r
	return nil
}

// Runs returns matching runs, newest first.
func (m *Memory) Runs(q Query) ([]api.Run, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []api.Run
	for _, r := range m.runs {
		if q.JobID != "" && r.JobID != q.JobID {
			continue
		}
		if q.OnlyFailed && !IsFailure(r.Status) {
			continue
		}
		if !q.Since.IsZero() && r.Started.Before(q.Since) {
			continue
		}
		out = append(out, r)
	}
	sortRuns(out)
	if q.Limit > 0 && len(out) > q.Limit {
		out = out[:q.Limit]
	}
	return out, nil
}

// Prune applies the retention policy.
func (m *Memory) Prune(now time.Time, ret Retention) (int, error) {
	all, _ := m.Runs(Query{})
	m.mu.Lock()
	defer m.mu.Unlock()
	perJob := map[string]int{}
	n := 0
	for _, r := range all { // newest first
		perJob[r.JobID]++
		tooOld := ret.MaxAge > 0 && r.Started.Before(now.Add(-ret.MaxAge))
		tooMany := ret.MaxPerJob > 0 && perJob[r.JobID] > ret.MaxPerJob
		if tooOld || tooMany {
			delete(m.runs, r.ID)
			n++
		}
	}
	return n, nil
}

// Jobs summarizes every job in the store, sorted by job ID.
func (m *Memory) Jobs() ([]JobSummary, error) {
	all, _ := m.Runs(Query{})
	byJob := map[string]*JobSummary{}
	for _, r := range all {
		s := byJob[r.JobID]
		if s == nil {
			s = &JobSummary{JobID: r.JobID, Last: r}
			byJob[r.JobID] = s
		}
		s.Runs++
		if s.LastFailure.ID == "" && IsFailure(r.Status) {
			s.LastFailure = r
		}
	}
	out := make([]JobSummary, 0, len(byJob))
	for _, s := range byJob {
		out = append(out, *s)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].JobID < out[j].JobID })
	return out, nil
}

// Close is a no-op.
func (m *Memory) Close() error { return nil }
