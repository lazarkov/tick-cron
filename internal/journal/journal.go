// Package journal is the agent's local run history.
package journal

import (
	"os"
	"path/filepath"
	"sort"
	"time"

	"tick/api"
)

// Query filters runs.
type Query struct {
	JobID      string
	OnlyFailed bool // failed or timed out
	Since      time.Time
	Limit      int
}

// Store persists runs locally.
type Store interface {
	Put(r api.Run) error
	Runs(q Query) ([]api.Run, error)
	Close() error
}

// Retention bounds the journal. Zero fields mean "no limit".
type Retention struct {
	MaxAge    time.Duration // drop runs that started longer ago than this
	MaxPerJob int           // keep at most this many most-recent runs per job
}

// DefaultRetention keeps 90 days and at most 1000 runs per job.
var DefaultRetention = Retention{MaxAge: 90 * 24 * time.Hour, MaxPerJob: 1000}

// Pruner is implemented by stores that support retention.
type Pruner interface {
	// Prune deletes runs outside r (relative to now) and returns how many it removed.
	Prune(now time.Time, r Retention) (int, error)
}

// JobSummary is the journal's view of one job.
type JobSummary struct {
	JobID       string
	Runs        int
	Last        api.Run // most recent run by start time
	LastFailure api.Run // most recent failed/timed-out run; zero if none
}

// JobLister is implemented by stores that can summarize jobs.
type JobLister interface {
	Jobs() ([]JobSummary, error)
}

// EnvPath is the environment variable that overrides the journal location.
const EnvPath = "TICK_JOURNAL"

// DefaultPath returns $TICK_JOURNAL, else $XDG_STATE_HOME/tick/journal.db,
// else ~/.local/state/tick/journal.db.
func DefaultPath() string {
	if p := os.Getenv(EnvPath); p != "" {
		return p
	}
	return filepath.Join(StateDir(), "journal.db")
}

// StateDir is Tick's per-user state directory ($XDG_STATE_HOME/tick or ~/.local/state/tick).
func StateDir() string {
	if x := os.Getenv("XDG_STATE_HOME"); x != "" {
		return filepath.Join(x, "tick")
	}
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return filepath.Join(os.TempDir(), "tick")
	}
	return filepath.Join(home, ".local", "state", "tick")
}

// IsFailure reports whether a run counts as failed for Query.OnlyFailed.
func IsFailure(s api.RunStatus) bool { return s == api.RunFailed || s == api.RunTimedOut }

// sortRuns orders newest first by start time, ties by ID descending.
func sortRuns(runs []api.Run) {
	sort.SliceStable(runs, func(i, j int) bool {
		if !runs[i].Started.Equal(runs[j].Started) {
			return runs[i].Started.After(runs[j].Started)
		}
		return runs[i].ID > runs[j].ID
	})
}
