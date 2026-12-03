package controlplane

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"

	"tick/api"
)

const adminTok = "admin-secret"

type apiFixture struct {
	*engineFixture
	srv *httptest.Server
}

func newAPI(t *testing.T, mod ...func(*ServerConfig)) *apiFixture {
	t.Helper()
	ef := newEngineFixture(t)
	cfg := ServerConfig{Store: ef.store, Engine: ef.eng, AdminToken: adminTok}
	for _, m := range mod {
		m(&cfg)
	}
	srv := httptest.NewServer(NewServer(cfg))
	t.Cleanup(srv.Close)
	return &apiFixture{engineFixture: ef, srv: srv}
}

// do sends a request; body may be nil, a string (raw) or any JSON-able value.
func (f *apiFixture) do(t *testing.T, method, path, token string, body any) (int, []byte) {
	t.Helper()
	var rd io.Reader
	switch b := body.(type) {
	case nil:
	case string:
		rd = strings.NewReader(b)
	default:
		js, err := json.Marshal(b)
		if err != nil {
			t.Fatal(err)
		}
		rd = bytes.NewReader(js)
	}
	req, err := http.NewRequest(method, f.srv.URL+path, rd)
	if err != nil {
		t.Fatal(err)
	}
	if token != "" {
		req.Header.Set("Authorization", "Bearer "+token)
	}
	resp, err := f.srv.Client().Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	out, _ := io.ReadAll(resp.Body)
	if ct := resp.Header.Get("Content-Type"); ct != "application/json" {
		t.Errorf("%s %s: content-type %q (body %s)", method, path, ct, out)
	}
	return resp.StatusCode, out
}

func (f *apiFixture) expect(t *testing.T, method, path, token string, body any, code int, into any) {
	t.Helper()
	got, out := f.do(t, method, path, token, body)
	if got != code {
		t.Fatalf("%s %s = %d, want %d: %s", method, path, got, code, out)
	}
	if code >= 400 {
		var e errorBody
		if err := json.Unmarshal(out, &e); err != nil || e.Error == "" {
			t.Fatalf("%s %s: error body not JSON {error}: %s", method, path, out)
		}
	}
	if into != nil {
		if err := json.Unmarshal(out, into); err != nil {
			t.Fatalf("%s %s: decode %s: %v", method, path, out, err)
		}
	}
}

func (f *apiFixture) hostToken(t *testing.T, host string) string {
	t.Helper()
	var ht api.HostToken
	f.expect(t, "POST", "/v1/hosts/"+host+"/token", adminTok, nil, http.StatusCreated, &ht)
	if ht.Host != host || !strings.HasPrefix(ht.Token, "tkh_") {
		t.Fatalf("token = %+v", ht)
	}
	return ht.Token
}

func specs(host string, js ...api.JobSpec) []api.JobSpec {
	for i := range js {
		js[i].Host = host
	}
	return js
}

func TestHealthzAndUnknownRoute(t *testing.T) {
	f := newAPI(t)
	var h map[string]string
	f.expect(t, "GET", "/healthz", "", nil, 200, &h)
	if h["status"] != "ok" {
		t.Fatal(h)
	}
	f.expect(t, "GET", "/v2/nothing", adminTok, nil, 404, nil)
}

func TestAuth(t *testing.T) {
	f := newAPI(t)
	f.expect(t, "GET", "/v1/jobs", "", nil, 401, nil)
	f.expect(t, "GET", "/v1/jobs", "wrong", nil, 401, nil)
	tok := f.hostToken(t, "web1")
	f.expect(t, "GET", "/v1/jobs", tok, nil, 403, nil)
	f.expect(t, "POST", "/v1/hosts/web1/token", tok, nil, 403, nil)
	f.expect(t, "POST", "/v1/runs", "", "[]", 401, nil)
	f.expect(t, "POST", "/v1/runs", tok, "[]", 200, nil)
	f.expect(t, "GET", "/v1/jobs", adminTok, nil, 200, nil)

	// Admin disabled when no admin token is configured.
	g := newAPI(t, func(c *ServerConfig) { c.AdminToken = "" })
	g.expect(t, "GET", "/v1/jobs", "", nil, 401, nil)
	g.expect(t, "GET", "/v1/jobs", "anything", nil, 401, nil)
}

