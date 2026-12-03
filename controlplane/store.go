// Package controlplane is tickd: ingest, heartbeats, expected-schedule engine, alerts, audit.
package controlplane

import (
	"time"

	"tick/api"
)

// Store is the control-plane persistence boundary (SQLite now, Postgres later).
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
}
