// Package journal is the agent's local run history.
package journal

import (
	"time"

	"tick/api"
)

// Query filters runs.
type Query struct {
	JobID      string
	OnlyFailed bool
	Since      time.Time
	Limit      int
}

// Store persists runs locally.
type Store interface {
	Put(r api.Run) error
	Runs(q Query) ([]api.Run, error)
	Close() error
}
