package controlplane

import (
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"time"

	"tick/api"
)

// Server limits (defaults for ServerConfig).
const (
	DefaultMaxBodyBytes = 4 << 20 // 4 MiB per request
	DefaultMaxBatch     = 1000    // RunEvents per POST /v1/runs
	DefaultMaxJobs      = 10000   // JobSpecs per inventory push
	MaxTailBytes        = 64 << 10
	MaxPingBodyBytes    = 10 << 10
	DefaultRunsLimit    = 50
	MaxRunsLimit        = 1000
)

// ServerConfig configures the HTTP API.
type ServerConfig struct {
	Store        Store
	Engine       *Engine
	AdminToken   string // "" disables admin access
	MaxBodyBytes int64
	MaxBatch     int
	MaxJobs      int
	Logger       *slog.Logger
}

// Server is the tickd HTTP JSON API.
type Server struct {
	cfg ServerConfig
	log *slog.Logger
	mux *http.ServeMux
}

// NewServer builds the API handler.
func NewServer(cfg ServerConfig) *Server {
	if cfg.MaxBodyBytes <= 0 {
		cfg.MaxBodyBytes = DefaultMaxBodyBytes
	}
	if cfg.MaxBatch <= 0 {
		cfg.MaxBatch = DefaultMaxBatch
	}
	if cfg.MaxJobs <= 0 {
		cfg.MaxJobs = DefaultMaxJobs
	}
	s := &Server{cfg: cfg, log: cfg.Logger, mux: http.NewServeMux()}
	if s.log == nil {
		s.log = discardLogger()
	}
	m := s.mux
	m.HandleFunc("GET /healthz", s.healthz)
	m.HandleFunc("POST /v1/runs", s.auth(s.postRuns))
	m.HandleFunc("PUT /v1/hosts/{host}/jobs", s.auth(s.putJobs))
	m.HandleFunc("POST /v1/hosts/{host}/token", s.admin(s.postHostToken))
	m.HandleFunc("POST /v1/ping/{token}", s.ping(api.RunSucceeded))
	m.HandleFunc("POST /v1/ping/{token}/start", s.ping(api.RunStarted))
	m.HandleFunc("POST /v1/ping/{token}/fail", s.ping(api.RunFailed))
	m.HandleFunc("GET /v1/jobs", s.admin(s.getJobs))
	m.HandleFunc("GET /v1/jobs/{id}/runs", s.admin(s.getRuns))
	m.HandleFunc("GET /v1/alerts", s.admin(s.getAlerts))
	m.HandleFunc("GET /v1/audit", s.admin(s.getAudit))
	m.HandleFunc("/", s.notFound)
	return s
}

// probeMethods are the methods tried when deciding between 404 and 405.
var probeMethods = []string{http.MethodGet, http.MethodHead, http.MethodPost, http.MethodPut, http.MethodPatch, http.MethodDelete}

// notFound is the catch-all. Because "/" matches every method, ServeMux never produces a 405
// itself; so for a path some other method would route, answer 405 with an Allow header.
func (s *Server) notFound(w http.ResponseWriter, r *http.Request) {
	var allow []string
	for _, m := range probeMethods {
		if m == r.Method {
			continue
		}
		probe := r.Clone(r.Context())
		probe.Method = m
		if _, pat := s.mux.Handler(probe); pat != "" && pat != "/" {
			allow = append(allow, m)
		}
	}
	if len(allow) > 0 {
		w.Header().Set("Allow", strings.Join(allow, ", "))
		writeErr(w, http.StatusMethodNotAllowed, "method %s not allowed on %s", r.Method, r.URL.Path)
		return
	}
	writeErr(w, http.StatusNotFound, "no such endpoint")
}

// ServeHTTP implements http.Handler: request size limit, then routing.
func (s *Server) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	r.Body = http.MaxBytesReader(w, r.Body, s.cfg.MaxBodyBytes)
	s.mux.ServeHTTP(w, r)
}

// ---- helpers ----

type errorBody struct {
	Error string `json:"error"`
}

func writeJSON(w http.ResponseWriter, code int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(code)
	_ = json.NewEncoder(w).Encode(v)
}

func writeErr(w http.ResponseWriter, code int, format string, args ...any) {
	writeJSON(w, code, errorBody{Error: fmt.Sprintf(format, args...)})
}

