// Package executor runs one job: environment profile, timeout, overlap lock, retries, output capture.
package executor

import (
	"context"
	"time"

	"tick/api"
)

// Spec is everything needed to run a job once (possibly with retries).
type Spec struct {
	JobID    string
	Command  string
	Stdin    string
	Shell    string            // default /bin/sh
	Env      map[string]string // the cron-style environment (not the caller's)
	Dir      string            // working dir, default the user's home
	Timeout  time.Duration     // 0 = none
	Retries  int
	Backoff  time.Duration
	Lock     bool   // skip if a previous run of JobID still holds the lock
	LockDir  string // where lock files live
	MaxOutput int   // bytes kept per stream (tail), default 64 KiB
}

// Executor runs jobs.
type Executor interface {
	Run(ctx context.Context, s Spec, scheduled time.Time) api.Run
}
