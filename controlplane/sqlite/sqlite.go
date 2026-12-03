// Package sqlite is the SQLite implementation of controlplane.Store (pure Go, modernc.org/sqlite).
package sqlite

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"strings"
	"time"

	_ "modernc.org/sqlite" // registers the "sqlite" driver

	"tick/api"
	"tick/controlplane"
)

// migrations are applied in order; index+1 is the schema version. Never edit a shipped entry.
var migrations = []string{
	// 1: initial schema
	`CREATE TABLE jobs (
		id                  TEXT PRIMARY KEY,
		host                TEXT NOT NULL,
		name                TEXT NOT NULL DEFAULT '',
		schedule            TEXT NOT NULL DEFAULT '',
		timezone            TEXT NOT NULL DEFAULT '',
		command             TEXT NOT NULL DEFAULT '',
		user                TEXT NOT NULL DEFAULT '',
		source              TEXT NOT NULL DEFAULT '',
		annotations         TEXT NOT NULL DEFAULT '{}',
		ping_token          TEXT NOT NULL DEFAULT '',
		first_seen          INTEGER NOT NULL,
		schedule_changed_at INTEGER NOT NULL
	);
	CREATE INDEX jobs_host ON jobs(host);
	CREATE INDEX jobs_ping ON jobs(ping_token) WHERE ping_token <> '';

	CREATE TABLE runs (
		id          TEXT PRIMARY KEY,
		job_id      TEXT NOT NULL,
		host        TEXT NOT NULL DEFAULT '',
		scheduled   INTEGER NOT NULL DEFAULT 0,
		started     INTEGER NOT NULL DEFAULT 0,
		finished    INTEGER NOT NULL DEFAULT 0,
		status      TEXT NOT NULL,
		exit_code   INTEGER NOT NULL DEFAULT 0,
		attempt     INTEGER NOT NULL DEFAULT 0,
		reason      TEXT NOT NULL DEFAULT '',
		stdout_tail TEXT NOT NULL DEFAULT '',
		stderr_tail TEXT NOT NULL DEFAULT '',
		assertions  TEXT NOT NULL DEFAULT '[]'
	);
	CREATE INDEX runs_job_started ON runs(job_id, started DESC, id DESC);

	CREATE TABLE alerts (
		seq      INTEGER PRIMARY KEY AUTOINCREMENT,
		id       TEXT NOT NULL UNIQUE,
		job_id   TEXT NOT NULL,
		kind     TEXT NOT NULL,
		opened   INTEGER NOT NULL,
		resolved INTEGER NOT NULL DEFAULT 0,
		message  TEXT NOT NULL DEFAULT ''
	);
	CREATE UNIQUE INDEX alerts_open_dedupe ON alerts(job_id, kind) WHERE resolved = 0;

	CREATE TABLE audit (
		id      INTEGER PRIMARY KEY AUTOINCREMENT,
		host    TEXT NOT NULL,
		at      INTEGER NOT NULL,
		actor   TEXT NOT NULL DEFAULT '',
		job_id  TEXT NOT NULL DEFAULT '',
		action  TEXT NOT NULL DEFAULT '',
		message TEXT NOT NULL
	);
	CREATE INDEX audit_host ON audit(host, id DESC);

	CREATE TABLE host_tokens (
		token_hash TEXT PRIMARY KEY,
		host       TEXT NOT NULL,
		created    INTEGER NOT NULL
	);`,
}

// Store is a controlplane.Store backed by one SQLite database file.
type Store struct {
	db  *sql.DB
	now func() time.Time
}

var _ controlplane.Store = (*Store)(nil)

// Open opens (creating if needed) the database at path and applies pending migrations.
// now is used by UpsertJobs (nil = time.Now).
func Open(path string, now func() time.Time) (*Store, error) {
	if now == nil {
		now = time.Now
	}
	q := url.Values{}
	q.Add("_pragma", "busy_timeout(5000)")
	q.Add("_pragma", "foreign_keys(1)")
	if path != ":memory:" {
		q.Add("_pragma", "journal_mode(WAL)")
	}
	db, err := sql.Open("sqlite", "file:"+path+"?"+q.Encode())
	if err != nil {
		return nil, err
	}
	// One connection: SQLite serialises writers anyway, and this avoids SQLITE_BUSY between our own conns.
	db.SetMaxOpenConns(1)
	s := &Store{db: db, now: now}
	if err := s.migrate(); err != nil {
		db.Close()
		return nil, err
	}
	return s, nil
}

