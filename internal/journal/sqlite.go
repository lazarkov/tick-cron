package journal

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"

	_ "modernc.org/sqlite" // pure-Go SQLite driver, registered as "sqlite"

	"tick/api"
)

// SQLite is the on-disk Store. It is safe for concurrent use by one process; several
// processes (e.g. "tick exec" from many crontab lines) may share a file thanks to WAL
// mode and a busy timeout.
type SQLite struct {
	db *sql.DB
}

var (
	_ Store     = (*SQLite)(nil)
	_ Pruner    = (*SQLite)(nil)
	_ JobLister = (*SQLite)(nil)
)

// migrations are applied in order; PRAGMA user_version records how many ran.
// Append only: never edit a released migration.
var migrations = []string{
	`CREATE TABLE runs (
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
		assertions  TEXT NOT NULL DEFAULT ''
	);
	CREATE INDEX runs_job_started ON runs(job_id, started);
	CREATE INDEX runs_started ON runs(started);`,
}

// SchemaVersion is the schema version this build writes.
var SchemaVersion = len(migrations)

// Open opens (creating if needed) the journal at path and migrates it.
func Open(path string) (*SQLite, error) {
	if dir := filepath.Dir(path); dir != "" {
		if err := os.MkdirAll(dir, 0o700); err != nil {
			return nil, fmt.Errorf("journal: %w", err)
		}
	}
	q := url.Values{}
	q.Add("_pragma", "busy_timeout(5000)")
	q.Add("_pragma", "journal_mode(WAL)")
	q.Add("_pragma", "synchronous(NORMAL)")
	if strings.ContainsRune(path, '?') {
		return nil, fmt.Errorf("journal: path %q must not contain '?'", path)
	}
	dsn := path + "?" + q.Encode()
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, fmt.Errorf("journal: open %s: %w", path, err)
	}
	db.SetMaxOpenConns(1) // one writer; serializes access within the process
	s := &SQLite{db: db}
	if err := s.migrate(); err != nil {
		db.Close()
		return nil, fmt.Errorf("journal: %s: %w", path, err)
	}
	return s, nil
}

func (s *SQLite) migrate() error {
	var v int
	if err := s.db.QueryRow(`PRAGMA user_version`).Scan(&v); err != nil {
		return err
	}
	if v > len(migrations) {
		return fmt.Errorf("schema version %d is newer than this tick (%d); upgrade tick", v, len(migrations))
	}
	for i := v; i < len(migrations); i++ {
		tx, err := s.db.Begin()
		if err != nil {
			return err
		}
		if _, err := tx.Exec(migrations[i]); err != nil {
			tx.Rollback()
			return fmt.Errorf("migration %d: %w", i+1, err)
		}
		if _, err := tx.Exec(fmt.Sprintf(`PRAGMA user_version = %d`, i+1)); err != nil {
			tx.Rollback()
			return err
		}
		if err := tx.Commit(); err != nil {
			return err
		}
	}
	return nil
}

func toNano(t time.Time) int64 {
	if t.IsZero() {
		return 0
	}
	return t.UnixNano()
}

func fromNano(n int64) time.Time {
	if n == 0 {
		return time.Time{}
	}
	return time.Unix(0, n)
}

