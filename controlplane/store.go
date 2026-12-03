// Package controlplane is tickd: ingest, heartbeats, expected-schedule engine, alerts, audit.
package controlplane

import (
	"errors"
	"sort"
	"time"

	"tick/api"
)

// Store is the control-plane persistence boundary (SQLite now, Postgres later).
//
// Semantics every implementation must honour (see controlplane/storetest):
//   - UpsertJobs replaces the full job set of one host and reports the diff.
//     A job ID owned by another host yields ErrConflict.
//   - PutRun upserts by run ID, but never regresses a finished run back to "started"
//     (agents may deliver events out of order after spooling).
//   - At most one alert is open per job+kind; OpenAlert returns the existing one.
type Store interface {
	UpsertJobs(host string, jobs []api.JobSpec) (added, removed, changed []api.JobSpec, err error)
	Jobs() ([]api.JobSpec, error)
	PutRun(r api.Run) error
	Runs(jobID string, since time.Time, limit int) ([]api.Run, error)
	LastRun(jobID string) (api.Run, bool, error)
	OpenAlert(a api.Alert) (api.Alert, bool, error) // returns existing open alert for job+kind if any
	ResolveAlerts(jobID string, at time.Time) error
	Alerts(openOnly bool) ([]api.Alert, error)
	Audit(host string, at time.Time, msg string) error
	Close() error

	// UpsertJobsDiff is UpsertJobs with the previous version of each changed job.
	// at is recorded as the jobs' first-seen / schedule-changed time.
	UpsertJobsDiff(host string, jobs []api.JobSpec, at time.Time) (JobDiff, error)
	// JobRecords returns every job with its bookkeeping timestamps, ordered by ID.
	JobRecords() ([]JobRecord, error)
	// Job returns one job by ID.
	Job(id string) (JobRecord, bool, error)
	// JobByPingToken finds the job whose "ping" annotation equals token.
	JobByPingToken(token string) (api.JobSpec, bool, error)
	// LastStartedRun returns the most recent run of jobID still in status "started".
	LastStartedRun(jobID string) (api.Run, bool, error)
	// RecentDurations returns up to limit durations of the latest succeeded runs.
	RecentDurations(jobID string, limit int) ([]time.Duration, error)
	// JobAlerts lists alerts for one job (newest first).
	JobAlerts(jobID string, openOnly bool) ([]api.Alert, error)
	// ResolveAlertKind resolves the open alert for job+kind, if any.
	ResolveAlertKind(jobID string, kind api.AlertKind, at time.Time) error
	// AddAudit appends a structured audit entry.
	AddAudit(e api.AuditEntry) error
	// AuditLog lists audit entries, newest first; host "" means all hosts.
	AuditLog(host string, limit int) ([]api.AuditEntry, error)
	// PutHostToken stores the SHA-256 hash of a host's bearer token.
	PutHostToken(host string, tokenHash string, at time.Time) error
	// HostByTokenHash resolves a token hash to its host.
	HostByTokenHash(tokenHash string) (string, bool, error)
}

// JobRecord is a stored job plus bookkeeping the engine needs.
type JobRecord struct {
	Spec api.JobSpec
	// FirstSeen is when the job was first pushed.
	FirstSeen time.Time
	// ScheduleChanged is when schedule or timezone last changed (FirstSeen initially).
	ScheduleChanged time.Time
}

// JobChange pairs the previous and new version of a changed job.
type JobChange struct {
	Old, New api.JobSpec
}

// JobDiff is the result of an inventory push.
type JobDiff struct {
	Added   []api.JobSpec
	Removed []api.JobSpec
	Changed []JobChange
}

// ErrConflict is returned when a host pushes a job ID that another host owns.
var ErrConflict = errors.New("controlplane: job id owned by another host")

// JobChanged reports whether two specs differ in anything an operator cares about.
func JobChanged(a, b api.JobSpec) bool {
	if a.Name != b.Name || a.Schedule != b.Schedule || a.Timezone != b.Timezone ||
		a.Command != b.Command || a.User != b.User || a.Source != b.Source {
		return true
	}
	if len(a.Annotations) != len(b.Annotations) {
		return true
	}
	for k, v := range a.Annotations {
		if bv, ok := b.Annotations[k]; !ok || bv != v {
			return true
		}
	}
	return false
}

// ScheduleChanged reports whether the timing of a job changed.
func ScheduleChanged(a, b api.JobSpec) bool {
	return a.Schedule != b.Schedule || a.Timezone != b.Timezone
}

// MergeRun applies the no-regression rule: a "started" event never overwrites a finished run.
func MergeRun(existing, incoming api.Run) api.Run {
	if incoming.Status == api.RunStarted && existing.Status != api.RunStarted && existing.Status != "" {
		return existing
	}
	return incoming
}

// DiffJobs computes the inventory diff between old (host's stored jobs) and the pushed set.
func DiffJobs(old map[string]api.JobSpec, pushed []api.JobSpec) JobDiff {
	var d JobDiff
	seen := make(map[string]bool, len(pushed))
	for _, j := range pushed {
		seen[j.ID] = true
		prev, ok := old[j.ID]
		switch {
		case !ok:
			d.Added = append(d.Added, j)
		case JobChanged(prev, j):
			d.Changed = append(d.Changed, JobChange{Old: prev, New: j})
		}
	}
	for id, j := range old {
		if !seen[id] {
			d.Removed = append(d.Removed, j)
		}
	}
	SortSpecs(d.Added)
	SortSpecs(d.Removed)
	sort.Slice(d.Changed, func(i, k int) bool { return d.Changed[i].New.ID < d.Changed[k].New.ID })
	return d
}