func (s *Server) internal(w http.ResponseWriter, r *http.Request, err error) {
	s.log.Error("request failed", "method", r.Method, "path", r.URL.Path, "err", err)
	writeErr(w, http.StatusInternalServerError, "internal error")
}

// decode reads one JSON value from the body, mapping oversize bodies to 413.
func decode(w http.ResponseWriter, r *http.Request, v any) bool {
	dec := json.NewDecoder(r.Body)
	if err := dec.Decode(v); err != nil {
		var mbe *http.MaxBytesError
		if errors.As(err, &mbe) {
			writeErr(w, http.StatusRequestEntityTooLarge, "request body exceeds %d bytes", mbe.Limit)
			return false
		}
		writeErr(w, http.StatusBadRequest, "invalid JSON: %v", err)
		return false
	}
	if dec.More() {
		writeErr(w, http.StatusBadRequest, "invalid JSON: trailing data")
		return false
	}
	return true
}

// principal is the authenticated caller.
type principal struct {
	admin bool
	host  string
}

func (p principal) actor() string {
	if p.admin {
		return "admin"
	}
	return "host:" + p.host
}

type ctxKey struct{}

// HashToken returns the hex SHA-256 under which host tokens are stored.
func HashToken(tok string) string {
	sum := sha256.Sum256([]byte(tok))
	return hex.EncodeToString(sum[:])
}

func bearer(r *http.Request) string {
	h := r.Header.Get("Authorization")
	if len(h) > 7 && strings.EqualFold(h[:7], "bearer ") {
		return strings.TrimSpace(h[7:])
	}
	return ""
}

func (s *Server) authenticate(r *http.Request) (principal, bool, error) {
	tok := bearer(r)
	if tok == "" {
		return principal{}, false, nil
	}
	if s.cfg.AdminToken != "" && subtle.ConstantTimeCompare([]byte(tok), []byte(s.cfg.AdminToken)) == 1 {
		return principal{admin: true}, true, nil
	}
	host, ok, err := s.cfg.Store.HostByTokenHash(HashToken(tok))
	if err != nil || !ok {
		return principal{}, false, err
	}
	return principal{host: host}, true, nil
}

type authedHandler func(w http.ResponseWriter, r *http.Request, p principal)

func (s *Server) auth(h authedHandler) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		p, ok, err := s.authenticate(r)
		if err != nil {
			s.internal(w, r, err)
			return
		}
		if !ok {
			w.Header().Set("WWW-Authenticate", `Bearer realm="tickd"`)
			writeErr(w, http.StatusUnauthorized, "missing or invalid bearer token")
			return
		}
		h(w, r, p)
	}
}

func (s *Server) admin(h authedHandler) http.HandlerFunc {
	return s.auth(func(w http.ResponseWriter, r *http.Request, p principal) {
		if !p.admin {
			writeErr(w, http.StatusForbidden, "admin token required")
			return
		}
		h(w, r, p)
	})
}

// NewToken returns a random token with the given prefix.
func NewToken(prefix string) string {
	b := make([]byte, 24)
	if _, err := rand.Read(b); err != nil {
		panic(err) // crypto/rand never fails on supported platforms
	}
	return prefix + hex.EncodeToString(b)
}

func truncate(s string, n int) string {
	if len(s) <= n {
		return s
	}
	return s[len(s)-n:] // keep the tail: the end of the output is what explains a failure
}

// ---- handlers ----

func (s *Server) healthz(w http.ResponseWriter, _ *http.Request) {
	writeJSON(w, http.StatusOK, map[string]string{"status": "ok"})
}

var validStatus = map[api.RunStatus]bool{
	api.RunStarted: true, api.RunSucceeded: true, api.RunFailed: true,
	api.RunTimedOut: true, api.RunSkipped: true, api.RunObserved: true,
}

// IngestResult is the response to POST /v1/runs.
type IngestResult struct {
	Accepted int `json:"accepted"`
}

