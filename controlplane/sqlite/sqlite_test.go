package sqlite

import (
	"path/filepath"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane"
	"tick/controlplane/storetest"
)

func TestConformance(t *testing.T) {
	storetest.Run(t, func(t *testing.T) controlplane.Store {
		s, err := Open(filepath.Join(t.TempDir(), "tickd.db"), nil)
		if err != nil {
			t.Fatal(err)
		}
		return s
	})
}

func TestInMemoryDSN(t *testing.T) {
	s, err := Open(":memory:", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if _, err := s.UpsertJobsDiff("h", []api.JobSpec{{ID: "a", Host: "h"}}, time.Now()); err != nil {
		t.Fatal(err)
	}
}

func TestMigrationsIdempotentAndPersistent(t *testing.T) {
	path := filepath.Join(t.TempDir(), "tickd.db")
	s, err := Open(path, nil)
	if err != nil {
		t.Fatal(err)
	}
	if v, _ := s.SchemaVersion(); v != len(migrations) {
		t.Fatalf("version = %d, want %d", v, len(migrations))
	}
	at := storetest.T0
	if _, err := s.UpsertJobsDiff("h", []api.JobSpec{{ID: "a", Host: "h", Schedule: "@daily", Annotations: map[string]string{"k": "v"}}}, at); err != nil {
		t.Fatal(err)
	}
	s.Close()

	s, err = Open(path, nil) // reopen: no migration re-run, data kept
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	r, ok, err := s.Job("a")
	if err != nil || !ok || r.Spec.Annotations["k"] != "v" || !r.FirstSeen.Equal(at) {
		t.Fatalf("after reopen: %+v %v %v", r, ok, err)
	}
}

func TestRefusesNewerSchema(t *testing.T) {
	path := filepath.Join(t.TempDir(), "tickd.db")
	s, err := Open(path, nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.db.Exec(`INSERT INTO schema_migrations(version, applied) VALUES(999, 0)`); err != nil {
		t.Fatal(err)
	}
	s.Close()
	if s, err := Open(path, nil); err == nil {
		s.Close()
		t.Fatal("opened a database with a newer schema")
	}
}

func TestOpenAlertDedupeIndex(t *testing.T) {
	s, err := Open(filepath.Join(t.TempDir(), "tickd.db"), nil)
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	// The partial unique index is the last line of defence against duplicate open alerts.
	ins := `INSERT INTO alerts (seq, id, job_id, kind, opened, resolved, message) VALUES (?, ?, 'j', 'failed', 1, 0, '')`
	if _, err := s.db.Exec(ins, 1, "x1"); err != nil {
		t.Fatal(err)
	}
	if _, err := s.db.Exec(ins, 2, "x2"); err == nil {
		t.Fatal("second open alert for same job+kind inserted")
	}
}
