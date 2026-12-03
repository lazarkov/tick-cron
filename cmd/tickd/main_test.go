package main

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"tick/api"
)

func envMap(m map[string]string) func(string) string { return func(k string) string { return m[k] } }

func TestParseConfigDefaultsEnvAndFlags(t *testing.T) {
	c, err := parseConfig(nil, envMap(nil), io.Discard)
	if err != nil {
		t.Fatal(err)
	}
	if c.Listen != ":8080" || c.DB != "tickd.db" || c.EvalInterval != 30*time.Second || c.Grace != 5*time.Minute || c.AlertDefault != "" || c.DefaultTZ != "UTC" {
		t.Fatalf("defaults = %+v", c)
	}
	env := envMap(map[string]string{
		"TICKD_ADMIN_TOKEN": "env-admin", "TICKD_DB": "/var/lib/tickd/db", "TICKD_WEBHOOK_URL": "https://hooks.example/x",
		"TICKD_SLACK_WEBHOOK_URL": "https://hooks.slack.example/y", "TICKD_GRACE": "10m",
	})
	c, err = parseConfig([]string{"-db", "/tmp/flag.db", "-eval-interval", "1m"}, env, io.Discard)
	if err != nil {
		t.Fatal(err)
	}
	if c.AdminToken != "env-admin" || c.DB != "/tmp/flag.db" || c.EvalInterval != time.Minute || c.Grace != 10*time.Minute || c.AlertDefault != "webhook,slack" {
		t.Fatalf("env+flags = %+v", c)
	}
	for _, bad := range [][]string{{"-grace", "0s"}, {"extra"}, {"-nope"}} {
		if _, err := parseConfig(bad, envMap(nil), io.Discard); err == nil {
			t.Errorf("parseConfig(%v) accepted", bad)
		}
	}
}

// TestRunServesAndShutsDown starts tickd on an ephemeral loopback port, exercises the API with a
// real SQLite file, and checks graceful shutdown. It never binds a fixed port.
func TestRunServesAndShutsDown(t *testing.T) {
	db := filepath.Join(t.TempDir(), "tickd.db")
	ctx, cancel := context.WithCancel(context.Background())
	addrCh := make(chan string, 1)
	errCh := make(chan error, 1)
	var logs bytes.Buffer
	go func() {
		errCh <- run(ctx, []string{"-listen", "127.0.0.1:0", "-db", db}, envMap(map[string]string{"TICKD_ADMIN_TOKEN": "adm"}),
			&lockedWriter{w: &logs}, func(a string) { addrCh <- a })
	}()
	var base string
	select {
	case a := <-addrCh:
		base = "http://" + a
	case err := <-errCh:
		t.Fatal(err)
	case <-time.After(10 * time.Second):
		t.Fatal("tickd did not start")
	}

	tr := &http.Transport{}
	client := &http.Client{Transport: tr, Timeout: 10 * time.Second}
	call := func(method, path, tok string, body any, into any) int {
		t.Helper()
		b, _ := json.Marshal(body)
		req, _ := http.NewRequest(method, base+path, bytes.NewReader(b))
		if tok != "" {
			req.Header.Set("Authorization", "Bearer "+tok)
		}
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		if into != nil {
			json.NewDecoder(resp.Body).Decode(into)
		}
		return resp.StatusCode
	}
	if code := call("GET", "/healthz", "", nil, nil); code != 200 {
		t.Fatalf("healthz = %d", code)
	}
	var ht api.HostToken
	if code := call("POST", "/v1/hosts/web1/token", "adm", nil, &ht); code != 201 {
		t.Fatalf("mint token = %d", code)
	}
	if code := call("PUT", "/v1/hosts/web1/jobs", ht.Token, []api.JobSpec{{ID: "web1:a", Schedule: "*/5 * * * *"}}, nil); code != 200 {
		t.Fatalf("push = %d", code)
	}
	var jobs []api.JobStatus
	if code := call("GET", "/v1/jobs", "adm", nil, &jobs); code != 200 || len(jobs) != 1 {
		t.Fatalf("jobs = %d %+v", code, jobs)
	}

	// Close client conns first: http.Server.Shutdown waits up to 5s for connections still in StateNew.
	tr.CloseIdleConnections()
	cancel()
	select {
	case err := <-errCh:
		if err != nil {
			t.Fatalf("run returned %v", err)
		}
	case <-time.After(20 * time.Second):
		t.Fatal("tickd did not shut down")
	}
	if !strings.Contains(logs.String(), "tickd shutting down") {
		t.Errorf("logs:\n%s", logs.String())
	}
}

func TestRunRejectsBadConfig(t *testing.T) {
	err := run(context.Background(), []string{"-default-tz", "Nowhere/Land", "-db", filepath.Join(t.TempDir(), "x.db")}, envMap(nil), io.Discard, nil)
	if err == nil {
		t.Fatal("bad timezone accepted")
	}
}

// lockedWriter serialises concurrent log writes from server goroutines.
type lockedWriter struct {
	mu sync.Mutex
	w  io.Writer
}

func (l *lockedWriter) Write(p []byte) (int, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	return l.w.Write(p)
}