func (s *Server) postRuns(w http.ResponseWriter, r *http.Request, p principal) {
	var events []api.RunEvent
	if !decode(w, r, &events) {
		return
	}
	if len(events) > s.cfg.MaxBatch {
		writeErr(w, http.StatusRequestEntityTooLarge, "batch of %d events exceeds %d", len(events), s.cfg.MaxBatch)
		return
	}
	// Validate the whole batch first so a bad event cannot half-apply it.
	runs := make([]api.Run, 0, len(events))
	for i, ev := range events {
		run := ev.Run
		if run.ID == "" || run.JobID == "" {
			writeErr(w, http.StatusBadRequest, "event %d: run.id and run.job_id are required", i)
			return
		}
		if !validStatus[run.Status] {
			writeErr(w, http.StatusBadRequest, "event %d: unknown status %q", i, run.Status)
			return
		}
		if run.Host == "" {
			run.Host = p.host
		}
		if !p.admin {
			if run.Host != p.host {
				writeErr(w, http.StatusForbidden, "event %d: host %q does not match token host %q", i, run.Host, p.host)
				return
			}
			if rec, ok, err := s.cfg.Store.Job(run.JobID); err != nil {
				s.internal(w, r, err)
				return
			} else if ok && rec.Spec.Host != p.host {
				writeErr(w, http.StatusForbidden, "event %d: job %q belongs to another host", i, run.JobID)
				return
			}
		}
		run.StdoutTail = truncate(run.StdoutTail, MaxTailBytes)
		run.StderrTail = truncate(run.StderrTail, MaxTailBytes)
		runs = append(runs, run)
	}
	for _, run := range runs {
		if err := s.cfg.Store.PutRun(run); err != nil {
			s.internal(w, r, err)
			return
		}
		if err := s.cfg.Engine.ObserveRun(r.Context(), run); err != nil {
			s.log.Error("observe run", "run", run.ID, "job", run.JobID, "err", err)
		}
	}
	writeJSON(w, http.StatusOK, IngestResult{Accepted: len(runs)})
}

// InventoryResult is the response to PUT /v1/hosts/{host}/jobs.
type InventoryResult struct {
	Added   int `json:"added"`
	Removed int `json:"removed"`
	Changed int `json:"changed"`
}

func (s *Server) putJobs(w http.ResponseWriter, r *http.Request, p principal) {
	host := r.PathValue("host")
	if !p.admin && p.host != host {
		writeErr(w, http.StatusForbidden, "token for host %q cannot push inventory for %q", p.host, host)
		return
	}
	var jobs []api.JobSpec
	if !decode(w, r, &jobs) {
		return
	}
	if len(jobs) > s.cfg.MaxJobs {
		writeErr(w, http.StatusRequestEntityTooLarge, "inventory of %d jobs exceeds %d", len(jobs), s.cfg.MaxJobs)
		return
	}
	seen := map[string]bool{}
	for i := range jobs {
		j := &jobs[i]
		if j.ID == "" {
			writeErr(w, http.StatusBadRequest, "job %d: id is required", i)
			return
		}
		if seen[j.ID] {
			writeErr(w, http.StatusBadRequest, "job %d: duplicate id %q", i, j.ID)
			return
		}
		seen[j.ID] = true
		if j.Host == "" {
			j.Host = host
		}
		if j.Host != host {
			writeErr(w, http.StatusBadRequest, "job %q: host %q does not match path host %q", j.ID, j.Host, host)
			return
		}
	}
	now := s.cfg.Engine.Now()
	d, err := s.cfg.Store.UpsertJobsDiff(host, jobs, now)
	if errors.Is(err, ErrConflict) {
		writeErr(w, http.StatusConflict, "%v", err)
		return
	}
	if err != nil {
		s.internal(w, r, err)
		return
	}
	actor := p.actor()
	audit := func(jobID, action, msg string) {
		e := api.AuditEntry{Host: host, At: now, Actor: actor, JobID: jobID, Action: action, Message: msg}
		if err := s.cfg.Store.AddAudit(e); err != nil {
			s.log.Error("audit write failed", "host", host, "job", jobID, "err", err)
		}
	}
	for _, j := range d.Added {
		audit(j.ID, "added", fmt.Sprintf("added job %s: schedule %q%s, command %q", j.Name, j.Schedule, tzSuffix(j.Timezone), j.Command))
	}
	for _, j := range d.Removed {
		audit(j.ID, "removed", fmt.Sprintf("removed job %s: schedule %q%s", j.Name, j.Schedule, tzSuffix(j.Timezone)))
		if err := s.cfg.Engine.JobRemoved(r.Context(), j, now); err != nil {
			s.log.Error("resolve alerts of removed job", "job", j.ID, "err", err)
		}
	}
	for _, c := range d.Changed {
		audit(c.New.ID, "changed", fmt.Sprintf("changed job %s: %s", c.New.Name, describeChange(c.Old, c.New)))
		if ScheduleChanged(c.Old, c.New) {
			if err := s.cfg.Engine.ScheduleChanged(r.Context(), c.New, now); err != nil {
				s.log.Error("resolve missed alert after schedule change", "job", c.New.ID, "err", err)
			}
		}
	}
	writeJSON(w, http.StatusOK, InventoryResult{Added: len(d.Added), Removed: len(d.Removed), Changed: len(d.Changed)})
}