func TestInventoryPushAndAudit(t *testing.T) {
	f := newAPI(t)
	tok := f.hostToken(t, "web1")
	backup := api.JobSpec{ID: "web1:/etc/crontab:3", Name: "backup", Schedule: "every 1h", Command: "/usr/local/bin/backup.sh", Annotations: map[string]string{"late": "15m"}}
	rotate := api.JobSpec{ID: "web1:/etc/cron.d/logs:1", Name: "rotate", Schedule: "every 24h", Command: "logrotate"}

	var res InventoryResult
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", backup, rotate), 200, &res)
	if res != (InventoryResult{Added: 2}) {
		t.Fatalf("first push = %+v", res)
	}
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", backup, rotate), 200, &res)
	if res != (InventoryResult{}) {
		t.Fatalf("identical push = %+v", res)
	}

	backup.Schedule = "every 2h"
	backup.Annotations = map[string]string{"late": "30m", "alert": "slack:#ops"}
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("web1", backup), 200, &res)
	if res != (InventoryResult{Removed: 1, Changed: 1}) {
		t.Fatalf("third push = %+v", res)
	}

	var audit []api.AuditEntry
	f.expect(t, "GET", "/v1/audit?host=web1", adminTok, nil, 200, &audit)
	var msgs []string
	for _, e := range audit {
		if e.Action == "token" {
			continue
		}
		if e.Actor != "host:web1" || e.Host != "web1" || e.JobID == "" || e.At.IsZero() {
			t.Errorf("audit entry = %+v", e)
		}
		msgs = append(msgs, e.Action+": "+e.Message)
	}
	want := []string{
		`changed: changed job backup: schedule "every 1h" -> "every 2h", annotation alert="slack:#ops" added, annotation late "15m" -> "30m"`,
		`removed: removed job rotate: schedule "every 24h"`,
		`added: added job backup: schedule "every 1h", command "/usr/local/bin/backup.sh"`,
		`added: added job rotate: schedule "every 24h", command "logrotate"`,
	}
	if strings.Join(msgs, "\n") != strings.Join(want, "\n") {
		t.Fatalf("audit:\n%s\nwant:\n%s", strings.Join(msgs, "\n"), strings.Join(want, "\n"))
	}
	f.expect(t, "GET", "/v1/audit?limit=1", adminTok, nil, 200, &audit)
	if len(audit) != 1 {
		t.Fatalf("limit ignored: %d", len(audit))
	}
	f.expect(t, "GET", "/v1/audit?limit=-1", adminTok, nil, 400, nil)
}

func TestInventoryValidation(t *testing.T) {
	f := newAPI(t, func(c *ServerConfig) { c.MaxJobs = 2 })
	tok := f.hostToken(t, "web1")
	j := api.JobSpec{ID: "a", Schedule: "every 1h"}
	f.expect(t, "PUT", "/v1/hosts/web2/jobs", tok, specs("", j), 403, nil)
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("web2", j), 400, nil)
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", api.JobSpec{}), 400, nil)
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", j, j), 400, nil)
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", j, api.JobSpec{ID: "b"}, api.JobSpec{ID: "c"}), 413, nil)
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, `{"not":"an array"}`, 400, nil)
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, `[] []`, 400, nil)
	// Admin may push for any host; job IDs owned by another host conflict.
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", j), 200, nil)
	f.expect(t, "PUT", "/v1/hosts/web2/jobs", adminTok, specs("", j), 409, nil)
}