// SchemaVersion returns the applied migration version.
func (s *Store) SchemaVersion() (int, error) {
	var v int
	err := s.db.QueryRow(`SELECT COALESCE(MAX(version),0) FROM schema_migrations`).Scan(&v)
	return v, err
}

func (s *Store) migrate() error {
	if _, err := s.db.Exec(`CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied INTEGER NOT NULL)`); err != nil {
		return fmt.Errorf("sqlite: migrations table: %w", err)
	}
	cur, err := s.SchemaVersion()
	if err != nil {
		return err
	}
	if cur > len(migrations) {
		return fmt.Errorf("sqlite: database schema v%d is newer than this binary (v%d)", cur, len(migrations))
	}
	for v := cur + 1; v <= len(migrations); v++ {
		tx, err := s.db.Begin()
		if err != nil {
			return err
		}
		if _, err := tx.Exec(migrations[v-1]); err != nil {
			tx.Rollback()
			return fmt.Errorf("sqlite: migration %d: %w", v, err)
		}
		if _, err := tx.Exec(`INSERT INTO schema_migrations(version, applied) VALUES(?, ?)`, v, time.Now().Unix()); err != nil {
			tx.Rollback()
			return err
		}
		if err := tx.Commit(); err != nil {
			return err
		}
	}
	return nil
}

// Close implements controlplane.Store.
func (s *Store) Close() error { return s.db.Close() }

func ts(t time.Time) int64 {
	if t.IsZero() {
		return 0
	}
	return t.UnixNano()
}

func fromTS(n int64) time.Time {
	if n == 0 {
		return time.Time{}
	}
	return time.Unix(0, n).UTC()
}

type scanner interface{ Scan(dest ...any) error }

const jobCols = `id, host, name, schedule, timezone, command, user, source, annotations, first_seen, schedule_changed_at`

func scanJob(sc scanner) (controlplane.JobRecord, error) {
	var r controlplane.JobRecord
	var ann string
	var first, changed int64
	j := &r.Spec
	if err := sc.Scan(&j.ID, &j.Host, &j.Name, &j.Schedule, &j.Timezone, &j.Command, &j.User, &j.Source, &ann, &first, &changed); err != nil {
		return r, err
	}
	if ann != "" && ann != "{}" && ann != "null" {
		if err := json.Unmarshal([]byte(ann), &j.Annotations); err != nil {
			return r, fmt.Errorf("sqlite: job %s annotations: %w", j.ID, err)
		}
	}
	r.FirstSeen, r.ScheduleChanged = fromTS(first), fromTS(changed)
	return r, nil
}

// UpsertJobs implements controlplane.Store.
func (s *Store) UpsertJobs(host string, jobs []api.JobSpec) (added, removed, changed []api.JobSpec, err error) {
	d, err := s.UpsertJobsDiff(host, jobs, s.now())
	if err != nil {
		return nil, nil, nil, err
	}
	for _, c := range d.Changed {
		changed = append(changed, c.New)
	}
	return d.Added, d.Removed, changed, nil
}