// Put inserts r, or replaces the run with the same ID (e.g. "started" then "finished").
func (s *SQLite) Put(r api.Run) error {
	if r.ID == "" {
		return ErrNoID
	}
	var asserts string
	if len(r.Assertions) > 0 {
		b, err := json.Marshal(r.Assertions)
		if err != nil {
			return err
		}
		asserts = string(b)
	}
	_, err := s.db.Exec(`INSERT OR REPLACE INTO runs
		(id, job_id, host, scheduled, started, finished, status, exit_code, attempt, reason, stdout_tail, stderr_tail, assertions)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
		r.ID, r.JobID, r.Host, toNano(r.Scheduled), toNano(r.Started), toNano(r.Finished), string(r.Status),
		r.ExitCode, r.Attempt, r.Reason, r.StdoutTail, r.StderrTail, asserts)
	if err != nil {
		return fmt.Errorf("journal: put: %w", err)
	}
	return nil
}

const runColumns = `id, job_id, host, scheduled, started, finished, status, exit_code, attempt, reason, stdout_tail, stderr_tail, assertions`

// Runs returns matching runs, newest first.
func (s *SQLite) Runs(q Query) ([]api.Run, error) {
	var where []string
	var args []any
	if q.JobID != "" {
		where = append(where, "job_id = ?")
		args = append(args, q.JobID)
	}
	if q.OnlyFailed {
		where = append(where, "status IN (?, ?)")
		args = append(args, string(api.RunFailed), string(api.RunTimedOut))
	}
	if !q.Since.IsZero() {
		where = append(where, "started >= ?")
		args = append(args, q.Since.UnixNano())
	}
	query := "SELECT " + runColumns + " FROM runs"
	if len(where) > 0 {
		query += " WHERE " + strings.Join(where, " AND ")
	}
	query += " ORDER BY started DESC, id DESC"
	if q.Limit > 0 {
		query += fmt.Sprintf(" LIMIT %d", q.Limit)
	}
	rows, err := s.db.Query(query, args...)
	if err != nil {
		return nil, fmt.Errorf("journal: query: %w", err)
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

type scanner interface{ Scan(dest ...any) error }

func scanRun(sc scanner) (api.Run, error) {
	var r api.Run
	var sched, started, finished int64
	var status, asserts string
	if err := sc.Scan(&r.ID, &r.JobID, &r.Host, &sched, &started, &finished, &status, &r.ExitCode,
		&r.Attempt, &r.Reason, &r.StdoutTail, &r.StderrTail, &asserts); err != nil {
		return r, fmt.Errorf("journal: scan: %w", err)
	}
	r.Scheduled, r.Started, r.Finished = fromNano(sched), fromNano(started), fromNano(finished)
	r.Status = api.RunStatus(status)
	if asserts != "" {
		if err := json.Unmarshal([]byte(asserts), &r.Assertions); err != nil {
			return r, fmt.Errorf("journal: run %s: bad assertions: %w", r.ID, err)
		}
	}
	return r, nil
}

// Prune applies the retention policy and returns the number of runs deleted.
func (s *SQLite) Prune(now time.Time, ret Retention) (int, error) {
	total := 0
	if ret.MaxAge > 0 {
		res, err := s.db.Exec(`DELETE FROM runs WHERE started < ?`, now.Add(-ret.MaxAge).UnixNano())
		if err != nil {
			return total, fmt.Errorf("journal: prune: %w", err)
		}
		n, _ := res.RowsAffected()
		total += int(n)
	}
	if ret.MaxPerJob > 0 {
		res, err := s.db.Exec(`DELETE FROM runs WHERE id IN (
			SELECT id FROM (
				SELECT id, ROW_NUMBER() OVER (PARTITION BY job_id ORDER BY started DESC, id DESC) AS rn FROM runs
			) WHERE rn > ?)`, ret.MaxPerJob)
		if err != nil {
			return total, fmt.Errorf("journal: prune: %w", err)
		}
		n, _ := res.RowsAffected()
		total += int(n)
	}
	return total, nil
}

// Jobs summarizes every job in the journal, sorted by job ID.
func (s *SQLite) Jobs() ([]JobSummary, error) {
	rows, err := s.db.Query(`SELECT job_id, COUNT(*) FROM runs GROUP BY job_id ORDER BY job_id`)
	if err != nil {
		return nil, fmt.Errorf("journal: jobs: %w", err)
	}
	var out []JobSummary
	for rows.Next() {
		var js JobSummary
		if err := rows.Scan(&js.JobID, &js.Runs); err != nil {
			rows.Close()
			return nil, err
		}
		out = append(out, js)
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return nil, err
	}
	for i := range out {
		last, err := s.Runs(Query{JobID: out[i].JobID, Limit: 1})
		if err != nil {
			return nil, err
		}
		if len(last) > 0 {
			out[i].Last = last[0]
		}
		fail, err := s.Runs(Query{JobID: out[i].JobID, OnlyFailed: true, Limit: 1})
		if err != nil {
			return nil, err
		}
		if len(fail) > 0 {
			out[i].LastFailure = fail[0]
		}
	}
	return out, nil
}

// Close closes the database.
func (s *SQLite) Close() error { return s.db.Close() }