func TestRequestSizeLimit(t *testing.T) {
	f := newAPI(t, func(c *ServerConfig) { c.MaxBodyBytes = 256 })
	tok := f.hostToken(t, "web1")
	big := `[{"run":{"id":"r","job_id":"j","status":"failed","stdout_tail":"` + strings.Repeat("x", 512) + `"}}]`
	f.expect(t, "POST", "/v1/runs", tok, big, 413, nil)
}

func run1(id, job string, start time.Time, st api.RunStatus) api.RunEvent {
	r := api.Run{ID: id, JobID: job, Scheduled: start, Started: start, Status: st, Attempt: 1}
	if st != api.RunStarted {
		r.Finished = start.Add(time.Minute)
	}
	if st == api.RunFailed {
		r.ExitCode = 1
	}
	return api.RunEvent{Run: r}
}

func TestRunsIngestAlertsAndQueries(t *testing.T) {
	f := newAPI(t)
	tok := f.hostToken(t, "web1")
	jobID := "web1:/etc/crontab:3"
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", api.JobSpec{ID: jobID, Name: "backup", Schedule: "every 1h"}), 200, nil)

	var ir IngestResult
	batch := []api.RunEvent{run1("r1", jobID, t0.Add(time.Hour), api.RunStarted), run1("r1", jobID, t0.Add(time.Hour), api.RunFailed)}
	f.expect(t, "POST", "/v1/runs", tok, batch, 200, &ir)
	if ir.Accepted != 2 {
		t.Fatal(ir)
	}
	var alerts []api.Alert
	f.expect(t, "GET", "/v1/alerts?open=true", adminTok, nil, 200, &alerts)
	if len(alerts) != 1 || alerts[0].Kind != api.AlertFailed || alerts[0].JobID != jobID {
		t.Fatalf("alerts = %+v", alerts)
	}
	if n := f.rec.all(); len(n) != 1 || n[0].Job.Name != "backup" {
		t.Fatalf("notifications = %+v", n)
	}

	// Job listing: inventory + state, with ?host filter.
	var jobs []api.JobStatus
	f.expect(t, "GET", "/v1/jobs", adminTok, nil, 200, &jobs)
	if len(jobs) != 1 || jobs[0].Name != "backup" || jobs[0].Host != "web1" || jobs[0].LastRun == nil ||
		jobs[0].LastRun.Status != api.RunFailed || len(jobs[0].OpenAlerts) != 1 || jobs[0].NextExpected == nil ||
		!jobs[0].NextExpected.Equal(t0.Add(2*time.Hour)) || jobs[0].FirstSeen.IsZero() {
		t.Fatalf("jobs = %+v", jobs)
	}
	f.expect(t, "GET", "/v1/jobs?host=db1", adminTok, nil, 200, &jobs)
	if len(jobs) != 0 {
		t.Fatalf("host filter: %+v", jobs)
	}

	f.expect(t, "POST", "/v1/runs", tok, []api.RunEvent{run1("r2", jobID, t0.Add(2*time.Hour), api.RunSucceeded)}, 200, nil)
	f.expect(t, "GET", "/v1/alerts?open=true", adminTok, nil, 200, &alerts)
	if len(alerts) != 0 {
		t.Fatalf("not resolved: %+v", alerts)
	}
	f.expect(t, "GET", "/v1/alerts", adminTok, nil, 200, &alerts)
	if len(alerts) != 1 || alerts[0].Resolved.IsZero() {
		t.Fatalf("history: %+v", alerts)
	}
	f.expect(t, "GET", "/v1/alerts?job=other", adminTok, nil, 200, &alerts)
	if len(alerts) != 0 {
		t.Fatal("job filter")
	}
	f.expect(t, "GET", "/v1/alerts?open=maybe", adminTok, nil, 400, nil)

	// Runs: path-escaped job IDs with slashes, limit, since.
	var runs []api.Run
	path := "/v1/jobs/" + url.PathEscape(jobID) + "/runs"
	f.expect(t, "GET", path, adminTok, nil, 200, &runs)
	if len(runs) != 2 || runs[0].ID != "r2" || runs[0].Host != "web1" {
		t.Fatalf("runs = %+v", runs)
	}
	f.expect(t, "GET", path+"?limit=1", adminTok, nil, 200, &runs)
	if len(runs) != 1 {
		t.Fatal("limit")
	}
	f.expect(t, "GET", path+"?since="+url.QueryEscape(t0.Add(90*time.Minute).Format(time.RFC3339)), adminTok, nil, 200, &runs)
	if len(runs) != 1 || runs[0].ID != "r2" {
		t.Fatalf("since: %+v", runs)
	}
	f.expect(t, "GET", path+"?since=yesterday", adminTok, nil, 400, nil)
	f.expect(t, "GET", path+"?limit=x", adminTok, nil, 400, nil)
	f.expect(t, "GET", "/v1/jobs/nope/runs", adminTok, nil, 404, nil)
}

