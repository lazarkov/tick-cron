package journal

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"tick/api"
)

func TestRoundTripZeroTimesAndAssertions(t *testing.T) {
	for name, mk := range stores(t) {
		t.Run(name, func(t *testing.T) {
			s := mk()
			r := api.Run{ID: "z", JobID: "j", Status: api.RunStarted, Started: t0, Attempt: 1,
				Assertions: []api.AssertionResult{{Key: "expect.exit", OK: false, Detail: "got 3"}}}
			if err := s.Put(r); err != nil {
				t.Fatal(err)
			}
			got, err := s.Runs(Query{JobID: "j"})
			if err != nil || len(got) != 1 {
				t.Fatalf("runs = %v, %v", got, err)
			}
			g := got[0]
			if !g.Scheduled.IsZero() || !g.Finished.IsZero() || !g.Started.Equal(t0) {
				t.Errorf("times = %v %v %v", g.Scheduled, g.Started, g.Finished)
			}
			if len(g.Assertions) != 1 || g.Assertions[0].Detail != "got 3" || g.Assertions[0].OK {
				t.Errorf("assertions = %+v", g.Assertions)
			}
			if err := s.Put(api.Run{JobID: "j"}); !errors.Is(err, ErrNoID) {
				t.Errorf("Put without ID = %v", err)
			}
			if err := s.Close(); err != nil {
				t.Errorf("Close = %v", err)
			}
		})
	}
}

func TestJobsSummaryLastFailure(t *testing.T) {
	for name, mk := range stores(t) {
		t.Run(name, func(t *testing.T) {
			s := mk()
			s.Put(run("1", "a", api.RunFailed, t0))
			s.Put(run("2", "a", api.RunSucceeded, t0.Add(1)))
			s.Put(run("3", "b", api.RunTimedOut, t0))
			js, err := s.(interface{ Jobs() ([]JobSummary, error) }).Jobs()
			if err != nil || len(js) != 2 {
				t.Fatalf("jobs = %+v, %v", js, err)
			}
			if js[0].JobID != "a" || js[0].Runs != 2 || js[0].Last.ID != "2" || js[0].LastFailure.ID != "1" {
				t.Errorf("a = %+v", js[0])
			}
			if js[1].JobID != "b" || js[1].LastFailure.ID != "3" {
				t.Errorf("b = %+v", js[1])
			}
		})
	}
}

func TestCorruptAssertionsColumn(t *testing.T) {
	s, err := Open(filepath.Join(t.TempDir(), "j.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	s.Put(run("x", "j", api.RunSucceeded, t0))
	if _, err := s.db.Exec(`UPDATE runs SET assertions = '{broken'`); err != nil {
		t.Fatal(err)
	}
	if _, err := s.Runs(Query{}); err == nil || !strings.Contains(err.Error(), "bad assertions") {
		t.Fatalf("Runs = %v", err)
	}
	if _, err := s.Jobs(); err == nil {
		t.Fatal("Jobs over a corrupt row succeeded")
	}
}

func TestClosedSQLiteReportsErrors(t *testing.T) {
	s, err := Open(filepath.Join(t.TempDir(), "j.db"))
	if err != nil {
		t.Fatal(err)
	}
	s.Close()
	if err := s.Put(run("x", "j", api.RunSucceeded, t0)); err == nil {
		t.Error("Put on closed store")
	}
	if _, err := s.Runs(Query{}); err == nil {
		t.Error("Runs on closed store")
	}
	if _, err := s.Jobs(); err == nil {
		t.Error("Jobs on closed store")
	}
	if _, err := s.Prune(t0, Retention{MaxAge: 1}); err == nil {
		t.Error("Prune(MaxAge) on closed store")
	}
	if _, err := s.Prune(t0, Retention{MaxPerJob: 1}); err == nil {
		t.Error("Prune(MaxPerJob) on closed store")
	}
}

func TestOpenRejectsBadPaths(t *testing.T) {
	dir := t.TempDir()
	if _, err := Open(filepath.Join(dir, "j.db?mode=ro")); err == nil || !strings.Contains(err.Error(), "must not contain") {
		t.Errorf("? in path: %v", err)
	}
	file := filepath.Join(dir, "f")
	os.WriteFile(file, nil, 0o600)
	if _, err := Open(filepath.Join(file, "j.db")); err == nil {
		t.Error("journal under a regular file opened")
	}
	// A file that is not a database fails migration.
	junk := filepath.Join(dir, "junk.db")
	os.WriteFile(junk, []byte(strings.Repeat("not a database ", 100)), 0o600)
	if _, err := Open(junk); err == nil {
		t.Error("garbage file opened as a journal")
	}
}

func TestStateDir(t *testing.T) {
	t.Setenv("XDG_STATE_HOME", "/xdg")
	if got := StateDir(); got != "/xdg/tick" {
		t.Errorf("XDG: %s", got)
	}
	t.Setenv("XDG_STATE_HOME", "")
	t.Setenv("HOME", "")
	if got := StateDir(); got != filepath.Join(os.TempDir(), "tick") {
		t.Errorf("no home: %s", got)
	}
}