func tzSuffix(tz string) string {
	if tz == "" {
		return ""
	}
	return " (" + tz + ")"
}

// describeChange lists the fields that differ, e.g. `schedule "0 2 * * *" -> "0 3 * * *"`.
func describeChange(a, b api.JobSpec) string {
	var parts []string
	field := func(name, x, y string) {
		if x != y {
			parts = append(parts, fmt.Sprintf("%s %q -> %q", name, x, y))
		}
	}
	field("schedule", a.Schedule, b.Schedule)
	field("timezone", a.Timezone, b.Timezone)
	field("command", a.Command, b.Command)
	field("user", a.User, b.User)
	field("name", a.Name, b.Name)
	field("source", a.Source, b.Source)
	keys := map[string]bool{}
	for k := range a.Annotations {
		keys[k] = true
	}
	for k := range b.Annotations {
		keys[k] = true
	}
	sorted := make([]string, 0, len(keys))
	for k := range keys {
		sorted = append(sorted, k)
	}
	sort.Strings(sorted)
	for _, k := range sorted {
		x, xok := a.Annotations[k]
		y, yok := b.Annotations[k]
		switch {
		case xok && !yok:
			parts = append(parts, fmt.Sprintf("annotation %s removed (was %q)", k, x))
		case !xok && yok:
			parts = append(parts, fmt.Sprintf("annotation %s=%q added", k, y))
		case x != y:
			parts = append(parts, fmt.Sprintf("annotation %s %q -> %q", k, x, y))
		}
	}
	return strings.Join(parts, ", ")
}

func (s *Server) postHostToken(w http.ResponseWriter, r *http.Request, _ principal) {
	host := r.PathValue("host")
	tok := NewToken("tkh_")
	if err := s.cfg.Store.PutHostToken(host, HashToken(tok), s.cfg.Engine.Now()); err != nil {
		s.internal(w, r, err)
		return
	}
	_ = s.cfg.Store.AddAudit(api.AuditEntry{Host: host, At: s.cfg.Engine.Now(), Actor: "admin", Action: "token", Message: "minted host token"})
	writeJSON(w, http.StatusCreated, api.HostToken{Host: host, Token: tok})
}

// PingResult is the response to POST /v1/ping/{token}[/start|/fail].
type PingResult struct {
	OK    bool   `json:"ok"`
	RunID string `json:"run_id"`
}

// ping records a heartbeat for a job identified by its "ping" annotation. The URL token is the
// credential (as with Healthchecks-style pings), so no bearer token is required.
func (s *Server) ping(status api.RunStatus) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		job, ok, err := s.cfg.Store.JobByPingToken(r.PathValue("token"))
		if err != nil {
			s.internal(w, r, err)
			return
		}
		if !ok {
			writeErr(w, http.StatusNotFound, "unknown ping token")
			return
		}
		body, err := io.ReadAll(r.Body)
		if err != nil {
			var mbe *http.MaxBytesError
			if errors.As(err, &mbe) {
				writeErr(w, http.StatusRequestEntityTooLarge, "request body exceeds %d bytes", mbe.Limit)
				return
			}
			writeErr(w, http.StatusBadRequest, "reading body: %v", err)
			return
		}
		now := s.cfg.Engine.Now()
		run := api.Run{ID: NewToken("hb_"), JobID: job.ID, Host: job.Host, Started: now, Status: status, Attempt: 1}
		if status != api.RunStarted {
			// Close the run opened by /start, if it is the job's latest run.
			if last, ok, err := s.cfg.Store.LastRun(job.ID); err != nil {
				s.internal(w, r, err)
				return
			} else if ok && last.Status == api.RunStarted {
				run.ID, run.Started, run.Scheduled = last.ID, last.Started, last.Scheduled
			}
			run.Finished = now
			if status == api.RunFailed {
				run.ExitCode = 1
				run.Reason = "heartbeat /fail"
			}
		}
		run.StdoutTail = truncate(string(body), MaxPingBodyBytes)
		if err := s.cfg.Store.PutRun(run); err != nil {
			s.internal(w, r, err)
			return
		}
		if err := s.cfg.Engine.ObserveRun(r.Context(), run); err != nil {
			s.log.Error("observe heartbeat", "job", job.ID, "err", err)
		}
		writeJSON(w, http.StatusOK, PingResult{OK: true, RunID: run.ID})
	}
}

