package controlplane

import (
	"fmt"
	"sort"
	"sync"
	"time"

	"tick/api"
)

// MemStore is an in-memory Store for tests and ephemeral use. It is safe for concurrent use.
type MemStore struct {
	mu      sync.Mutex
	now     func() time.Time
	jobs    map[string]JobRecord
	runs    map[string]api.Run
	alerts  []api.Alert
	audit   []api.AuditEntry
	tokens  map[string]string // hash -> host
	alertSq int
}

// NewMemStore returns an empty MemStore. now is used by UpsertJobs (nil = time.Now).
func NewMemStore(now func() time.Time) *MemStore {
	if now == nil {
		now = time.Now
	}
	return &MemStore{
		now:    now,
		jobs:   map[string]JobRecord{},
		runs:   map[string]api.Run{},
		tokens: map[string]string{},
	}
}

var _ Store = (*MemStore)(nil)

// UpsertJobs implements Store.
func (m *MemStore) UpsertJobs(host string, jobs []api.JobSpec) (added, removed, changed []api.JobSpec, err error) {
	d, err := m.UpsertJobsDiff(host, jobs, m.now())
	if err != nil {
		return nil, nil, nil, err
	}
	for _, c := range d.Changed {
		changed = append(changed, c.New)
	}
	return d.Added, d.Removed, changed, nil
}

// UpsertJobsDiff implements Store.
func (m *MemStore) UpsertJobsDiff(host string, jobs []api.JobSpec, at time.Time) (JobDiff, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	old := map[string]api.JobSpec{}
	for id, r := range m.jobs {
		if r.Spec.Host == host {
			old[id] = r.Spec
		}
	}
	for _, j := range jobs {
		if r, ok := m.jobs[j.ID]; ok && r.Spec.Host != host {
			return JobDiff{}, fmt.Errorf("%w: %q belongs to %q", ErrConflict, j.ID, r.Spec.Host)
		}
	}
	d := DiffJobs(old, jobs)
	for _, j := range d.Removed {
		delete(m.jobs, j.ID)
	}
	for _, j := range jobs {
		j = CloneSpec(j)
		if r, ok := m.jobs[j.ID]; ok {
			if ScheduleChanged(r.Spec, j) {
				r.ScheduleChanged = at
			}
			r.Spec = j
			m.jobs[j.ID] = r
			continue
		}
		m.jobs[j.ID] = JobRecord{Spec: j, FirstSeen: at, ScheduleChanged: at}
	}
	return d, nil
}

// Jobs implements Store.
func (m *MemStore) Jobs() ([]api.JobSpec, error) {
	recs, _ := m.JobRecords()
	out := make([]api.JobSpec, len(recs))
	for i, r := range recs {
		out[i] = r.Spec
	}
	return out, nil
}

// JobRecords implements Store.
func (m *MemStore) JobRecords() ([]JobRecord, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]JobRecord, 0, len(m.jobs))
	for _, r := range m.jobs {
		r.Spec = CloneSpec(r.Spec)
		out = append(out, r)
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Spec.ID < out[j].Spec.ID })
	return out, nil
}

// Job implements Store.
func (m *MemStore) Job(id string) (JobRecord, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	r, ok := m.jobs[id]
	r.Spec = CloneSpec(r.Spec)
	return r, ok, nil
}

// JobByPingToken implements Store.
func (m *MemStore) JobByPingToken(token string) (api.JobSpec, bool, error) {
	if token == "" {
		return api.JobSpec{}, false, nil
	}
	recs, _ := m.JobRecords()
	for _, r := range recs {
		if r.Spec.Annotations["ping"] == token {
			return r.Spec, true, nil
		}
	}
	return api.JobSpec{}, false, nil
}