func TestRunsValidation(t *testing.T) {
	f := newAPI(t, func(c *ServerConfig) { c.MaxBatch = 2 })
	web1 := f.hostToken(t, "web1")
	web2 := f.hostToken(t, "web2")
	f.expect(t, "PUT", "/v1/hosts/web2/jobs", web2, specs("", api.JobSpec{ID: "web2:x", Schedule: "every 1h"}), 200, nil)

	ok := run1("r1", "web1:a", t0, api.RunSucceeded)
	bad := run1("r2", "web1:a", t0, "exploded")
	f.expect(t, "POST", "/v1/runs", web1, []api.RunEvent{ok, bad}, 400, nil)
	if _, found, _ := f.store.LastRun("web1:a"); found {
		t.Fatal("rejected batch was partially applied")
	}
	f.expect(t, "POST", "/v1/runs", web1, []api.RunEvent{{Run: api.Run{JobID: "j", Status: api.RunSucceeded}}}, 400, nil)
	f.expect(t, "POST", "/v1/runs", web1, []api.RunEvent{ok, ok, ok}, 413, nil)
	f.expect(t, "POST", "/v1/runs", web1, `[{"run":`, 400, nil)

	spoof := ok
	spoof.Run.Host = "web2"
	f.expect(t, "POST", "/v1/runs", web1, []api.RunEvent{spoof}, 403, nil)
	f.expect(t, "POST", "/v1/runs", web1, []api.RunEvent{run1("r3", "web2:x", t0, api.RunFailed)}, 403, nil)
	// Admin may post on behalf of a host.
	f.expect(t, "POST", "/v1/runs", adminTok, []api.RunEvent{spoof}, 200, nil)

	// Output tails are capped server-side, keeping the end.
	long := run1("r4", "web1:a", t0.Add(time.Hour), api.RunFailed)
	long.Run.StderrTail = strings.Repeat("a", MaxTailBytes) + "THE END"
	f.expect(t, "POST", "/v1/runs", web1, []api.RunEvent{long}, 200, nil)
	got, _, _ := f.store.LastRun("web1:a")
	if len(got.StderrTail) != MaxTailBytes || !strings.HasSuffix(got.StderrTail, "THE END") || got.Host != "web1" {
		t.Fatalf("tail len=%d host=%q", len(got.StderrTail), got.Host)
	}
}

