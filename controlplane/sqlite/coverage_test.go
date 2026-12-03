package sqlite

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane/storetest"
)

func openTemp(t *testing.T) *Store {
	t.Helper()
	s, err := Open(filepath.Join(t.TempDir(), "tickd.db"), func() time.Time { return storetest.T0 })
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { s.Close() })
	return s
}

// A closed store must surface errors from every method, never panic or report success.
func TestClosedStoreReturnsErrors(t *testing.T) {
	s := openTemp(t)
	s.Close()
	at := storetest.T0
	checks := map[string]error{}
	_, err := s.UpsertJobsDiff("h", []api.JobSpec{{ID: "a"}}, at)
	checks["UpsertJobsDiff"] = err
	_, _, _, err = s.UpsertJobs("h", nil)
	checks["UpsertJobs"] = err
	_, err = s.Jobs()
	checks["Jobs"] = err
	_, err = s.JobRecords()
	checks["JobRecords"] = err
	_, _, err = s.Job("a")
	checks["Job"] = err
	_, _, err = s.JobByPingToken("p")
	checks["JobByPingToken"] = err
	checks["PutRun"] = s.PutRun(api.Run{ID: "r", JobID: "a"})
	_, err = s.Runs("a", time.Time{}, 0)
	checks["Runs"] = err
	_, _, err = s.LastRun("a")
	checks["LastRun"] = err
	_, _, err = s.LastStartedRun("a")
	checks["LastStartedRun"] = err
	_, err = s.RecentDurations("a", 5)
	checks["RecentDurations"] = err
	_, _, err = s.OpenAlert(api.Alert{JobID: "a", Kind: api.AlertFailed})
	checks["OpenAlert"] = err
	checks["ResolveAlerts"] = s.ResolveAlerts("a", at)
	checks["ResolveAlertKind"] = s.ResolveAlertKind("a", api.AlertFailed, at)
	_, err = s.Alerts(false)
	checks["Alerts"] = err
	checks["Audit"] = s.Audit("h", at, "m")
	_, err = s.AuditLog("h", 1)
	checks["AuditLog"] = err
	checks["PutHostToken"] = s.PutHostToken("h", "x", at)
	_, _, err = s.HostByTokenHash("x")
	checks["HostByTokenHash"] = err
	_, err = s.SchemaVersion()
	checks["SchemaVersion"] = err
	for name, err := range checks {
		if err == nil {
			t.Errorf("%s on a closed store succeeded", name)
		}
	}
}

func TestCorruptJSONColumns(t *testing.T) {
	s := openTemp(t)
	if _, err := s.UpsertJobsDiff("h", []api.JobSpec{{ID: "a", Annotations: map[string]string{"k": "v"}}}, storetest.T0); err != nil {
		t.Fatal(err)
	}
	if err := s.PutRun(api.Run{ID: "r", JobID: "a", Status: api.RunFailed, Started: storetest.T0,
		Assertions: []api.AssertionResult{{Key: "expect.exit", OK: false}}}); err != nil {
		t.Fatal(err)
	}
	if r, ok, err := s.LastRun("a"); err != nil || !ok || len(r.Assertions) != 1 {
		t.Fatalf("assertions round trip: %+v %v %v", r, ok, err)
	}
	s.db.Exec(`UPDATE runs SET assertions = '{bad'`)
	if _, err := s.Runs("a", time.Time{}, 0); err == nil || !strings.Contains(err.Error(), "assertions") {
		t.Errorf("Runs = %v", err)
	}
	if err := s.PutRun(api.Run{ID: "r", JobID: "a", Status: api.RunSucceeded}); err == nil {
		t.Error("PutRun merging into a corrupt row succeeded")
	}
	s.db.Exec(`UPDATE jobs SET annotations = '{bad'`)
	if _, err := s.JobRecords(); err == nil || !strings.Contains(err.Error(), "annotations") {
		t.Errorf("JobRecords = %v", err)
	}
	if _, err := s.UpsertJobsDiff("h", nil, storetest.T0); err == nil {
		t.Error("UpsertJobsDiff over a corrupt row succeeded")
	}
}

func TestPutRunNeedsIDs(t *testing.T) {
	s := openTemp(t)
	for _, r := range []api.Run{{JobID: "a"}, {ID: "r"}} {
		if err := s.PutRun(r); err == nil {
			t.Errorf("PutRun(%+v) accepted", r)
		}
	}
}

func TestResolveAtZeroTimeStaysResolved(t *testing.T) {
	s := openTemp(t)
	if _, _, err := s.OpenAlert(api.Alert{JobID: "a", Kind: api.AlertMissed, Opened: storetest.T0}); err != nil {
		t.Fatal(err)
	}
	if err := s.ResolveAlertKind("a", api.AlertMissed, time.Time{}); err != nil {
		t.Fatal(err)
	}
	if open, _ := s.Alerts(true); len(open) != 0 {
		t.Fatalf("alert resolved at zero time is still open: %+v", open)
	}
}

func TestLegacyUpsertUsesClock(t *testing.T) {
	s := openTemp(t)
	added, _, _, err := s.UpsertJobs("h", []api.JobSpec{{ID: "a", Schedule: "@daily"}})
	if err != nil || len(added) != 1 {
		t.Fatalf("added %v, %v", added, err)
	}
	_, _, changed, err := s.UpsertJobs("h", []api.JobSpec{{ID: "a", Schedule: "@hourly"}})
	if err != nil || len(changed) != 1 || changed[0].Schedule != "@hourly" {
		t.Fatalf("changed %v, %v", changed, err)
	}
	r, _, _ := s.Job("a")
	if !r.FirstSeen.Equal(storetest.T0) {
		t.Fatalf("first seen = %v, want the injected clock", r.FirstSeen)
	}
}

func TestOpenGarbageFile(t *testing.T) {
	path := filepath.Join(t.TempDir(), "junk.db")
	os.WriteFile(path, []byte(strings.Repeat("not sqlite ", 200)), 0o600)
	if s, err := Open(path, nil); err == nil {
		s.Close()
		t.Fatal("opened a non-database file")
	}
}