// PutRun implements Store.
func (m *MemStore) PutRun(r api.Run) error {
	if r.ID == "" || r.JobID == "" {
		return fmt.Errorf("controlplane: run needs id and job_id")
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if ex, ok := m.runs[r.ID]; ok {
		r = MergeRun(ex, r)
	}
	r.Assertions = append([]api.AssertionResult(nil), r.Assertions...)
	m.runs[r.ID] = r
	return nil
}

// sortedRuns returns runs of jobID, newest Started first (ties broken by ID desc).
func (m *MemStore) sortedRuns(jobID string) []api.Run {
	var out []api.Run
	for _, r := range m.runs {
		if r.JobID == jobID {
			out = append(out, r)
		}
	}
	sort.Slice(out, func(i, j int) bool {
		if !out[i].Started.Equal(out[j].Started) {
			return out[i].Started.After(out[j].Started)
		}
		return out[i].ID > out[j].ID
	})
	return out
}

// Runs implements Store. Results are newest first; limit <= 0 means no limit.
func (m *MemStore) Runs(jobID string, since time.Time, limit int) ([]api.Run, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []api.Run
	for _, r := range m.sortedRuns(jobID) {
		if !since.IsZero() && r.Started.Before(since) {
			continue
		}
		out = append(out, r)
		if limit > 0 && len(out) == limit {
			break
		}
	}
	return out, nil
}

// LastRun implements Store.
func (m *MemStore) LastRun(jobID string) (api.Run, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	rs := m.sortedRuns(jobID)
	if len(rs) == 0 {
		return api.Run{}, false, nil
	}
	return rs[0], true, nil
}

// LastStartedRun implements Store.
func (m *MemStore) LastStartedRun(jobID string) (api.Run, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, r := range m.sortedRuns(jobID) {
		if r.Status == api.RunStarted {
			return r, true, nil
		}
	}
	return api.Run{}, false, nil
}

// RecentDurations implements Store.
func (m *MemStore) RecentDurations(jobID string, limit int) ([]time.Duration, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []time.Duration
	for _, r := range m.sortedRuns(jobID) {
		if r.Status != api.RunSucceeded || r.Finished.IsZero() || r.Started.IsZero() {
			continue
		}
		out = append(out, r.Finished.Sub(r.Started))
		if len(out) == limit {
			break
		}
	}
	return out, nil
}

// OpenAlert implements Store.
func (m *MemStore) OpenAlert(a api.Alert) (api.Alert, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	for _, ex := range m.alerts {
		if ex.JobID == a.JobID && ex.Kind == a.Kind && ex.Resolved.IsZero() {
			return ex, true, nil
		}
	}
	if a.ID == "" {
		m.alertSq++
		a.ID = fmt.Sprintf("al_%d", m.alertSq)
	}
	a.Resolved = time.Time{}
	m.alerts = append(m.alerts, a)
	return a, false, nil
}

// ResolveAlerts implements Store.
func (m *MemStore) ResolveAlerts(jobID string, at time.Time) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	for i, a := range m.alerts {
		if a.JobID == jobID && a.Resolved.IsZero() {
			m.alerts[i].Resolved = at
		}
	}
	return nil
}

// ResolveAlertKind implements Store.
func (m *MemStore) ResolveAlertKind(jobID string, kind api.AlertKind, at time.Time) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	for i, a := range m.alerts {
		if a.JobID == jobID && a.Kind == kind && a.Resolved.IsZero() {
			m.alerts[i].Resolved = at
		}
	}
	return nil
}

// Alerts implements Store. Results are newest first.
func (m *MemStore) Alerts(openOnly bool) ([]api.Alert, error) {
	return m.filterAlerts("", openOnly), nil
}

// JobAlerts implements Store.
func (m *MemStore) JobAlerts(jobID string, openOnly bool) ([]api.Alert, error) {
	return m.filterAlerts(jobID, openOnly), nil
}

func (m *MemStore) filterAlerts(jobID string, openOnly bool) []api.Alert {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []api.Alert
	for i := len(m.alerts) - 1; i >= 0; i-- {
		a := m.alerts[i]
		if jobID != "" && a.JobID != jobID {
			continue
		}
		if openOnly && !a.Resolved.IsZero() {
			continue
		}
		out = append(out, a)
	}
	return out
}

// Audit implements Store.
func (m *MemStore) Audit(host string, at time.Time, msg string) error {
	return m.AddAudit(api.AuditEntry{Host: host, At: at, Message: msg})
}

// AddAudit implements Store.
func (m *MemStore) AddAudit(e api.AuditEntry) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	e.ID = int64(len(m.audit) + 1)
	m.audit = append(m.audit, e)
	return nil
}

// AuditLog implements Store.
func (m *MemStore) AuditLog(host string, limit int) ([]api.AuditEntry, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	var out []api.AuditEntry
	for i := len(m.audit) - 1; i >= 0; i-- {
		if host != "" && m.audit[i].Host != host {
			continue
		}
		out = append(out, m.audit[i])
		if limit > 0 && len(out) == limit {
			break
		}
	}
	return out, nil
}

// PutHostToken implements Store.
func (m *MemStore) PutHostToken(host, tokenHash string, _ time.Time) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.tokens[tokenHash] = host
	return nil
}

// HostByTokenHash implements Store.
func (m *MemStore) HostByTokenHash(tokenHash string) (string, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	h, ok := m.tokens[tokenHash]
	return h, ok, nil
}

// Close implements Store.
func (m *MemStore) Close() error { return nil }

// CloneSpec deep-copies a JobSpec.
func CloneSpec(j api.JobSpec) api.JobSpec {
	if j.Annotations != nil {
		a := make(map[string]string, len(j.Annotations))
		for k, v := range j.Annotations {
			a[k] = v
		}
		j.Annotations = a
	}
	return j
}

// SortSpecs sorts job specs by ID.
func SortSpecs(s []api.JobSpec) {
	sort.Slice(s, func(i, j int) bool { return s[i].ID < s[j].ID })
}