func TestPingHeartbeats(t *testing.T) {
	f := newAPI(t)
	job := api.JobSpec{ID: "gha:deploy", Name: "nightly deploy", Schedule: "every 24h", Annotations: map[string]string{"ping": "p-123"}}
	f.expect(t, "PUT", "/v1/hosts/gha/jobs", adminTok, specs("", job), 200, nil)

	f.expect(t, "POST", "/v1/ping/unknown", "", nil, 404, nil)

	f.clock.Set(t0.Add(time.Hour))
	var start, done PingResult
	f.expect(t, "POST", "/v1/ping/p-123/start", "", nil, 200, &start)
	f.clock.Set(t0.Add(time.Hour + 3*time.Minute))
	f.expect(t, "POST", "/v1/ping/p-123", "", "deployed v42", 200, &done)
	if start.RunID == "" || done.RunID != start.RunID {
		t.Fatalf("start %q and success %q should be one run", start.RunID, done.RunID)
	}
	r, _, _ := f.store.LastRun("gha:deploy")
	if r.Status != api.RunSucceeded || r.Finished.Sub(r.Started) != 3*time.Minute || r.StdoutTail != "deployed v42" || r.Host != "gha" {
		t.Fatalf("run = %+v", r)
	}

	// A bare /fail creates a failed run and opens an alert; success resolves it.
	f.clock.Set(t0.Add(25 * time.Hour))
	var fail PingResult
	f.expect(t, "POST", "/v1/ping/p-123/fail", "", nil, 200, &fail)
	if fail.RunID == done.RunID {
		t.Fatal("fail reused a finished run")
	}
	if _, ok := f.open(t)[api.AlertFailed]; !ok {
		t.Fatal("no failed alert from /fail")
	}
	f.clock.Set(t0.Add(26 * time.Hour))
	f.expect(t, "POST", "/v1/ping/p-123", "", nil, 200, nil)
	if len(f.open(t)) != 0 {
		t.Fatal("success ping did not resolve")
	}
	f.expect(t, "GET", "/v1/ping/p-123", "", nil, 405, nil) // POST only
}

func TestRemovedJobAlertsResolve(t *testing.T) {
	f := newAPI(t)
	tok := f.hostToken(t, "web1")
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, specs("", api.JobSpec{ID: "a", Schedule: "every 1h"}), 200, nil)
	f.eval(t, t0.Add(3*time.Hour))
	if len(f.open(t)) != 1 {
		t.Fatal("expected missed alert")
	}
	f.expect(t, "PUT", "/v1/hosts/web1/jobs", tok, []api.JobSpec{}, 200, nil)
	if len(f.open(t)) != 0 {
		t.Fatal("removed job still has open alerts")
	}
}

func TestWrongMethodOnKnownPath(t *testing.T) {
	f := newAPI(t)
	for _, tc := range []struct {
		method, path, allow string
	}{
		{"GET", "/v1/runs", "POST"},
		{"DELETE", "/v1/runs", "POST"},
		{"GET", "/v1/hosts/web1/jobs", "PUT"},
		{"POST", "/v1/hosts/web1/jobs", "PUT"},
		{"GET", "/v1/ping/abc", "POST"},
		{"GET", "/v1/ping/abc/start", "POST"},
		{"POST", "/v1/jobs", "GET, HEAD"},
		{"PUT", "/v1/jobs/x/runs", "GET, HEAD"},
		{"DELETE", "/v1/alerts", "GET, HEAD"},
		{"POST", "/healthz", "GET, HEAD"},
	} {
		req, _ := http.NewRequest(tc.method, f.srv.URL+tc.path, nil)
		resp, err := f.srv.Client().Do(req)
		if err != nil {
			t.Fatal(err)
		}
		body, _ := io.ReadAll(resp.Body)
		resp.Body.Close()
		if resp.StatusCode != http.StatusMethodNotAllowed {
			t.Errorf("%s %s = %d, want 405: %s", tc.method, tc.path, resp.StatusCode, body)
			continue
		}
		if got := resp.Header.Get("Allow"); got != tc.allow {
			t.Errorf("%s %s: Allow = %q, want %q", tc.method, tc.path, got, tc.allow)
		}
		var e errorBody
		if json.Unmarshal(body, &e) != nil || !strings.Contains(e.Error, "not allowed") {
			t.Errorf("%s %s: body %s", tc.method, tc.path, body)
		}
	}
	// Unknown paths stay 404 whatever the method.
	for _, m := range []string{"GET", "POST", "DELETE"} {
		f.expect(t, m, "/v1/nope", adminTok, nil, 404, nil)
		f.expect(t, m, "/v1/hosts/web1/other", adminTok, nil, 404, nil)
	}
}