// UpsertJobsDiff implements controlplane.Store.
func (s *Store) UpsertJobsDiff(host string, jobs []api.JobSpec, at time.Time) (controlplane.JobDiff, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return controlplane.JobDiff{}, err
	}
	defer tx.Rollback()

	rows, err := tx.Query(`SELECT `+jobCols+` FROM jobs WHERE host = ?`, host)
	if err != nil {
		return controlplane.JobDiff{}, err
	}
	old := map[string]controlplane.JobRecord{}
	for rows.Next() {
		r, err := scanJob(rows)
		if err != nil {
			rows.Close()
			return controlplane.JobDiff{}, err
		}
		old[r.Spec.ID] = r
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return controlplane.JobDiff{}, err
	}
	for _, j := range jobs {
		if _, mine := old[j.ID]; mine {
			continue
		}
		var owner string
		err := tx.QueryRow(`SELECT host FROM jobs WHERE id = ?`, j.ID).Scan(&owner)
		if err == nil {
			return controlplane.JobDiff{}, fmt.Errorf("%w: %q belongs to %q", controlplane.ErrConflict, j.ID, owner)
		}
		if !errors.Is(err, sql.ErrNoRows) {
			return controlplane.JobDiff{}, err
		}
	}
	oldSpecs := make(map[string]api.JobSpec, len(old))
	for id, r := range old {
		oldSpecs[id] = r.Spec
	}
	d := controlplane.DiffJobs(oldSpecs, jobs)
	for _, j := range d.Removed {
		if _, err := tx.Exec(`DELETE FROM jobs WHERE id = ?`, j.ID); err != nil {
			return controlplane.JobDiff{}, err
		}
	}
	for _, j := range jobs {
		ann, err := json.Marshal(j.Annotations)
		if err != nil {
			return controlplane.JobDiff{}, err
		}
		first, changedAt := ts(at), ts(at)
		if prev, ok := old[j.ID]; ok {
			first = ts(prev.FirstSeen)
			if !controlplane.ScheduleChanged(prev.Spec, j) {
				changedAt = ts(prev.ScheduleChanged)
			}
		}
		_, err = tx.Exec(`INSERT INTO jobs (`+jobCols+`, ping_token) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
			ON CONFLICT(id) DO UPDATE SET host=excluded.host, name=excluded.name, schedule=excluded.schedule,
				timezone=excluded.timezone, command=excluded.command, user=excluded.user, source=excluded.source,
				annotations=excluded.annotations, ping_token=excluded.ping_token,
				first_seen=excluded.first_seen, schedule_changed_at=excluded.schedule_changed_at`,
			j.ID, host, j.Name, j.Schedule, j.Timezone, j.Command, j.User, j.Source, string(ann),
			first, changedAt, j.Annotations["ping"])
		if err != nil {
			return controlplane.JobDiff{}, err
		}
	}
	if err := tx.Commit(); err != nil {
		return controlplane.JobDiff{}, err
	}
	return d, nil
}

// Jobs implements controlplane.Store.
func (s *Store) Jobs() ([]api.JobSpec, error) {
	recs, err := s.JobRecords()
	if err != nil {
		return nil, err
	}
	out := make([]api.JobSpec, len(recs))
	for i, r := range recs {
		out[i] = r.Spec
	}
	return out, nil
}

