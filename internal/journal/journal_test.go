package journal

import (
	"fmt"
	"path/filepath"
	"testing"
	"time"

	"tick/api"
)

var t0 = time.Date(2026, 12, 3, 2, 0, 0, 0, time.UTC)

func run(id, job string, st api.RunStatus, started time.Time) api.Run {
	return api.Run{ID: id, JobID: job, Host: "h", Status: st, Started: started, Scheduled: started, Finished: started.Add(time.Second), Attempt: 1}
}

func stores(t *testing.T) map[string]func() Store {
	return map[string]func() Store{
		"memory": func() Store { return NewMemory() },
		"sqlite": func() Store {
			s, err := Open(filepath.Join(t.TempDir(), "dir with space", "journal.db"))
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { s.Close() })
			return s
		},
	}
}

func ids(runs []api.Run) string {
	s := ""
	for _, r := range runs {
		s += r.ID + " "
	}
	return s
}

func TestStores(t *testing.T) {
	for name, mk := range stores(t) {
		t.Run(name, func(t *testing.T) {
			s := mk()
			full := api.Run{
				ID: "full", JobID: "backup", Host: "db1", Scheduled: t0, Started: t0.Add(time.Second), Finished: t0.Add(time.Minute),
				Status: api.RunFailed, ExitCode: 0, Attempt: 2, Reason: "assertion failed", StdoutTail: "out\n", StderrTail: "err\n",
				Assertions: []api.AssertionResult{{Key: "expect.minsize", OK: false, Detail: "0 bytes"}},
			}
			for _, r := range []api.Run{
				full,
				run("a", "backup", api.RunSucceeded, t0.Add(-2*time.Hour)),
				run("b", "report", api.RunTimedOut, t0.Add(-time.Hour)),
				run("c", "report", api.RunSkipped, t0.Add(-30*time.Minute)),
			} {
				if err := s.Put(r); err != nil {
					t.Fatal(err)
				}
			}
			if err := s.Put(api.Run{}); err == nil {
				t.Error("Put without ID succeeded")
			}

			cases := []struct {
				q    Query
				want string
			}{
				{Query{}, "full c b a "},
				{Query{JobID: "backup"}, "full a "},
				{Query{OnlyFailed: true}, "full b "},
				{Query{Since: t0.Add(-time.Hour)}, "full c b "},
				{Query{Limit: 2}, "full c "},
				{Query{JobID: "report", OnlyFailed: true}, "b "},
				{Query{JobID: "nope"}, ""},
			}
			for _, c := range cases {
				got, err := s.Runs(c.q)
				if err != nil {
					t.Fatal(err)
				}
				if ids(got) != c.want {
					t.Errorf("Runs(%+v) = %q, want %q", c.q, ids(got), c.want)
				}
			}

			got, _ := s.Runs(Query{JobID: "backup", Limit: 1})
			g := got[0]
			if g.ID != full.ID || g.Host != full.Host || !g.Scheduled.Equal(full.Scheduled) || !g.Started.Equal(full.Started) ||
				!g.Finished.Equal(full.Finished) || g.Status != full.Status || g.Attempt != 2 || g.Reason != full.Reason ||
				g.StdoutTail != full.StdoutTail || g.StderrTail != full.StderrTail || len(g.Assertions) != 1 || g.Assertions[0] != full.Assertions[0] {
				t.Errorf("round trip mismatch:\n got %+v\nwant %+v", g, full)
			}

			// Upsert: same ID replaces.
			upd := run("c", "report", api.RunFailed, t0.Add(-30*time.Minute))
			if err := s.Put(upd); err != nil {
				t.Fatal(err)
			}
			got, _ = s.Runs(Query{JobID: "report"})
			if len(got) != 2 || got[0].Status != api.RunFailed {
				t.Errorf("upsert failed: %+v", got)
			}

			jl := s.(JobLister)
			jobs, err := jl.Jobs()
			if err != nil {
				t.Fatal(err)
			}
			if len(jobs) != 2 || jobs[0].JobID != "backup" || jobs[0].Runs != 2 || jobs[0].Last.ID != "full" || jobs[0].LastFailure.ID != "full" ||
				jobs[1].JobID != "report" || jobs[1].LastFailure.ID != "c" {
				t.Errorf("jobs = %+v", jobs)
			}
		})
	}
}

func TestPrune(t *testing.T) {
	for name, mk := range stores(t) {
		t.Run(name, func(t *testing.T) {
			s := mk()
			for i := 0; i < 10; i++ {
				s.Put(run(fmt.Sprintf("a%02d", i), "a", api.RunSucceeded, t0.Add(-time.Duration(i)*24*time.Hour)))
			}
			s.Put(run("b0", "b", api.RunSucceeded, t0))
			p := s.(Pruner)
			n, err := p.Prune(t0, Retention{MaxAge: 5*24*time.Hour + time.Hour})
			if err != nil || n != 4 {
				t.Fatalf("age prune removed %d (%v), want 4", n, err)
			}
			n, err = p.Prune(t0, Retention{MaxPerJob: 2})
			if err != nil || n != 4 {
				t.Fatalf("count prune removed %d (%v), want 4", n, err)
			}
			got, _ := s.Runs(Query{})
			if ids(got) != "b0 a00 a01 " {
				t.Fatalf("left %q", ids(got))
			}
		})
	}
}

func TestReopenKeepsDataAndSchema(t *testing.T) {
	path := filepath.Join(t.TempDir(), "j.db")
	s, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	s.Put(run("x", "j", api.RunSucceeded, t0))
	s.Close()
	s, err = Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	var v int
	s.db.QueryRow(`PRAGMA user_version`).Scan(&v)
	if v != SchemaVersion {
		t.Fatalf("user_version = %d", v)
	}
	got, _ := s.Runs(Query{})
	if len(got) != 1 {
		t.Fatalf("got %d runs after reopen", len(got))
	}
}

func TestNewerSchemaRejected(t *testing.T) {
	path := filepath.Join(t.TempDir(), "j.db")
	s, _ := Open(path)
	s.db.Exec(`PRAGMA user_version = 99`)
	s.Close()
	if _, err := Open(path); err == nil {
		t.Fatal("opened a journal from the future")
	}
}

func TestConcurrentWriters(t *testing.T) {
	path := filepath.Join(t.TempDir(), "j.db")
	a, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	b, err := Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	done := make(chan error, 2)
	for i, s := range []*SQLite{a, b} {
		go func(i int, s *SQLite) {
			for j := 0; j < 50; j++ {
				if err := s.Put(run(fmt.Sprintf("%d-%d", i, j), "j", api.RunSucceeded, t0)); err != nil {
					done <- err
					return
				}
			}
			done <- nil
		}(i, s)
	}
	for i := 0; i < 2; i++ {
		if err := <-done; err != nil {
			t.Fatal(err)
		}
	}
	got, _ := a.Runs(Query{})
	if len(got) != 100 {
		t.Fatalf("got %d runs", len(got))
	}
}

func TestDefaultPath(t *testing.T) {
	t.Setenv(EnvPath, "/x/j.db")
	if DefaultPath() != "/x/j.db" {
		t.Fatal(DefaultPath())
	}
	t.Setenv(EnvPath, "")
	t.Setenv("XDG_STATE_HOME", "")
	t.Setenv("HOME", "/home/u")
	if DefaultPath() != "/home/u/.local/state/tick/journal.db" {
		t.Fatal(DefaultPath())
	}
}
