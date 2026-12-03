// Package api holds the JSON wire types shared by the Tick agent and the control plane.
package api

import "time"

// JobSpec describes one scheduled job as an agent sees it (pushed as inventory).
type JobSpec struct {
	ID          string            `json:"id"` // stable: host + source file + name (or line hash)
	Host        string            `json:"host"`
	Name        string            `json:"name"`     // from "# tick: name=" or derived from the command
	Schedule    string            `json:"schedule"` // raw schedule expression, e.g. "*/5 * * * *" or "@daily"
	Timezone    string            `json:"timezone"` // IANA name; "" = host local
	Command     string            `json:"command"`
	User        string            `json:"user,omitempty"`
	Source      string            `json:"source"` // file path + line
	Annotations map[string]string `json:"annotations,omitempty"`
}

// RunStatus is the outcome of a run.
type RunStatus string

const (
	RunStarted   RunStatus = "started"
	RunSucceeded RunStatus = "succeeded"
	RunFailed    RunStatus = "failed" // non-zero exit, signal, or assertion failure
	RunTimedOut  RunStatus = "timed_out"
	RunSkipped   RunStatus = "skipped"  // e.g. overlap lock held
	RunObserved  RunStatus = "observed" // shadow mode: seen in syslog, exit code unknown
)

// Run is one execution of a job.
type Run struct {
	ID         string            `json:"id"`
	JobID      string            `json:"job_id"`
	Host       string            `json:"host"`
	Scheduled  time.Time         `json:"scheduled"`
	Started    time.Time         `json:"started"`
	Finished   time.Time         `json:"finished,omitempty"`
	Status     RunStatus         `json:"status"`
	ExitCode   int               `json:"exit_code"`
	Attempt    int               `json:"attempt"`
	Reason     string            `json:"reason,omitempty"` // why it failed / was skipped
	StdoutTail string            `json:"stdout_tail,omitempty"`
	StderrTail string            `json:"stderr_tail,omitempty"`
	Assertions []AssertionResult `json:"assertions,omitempty"`
}

// AssertionResult is the outcome of one "# tick: expect.*" check.
type AssertionResult struct {
	Key    string `json:"key"`
	OK     bool   `json:"ok"`
	Detail string `json:"detail,omitempty"`
}

// RunEvent is what agents send to POST /v1/runs (batched).
type RunEvent struct {
	Run Run `json:"run"`
}

// Heartbeat is a ping for a job that runs elsewhere (GitHub Actions, Kubernetes, cloud schedulers).
type Heartbeat struct {
	Token string    `json:"token"`
	Kind  string    `json:"kind"` // "success" | "start" | "fail"
	At    time.Time `json:"at"`
	Body  string    `json:"body,omitempty"`
}

// AlertKind is why the control plane is alerting.
type AlertKind string

const (
	AlertFailed  AlertKind = "failed"
	AlertMissed  AlertKind = "missed"
	AlertLate    AlertKind = "late"
	AlertTooLong AlertKind = "too_long"
)

// Alert is an open or resolved problem with a job.
type Alert struct {
	ID       string    `json:"id"`
	JobID    string    `json:"job_id"`
	Kind     AlertKind `json:"kind"`
	Opened   time.Time `json:"opened"`
	Resolved time.Time `json:"resolved,omitempty"`
	Message  string    `json:"message"`
}

// JobStatus is a JobSpec enriched with control-plane state (GET /v1/jobs).
// JobSpec is embedded, so its fields stay at the top level of the JSON object.
type JobStatus struct {
	JobSpec
	FirstSeen     time.Time   `json:"first_seen"`
	LastRun       *Run        `json:"last_run,omitempty"`
	NextExpected  *time.Time  `json:"next_expected,omitempty"`  // nil if the schedule has no periodic fire time
	ScheduleError string      `json:"schedule_error,omitempty"` // why NextExpected could not be computed
	OpenAlerts    []AlertKind `json:"open_alerts,omitempty"`
}

// AuditEntry is one record in the control plane's audit log (schedule changes per inventory push).
type AuditEntry struct {
	ID      int64     `json:"id"`
	Host    string    `json:"host"`
	At      time.Time `json:"at"`
	Actor   string    `json:"actor,omitempty"` // "host:<name>" or "admin"
	JobID   string    `json:"job_id,omitempty"`
	Action  string    `json:"action,omitempty"` // "added" | "removed" | "changed" | free-form
	Message string    `json:"message"`
}

// HostToken is returned once when the control plane mints a per-host bearer token.
type HostToken struct {
	Host  string `json:"host"`
	Token string `json:"token"`
}