func (s *Server) getJobs(w http.ResponseWriter, r *http.Request, _ principal) {
	host := r.URL.Query().Get("host")
	recs, err := s.cfg.Store.JobRecords()
	if err != nil {
		s.internal(w, r, err)
		return
	}
	out := []api.JobStatus{}
	for _, rec := range recs {
		if host != "" && rec.Spec.Host != host {
			continue
		}
		js := api.JobStatus{JobSpec: rec.Spec, FirstSeen: rec.FirstSeen}
		if last, ok, err := s.cfg.Store.LastRun(rec.Spec.ID); err != nil {
			s.internal(w, r, err)
			return
		} else if ok {
			js.LastRun = &last
		}
		if rec.Spec.Schedule != "" {
			next, err := s.cfg.Engine.NextExpected(rec)
			switch {
			case errors.Is(err, ErrNoSchedule):
			case err != nil:
				js.ScheduleError = err.Error()
			case !next.IsZero():
				js.NextExpected = &next
			}
		}
		alerts, err := s.cfg.Store.JobAlerts(rec.Spec.ID, true)
		if err != nil {
			s.internal(w, r, err)
			return
		}
		for _, a := range alerts {
			js.OpenAlerts = append(js.OpenAlerts, a.Kind)
		}
		out = append(out, js)
	}
	writeJSON(w, http.StatusOK, out)
}

func intParam(r *http.Request, name string, def, max int) (int, error) {
	v := r.URL.Query().Get(name)
	if v == "" {
		return def, nil
	}
	n, err := strconv.Atoi(v)
	if err != nil || n <= 0 {
		return 0, fmt.Errorf("%s must be a positive integer", name)
	}
	if n > max {
		n = max
	}
	return n, nil
}

func (s *Server) getRuns(w http.ResponseWriter, r *http.Request, _ principal) {
	id := r.PathValue("id")
	limit, err := intParam(r, "limit", DefaultRunsLimit, MaxRunsLimit)
	if err != nil {
		writeErr(w, http.StatusBadRequest, "%v", err)
		return
	}
	var since time.Time
	if v := r.URL.Query().Get("since"); v != "" {
		if since, err = time.Parse(time.RFC3339, v); err != nil {
			writeErr(w, http.StatusBadRequest, "since must be RFC 3339: %v", err)
			return
		}
	}
	runs, err := s.cfg.Store.Runs(id, since, limit)
	if err != nil {
		s.internal(w, r, err)
		return
	}
	if len(runs) == 0 {
		if _, ok, err := s.cfg.Store.Job(id); err != nil {
			s.internal(w, r, err)
			return
		} else if !ok {
			writeErr(w, http.StatusNotFound, "unknown job %q", id)
			return
		}
	}
	if runs == nil {
		runs = []api.Run{}
	}
	writeJSON(w, http.StatusOK, runs)
}

func (s *Server) getAlerts(w http.ResponseWriter, r *http.Request, _ principal) {
	q := r.URL.Query()
	openOnly := false
	if v := q.Get("open"); v != "" {
		b, err := strconv.ParseBool(v)
		if err != nil {
			writeErr(w, http.StatusBadRequest, "open must be a boolean")
			return
		}
		openOnly = b
	}
	var alerts []api.Alert
	var err error
	if job := q.Get("job"); job != "" {
		alerts, err = s.cfg.Store.JobAlerts(job, openOnly)
	} else {
		alerts, err = s.cfg.Store.Alerts(openOnly)
	}
	if err != nil {
		s.internal(w, r, err)
		return
	}
	if alerts == nil {
		alerts = []api.Alert{}
	}
	writeJSON(w, http.StatusOK, alerts)
}

func (s *Server) getAudit(w http.ResponseWriter, r *http.Request, _ principal) {
	limit, err := intParam(r, "limit", 100, MaxRunsLimit)
	if err != nil {
		writeErr(w, http.StatusBadRequest, "%v", err)
		return
	}
	entries, err := s.cfg.Store.AuditLog(r.URL.Query().Get("host"), limit)
	if err != nil {
		s.internal(w, r, err)
		return
	}
	if entries == nil {
		entries = []api.AuditEntry{}
	}
	writeJSON(w, http.StatusOK, entries)
}