// JobRecords implements controlplane.Store.
func (s *Store) JobRecords() ([]controlplane.JobRecord, error) {
	rows, err := s.db.Query(`SELECT ` + jobCols + ` FROM jobs ORDER BY id`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []controlplane.JobRecord
	for rows.Next() {
		r, err := scanJob(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, r)
	}
	return out, rows.Err()
}

// Job implements controlplane.Store.
func (s *Store) Job(id string) (controlplane.JobRecord, bool, error) {
	r, err := scanJob(s.db.QueryRow(`SELECT `+jobCols+` FROM jobs WHERE id = ?`, id))
	if errors.Is(err, sql.ErrNoRows) {
		return controlplane.JobRecord{}, false, nil
	}
	return r, err == nil, err
}

// JobByPingToken implements controlplane.Store.
func (s *Store) JobByPingToken(token string) (api.JobSpec, bool, error) {
	if token == "" {
		return api.JobSpec{}, false, nil
	}
	r, err := scanJob(s.db.QueryRow(`SELECT `+jobCols+` FROM jobs WHERE ping_token = ? ORDER BY id LIMIT 1`, token))
	if errors.Is(err, sql.ErrNoRows) {
		return api.JobSpec{}, false, nil
	}
	return r.Spec, err == nil, err
}

const runCols = `id, job_id, host, scheduled, started, finished, status, exit_code, attempt, reason, stdout_tail, stderr_tail, assertions`

func scanRun(sc scanner) (api.Run, error) {
	var r api.Run
	var sch, st, fin int64
	var status, asr string
	if err := sc.Scan(&r.ID, &r.JobID, &r.Host, &sch, &st, &fin, &status, &r.ExitCode, &r.Attempt, &r.Reason, &r.StdoutTail, &r.StderrTail, &asr); err != nil {
		return r, err
	}
	r.Scheduled, r.Started, r.Finished, r.Status = fromTS(sch), fromTS(st), fromTS(fin), api.RunStatus(status)
	if asr != "" && asr != "[]" && asr != "null" {
		if err := json.Unmarshal([]byte(asr), &r.Assertions); err != nil {
			return r, fmt.Errorf("sqlite: run %s assertions: %w", r.ID, err)
		}
	}
	return r, nil
}

// PutRun implements controlplane.Store.
func (s *Store) PutRun(r api.Run) error {
	if r.ID == "" || r.JobID == "" {
		return fmt.Errorf("sqlite: run needs id and job_id")
	}
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	ex, err := scanRun(tx.QueryRow(`SELECT `+runCols+` FROM runs WHERE id = ?`, r.ID))
	switch {
	case err == nil:
		r = controlplane.MergeRun(ex, r)
	case !errors.Is(err, sql.ErrNoRows):
		return err
	}
	asr := "[]"
	if len(r.Assertions) > 0 {
		b, err := json.Marshal(r.Assertions)
		if err != nil {
			return err
		}
		asr = string(b)
	}
	_, err = tx.Exec(`INSERT OR REPLACE INTO runs (`+runCols+`) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)`,
		r.ID, r.JobID, r.Host, ts(r.Scheduled), ts(r.Started), ts(r.Finished), string(r.Status),
		r.ExitCode, r.Attempt, r.Reason, r.StdoutTail, r.StderrTail, asr)
	if err != nil {
		return err
	}
	return tx.Commit()
}

func (s *Store) queryRuns(query string, args ...any) ([]api.Run, error) {
	rows, err := s.db.Query(query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []api.Run
	for rows.Next() {
		r, err := scanRun(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, r)
	}
	return out, rows.Err()
}

// Runs implements controlplane.Store. Results are newest first; limit <= 0 means no limit.
func (s *Store) Runs(jobID string, since time.Time, limit int) ([]api.Run, error) {
	if limit <= 0 {
		limit = -1
	}
	q := `SELECT ` + runCols + ` FROM runs WHERE job_id = ?`
	args := []any{jobID}
	if !since.IsZero() {
		q += ` AND started >= ?`
		args = append(args, ts(since))
	}
	q += ` ORDER BY started DESC, id DESC LIMIT ?`
	return s.queryRuns(q, append(args, limit)...)
}

func (s *Store) oneRun(query string, args ...any) (api.Run, bool, error) {
	r, err := scanRun(s.db.QueryRow(query, args...))
	if errors.Is(err, sql.ErrNoRows) {
		return api.Run{}, false, nil
	}
	return r, err == nil, err
}

// LastRun implements controlplane.Store.
func (s *Store) LastRun(jobID string) (api.Run, bool, error) {
	return s.oneRun(`SELECT `+runCols+` FROM runs WHERE job_id = ? ORDER BY started DESC, id DESC LIMIT 1`, jobID)
}

// LastStartedRun implements controlplane.Store.
func (s *Store) LastStartedRun(jobID string) (api.Run, bool, error) {
	return s.oneRun(`SELECT `+runCols+` FROM runs WHERE job_id = ? AND status = ? ORDER BY started DESC, id DESC LIMIT 1`,
		jobID, string(api.RunStarted))
}

// RecentDurations implements controlplane.Store.
func (s *Store) RecentDurations(jobID string, limit int) ([]time.Duration, error) {
	rows, err := s.db.Query(`SELECT finished - started FROM runs
		WHERE job_id = ? AND status = ? AND started > 0 AND finished > 0
		ORDER BY started DESC, id DESC LIMIT ?`, jobID, string(api.RunSucceeded), limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []time.Duration
	for rows.Next() {
		var n int64
		if err := rows.Scan(&n); err != nil {
			return nil, err
		}
		out = append(out, time.Duration(n))
	}
	return out, rows.Err()
}

const alertCols = `id, job_id, kind, opened, resolved, message`

func scanAlert(sc scanner) (api.Alert, error) {
	var a api.Alert
	var kind string
	var op, res int64
	err := sc.Scan(&a.ID, &a.JobID, &kind, &op, &res, &a.Message)
	a.Kind, a.Opened, a.Resolved = api.AlertKind(kind), fromTS(op), fromTS(res)
	return a, err
}

// OpenAlert implements controlplane.Store.
func (s *Store) OpenAlert(a api.Alert) (api.Alert, bool, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return api.Alert{}, false, err
	}
	defer tx.Rollback()
	ex, err := scanAlert(tx.QueryRow(`SELECT `+alertCols+` FROM alerts WHERE job_id = ? AND kind = ? AND resolved = 0`, a.JobID, string(a.Kind)))
	if err == nil {
		return ex, true, nil
	}
	if !errors.Is(err, sql.ErrNoRows) {
		return api.Alert{}, false, err
	}
	var seq int64
	if err := tx.QueryRow(`SELECT COALESCE(MAX(seq),0)+1 FROM alerts`).Scan(&seq); err != nil {
		return api.Alert{}, false, err
	}
	if a.ID == "" {
		a.ID = fmt.Sprintf("al_%d", seq)
	}
	a.Resolved = time.Time{}
	if _, err := tx.Exec(`INSERT INTO alerts (seq, `+alertCols+`) VALUES (?,?,?,?,?,0,?)`,
		seq, a.ID, a.JobID, string(a.Kind), ts(a.Opened), a.Message); err != nil {
		return api.Alert{}, false, err
	}
	return a, false, tx.Commit()
}

// ResolveAlerts implements controlplane.Store.
func (s *Store) ResolveAlerts(jobID string, at time.Time) error {
	_, err := s.db.Exec(`UPDATE alerts SET resolved = ? WHERE job_id = ? AND resolved = 0`, resolvedTS(at), jobID)
	return err
}

// ResolveAlertKind implements controlplane.Store.
func (s *Store) ResolveAlertKind(jobID string, kind api.AlertKind, at time.Time) error {
	_, err := s.db.Exec(`UPDATE alerts SET resolved = ? WHERE job_id = ? AND kind = ? AND resolved = 0`, resolvedTS(at), jobID, string(kind))
	return err
}

// resolvedTS never returns 0, which would mean "open".
func resolvedTS(at time.Time) int64 {
	if n := ts(at); n != 0 {
		return n
	}
	return 1
}

func (s *Store) queryAlerts(jobID string, openOnly bool) ([]api.Alert, error) {
	var where []string
	var args []any
	if jobID != "" {
		where = append(where, "job_id = ?")
		args = append(args, jobID)
	}
	if openOnly {
		where = append(where, "resolved = 0")
	}
	q := `SELECT ` + alertCols + ` FROM alerts`
	if len(where) > 0 {
		q += ` WHERE ` + strings.Join(where, " AND ")
	}
	rows, err := s.db.Query(q+` ORDER BY seq DESC`, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []api.Alert
	for rows.Next() {
		a, err := scanAlert(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, a)
	}
	return out, rows.Err()
}

// Alerts implements controlplane.Store. Results are newest first.
func (s *Store) Alerts(openOnly bool) ([]api.Alert, error) { return s.queryAlerts("", openOnly) }

// JobAlerts implements controlplane.Store.
func (s *Store) JobAlerts(jobID string, openOnly bool) ([]api.Alert, error) {
	return s.queryAlerts(jobID, openOnly)
}

// Audit implements controlplane.Store.
func (s *Store) Audit(host string, at time.Time, msg string) error {
	return s.AddAudit(api.AuditEntry{Host: host, At: at, Message: msg})
}

// AddAudit implements controlplane.Store.
func (s *Store) AddAudit(e api.AuditEntry) error {
	_, err := s.db.Exec(`INSERT INTO audit (host, at, actor, job_id, action, message) VALUES (?,?,?,?,?,?)`,
		e.Host, ts(e.At), e.Actor, e.JobID, e.Action, e.Message)
	return err
}

// AuditLog implements controlplane.Store.
func (s *Store) AuditLog(host string, limit int) ([]api.AuditEntry, error) {
	if limit <= 0 {
		limit = -1
	}
	q := `SELECT id, host, at, actor, job_id, action, message FROM audit`
	var args []any
	if host != "" {
		q += ` WHERE host = ?`
		args = append(args, host)
	}
	rows, err := s.db.Query(q+` ORDER BY id DESC LIMIT ?`, append(args, limit)...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []api.AuditEntry
	for rows.Next() {
		var e api.AuditEntry
		var at int64
		if err := rows.Scan(&e.ID, &e.Host, &at, &e.Actor, &e.JobID, &e.Action, &e.Message); err != nil {
			return nil, err
		}
		e.At = fromTS(at)
		out = append(out, e)
	}
	return out, rows.Err()
}

// PutHostToken implements controlplane.Store.
func (s *Store) PutHostToken(host, tokenHash string, at time.Time) error {
	_, err := s.db.Exec(`INSERT OR REPLACE INTO host_tokens (token_hash, host, created) VALUES (?,?,?)`, tokenHash, host, ts(at))
	return err
}

// HostByTokenHash implements controlplane.Store.
func (s *Store) HostByTokenHash(tokenHash string) (string, bool, error) {
	var host string
	err := s.db.QueryRow(`SELECT host FROM host_tokens WHERE token_hash = ?`, tokenHash).Scan(&host)
	if errors.Is(err, sql.ErrNoRows) {
		return "", false, nil
	}
	return host, err == nil, err
}
