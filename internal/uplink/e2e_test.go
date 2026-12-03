package uplink

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"tick/api"
	"tick/controlplane"
)

// TestAgainstControlPlane drives the real tickd handler (in-memory store) through an outage.
func TestAgainstControlPlane(t *testing.T) {
	now := time.Date(2026, 3, 1, 3, 0, 0, 0, time.UTC)
	clock := controlplane.ClockFunc(func() time.Time { return now })
	store := controlplane.NewMemStore(clock.Now)
	sched := controlplane.NextFunc(func(_, _ string, after time.Time) (time.Time, error) {
		return after.Truncate(time.Hour).Add(time.Hour), nil
	})
	eng := controlplane.NewEngine(controlplane.EngineConfig{Store: store, Scheduler: sched, Clock: clock})
	handler := controlplane.NewServer(controlplane.ServerConfig{Store: store, Engine: eng, AdminToken: "admin"})

	tok := controlplane.NewToken("tkh_")
	if err := store.PutHostToken("web1", controlplane.HashToken(tok), now); err != nil {
		t.Fatal(err)
	}
	up := true
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !up {
			http.Error(w, "maintenance", http.StatusServiceUnavailable)
			return
		}
		handler.ServeHTTP(w, r)
	}))
	defer srv.Close()

	c, _ := newClient(t, srv.URL, func(cfg *Config) { cfg.Token = tok })
	ctx := context.Background()
	jobs := []api.JobSpec{{ID: "web1:/etc/crontab:3", Name: "backup", Schedule: "0 * * * *"}}
	if err := c.PushInventory(ctx, jobs); err != nil {
		t.Fatal(err)
	}

	up = false
	start := now.Add(time.Hour)
	c.Enqueue(
		api.RunEvent{Run: api.Run{ID: "r1", JobID: jobs[0].ID, Scheduled: start, Started: start, Status: api.RunStarted}},
		api.RunEvent{Run: api.Run{ID: "r1", JobID: jobs[0].ID, Scheduled: start, Started: start, Finished: start.Add(time.Minute), Status: api.RunFailed, ExitCode: 2}},
	)
	if err := c.Flush(ctx); !errors.Is(err, ErrSpooled) {
		t.Fatalf("offline flush = %v", err)
	}
	up = true
	if err := c.Flush(ctx); err != nil {
		t.Fatal(err)
	}
	r, ok, _ := store.LastRun(jobs[0].ID)
	if !ok || r.Status != api.RunFailed || r.Host != "web1" || r.ExitCode != 2 {
		t.Fatalf("run = %+v", r)
	}
	open, _ := store.Alerts(true)
	if len(open) != 1 || open[0].Kind != api.AlertFailed {
		t.Fatalf("alerts = %+v", open)
	}
	audit, _ := store.AuditLog("web1", 0)
	if len(audit) != 1 || audit[0].Action != "added" || audit[0].Actor != "host:web1" {
		t.Fatalf("audit = %+v", audit)
	}
}
