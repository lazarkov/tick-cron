// Package executor runs one job: environment profile, timeout, overlap lock, retries, output capture.
package executor

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"time"

	"tick/api"
	"tick/internal/assert"
)

// Spec is everything needed to run a job once (possibly with retries).
type Spec struct {
	JobID     string
	Command   string
	Stdin     string
	Shell     string            // default: Env["SHELL"], else /bin/sh
	Env       map[string]string // the cron-style environment (not the caller's); nil = CronEnv for the current user
	Dir       string            // working dir, default the user's home
	Timeout   time.Duration     // 0 = none
	Retries   int
	Backoff   time.Duration
	Lock      bool   // skip if a previous run of JobID still holds the lock
	LockDir   string // where lock files live
	MaxOutput int    // bytes kept per stream (tail), default 64 KiB

	// User runs the job as this account (system crontab user column). Switching users needs root;
	// "" or the current user runs as the current process.
	User string
	// Expect holds "expect.*" annotations, evaluated after each attempt (see package assert).
	Expect map[string]string
	// Stdout and Stderr, if set, also receive the live output (e.g. so "tick exec" stays transparent).
	Stdout io.Writer
	Stderr io.Writer
}

// Executor runs jobs.
type Executor interface {
	Run(ctx context.Context, s Spec, scheduled time.Time) api.Run
}

// DefaultMaxOutput is the per-stream tail size when Spec.MaxOutput is 0.
const DefaultMaxOutput = 64 << 10

// MaxBackoff caps the exponential retry backoff.
const MaxBackoff = time.Hour

// Local executes jobs as child processes on this host. The zero value is usable.
type Local struct {
	Host string // recorded in every run; default os.Hostname()
	// Now is the clock (default time.Now). Durations of the process itself use real timers.
	Now func() time.Time
	// Sleep waits between retries (default: a timer that honors ctx). Tests replace it.
	Sleep func(ctx context.Context, d time.Duration) error
	// OnAttempt is called with each attempt that failed and will be retried, so callers can
	// journal every attempt. The final attempt is Run's return value and is not passed here.
	OnAttempt func(api.Run)
	// OnStart, if set, is called with a "started" run right after each attempt's process starts;
	// the finished attempt reuses the same ID, so a journal upsert replaces it. If the agent
	// dies mid-run, the started record is what remains.
	OnStart func(api.Run)
	// KillGrace is how long a timed-out process group gets between SIGTERM and SIGKILL (default 5s).
	KillGrace time.Duration
	// WaitDelay bounds how long to wait for output pipes held open by background grandchildren
	// after the shell itself has exited (default 5s).
	WaitDelay time.Duration
}

var _ Executor = (*Local)(nil)

func (l *Local) now() time.Time {
	if l.Now != nil {
		return l.Now()
	}
	return time.Now()
}

func (l *Local) host() string {
	if l.Host != "" {
		return l.Host
	}
	h, _ := os.Hostname()
	return h
}

func (l *Local) sleep(ctx context.Context, d time.Duration) error {
	if l.Sleep != nil {
		return l.Sleep(ctx, d)
	}
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-t.C:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// NewRunID returns a random, roughly time-ordered run ID.
func NewRunID(t time.Time) string {
	var b [8]byte
	_, _ = rand.Read(b[:])
	return fmt.Sprintf("%x-%s", t.UnixNano(), hex.EncodeToString(b[:]))
}

// Run executes s, retrying failed attempts, and always returns a fully filled run:
// ID, JobID, Host, Scheduled, Started, Finished, Status, ExitCode, Attempt, and a Reason
// for anything other than success.
func (l *Local) Run(ctx context.Context, s Spec, scheduled time.Time) api.Run {
	s = withDefaults(s)
	base := api.Run{JobID: s.JobID, Host: l.host(), Scheduled: scheduled, Attempt: 1}

	if s.Command == "" {
		return l.finishEarly(base, api.RunFailed, "empty command")
	}
	if s.Lock {
		unlock, err := acquireLock(LockPath(s.LockDir, s.JobID))
		if errors.Is(err, errLocked) {
			return l.finishEarly(base, api.RunSkipped, fmt.Sprintf("overlap: previous run of %q still holds lock %s", s.JobID, LockPath(s.LockDir, s.JobID)))
		}
		if err != nil {
			return l.finishEarly(base, api.RunFailed, "lock: "+err.Error())
		}
		defer unlock()
	}

	maxAttempts := s.Retries + 1
	for attempt := 1; ; attempt++ {
		r := l.attempt(ctx, s, base, attempt)
		retryable := r.Status == api.RunFailed || r.Status == api.RunTimedOut
		if !retryable || attempt >= maxAttempts || ctx.Err() != nil {
			if attempt > 1 {
				r.Reason = strings.TrimSpace(fmt.Sprintf("%s (attempt %d of %d)", r.Reason, attempt, maxAttempts))
			}
			return r
		}
		wait := backoff(s.Backoff, attempt)
		reason := r.Reason
		r.Reason = fmt.Sprintf("%s (attempt %d of %d, retrying in %s)", reason, attempt, maxAttempts, wait)
		if l.OnAttempt != nil {
			l.OnAttempt(r)
		}
		if wait > 0 {
			if err := l.sleep(ctx, wait); err != nil {
				// Same ID as the record passed to OnAttempt: a journal upsert replaces it.
				r.Reason = fmt.Sprintf("%s (attempt %d of %d; retry canceled: %v)", reason, attempt, maxAttempts, err)
				return r
			}
		}
	}
}

// backoff is base·2^(attempt-1), capped at MaxBackoff.
func backoff(base time.Duration, attempt int) time.Duration {
	if base <= 0 {
		return 0
	}
	d := base
	for i := 1; i < attempt; i++ {
		d *= 2
		if d >= MaxBackoff || d <= 0 {
			return MaxBackoff
		}
	}
	return d
}

func (l *Local) finishEarly(base api.Run, st api.RunStatus, reason string) api.Run {
	now := l.now()
	base.ID = NewRunID(now)
	base.Started, base.Finished = now, now
	base.Status = st
	base.Reason = reason
	if st == api.RunFailed {
		base.ExitCode = -1
	}
	return base
}

func withDefaults(s Spec) Spec {
	if s.Env == nil {
		s.Env = CronEnv(CurrentAccount(), nil)
	}
	if s.Shell == "" {
		s.Shell = s.Env["SHELL"]
	}
	if s.Shell == "" {
		s.Shell = "/bin/sh"
	}
	if s.Dir == "" {
		s.Dir = s.Env["HOME"]
	}
	if s.Dir == "" {
		s.Dir = "/"
	}
	if s.MaxOutput <= 0 {
		s.MaxOutput = DefaultMaxOutput
	}
	if s.LockDir == "" {
		s.LockDir = filepath.Join(os.TempDir(), "tick-locks")
	}
	return s
}

func (l *Local) attempt(ctx context.Context, s Spec, base api.Run, attempt int) api.Run {
	r := base
	r.Attempt = attempt
	r.Started = l.now()
	r.ID = NewRunID(r.Started)

	stdout, stderr := NewTail(s.MaxOutput), NewTail(s.MaxOutput)
	cmd := exec.Command(s.Shell, "-c", s.Command)
	cmd.Env = EnvList(s.Env)
	cmd.Dir = s.Dir
	cmd.Stdin = strings.NewReader(s.Stdin)
	cmd.Stdout, cmd.Stderr = io.Writer(stdout), io.Writer(stderr)
	if s.Stdout != nil {
		cmd.Stdout = io.MultiWriter(stdout, s.Stdout)
	}
	if s.Stderr != nil {
		cmd.Stderr = io.MultiWriter(stderr, s.Stderr)
	}
	cmd.WaitDelay = l.WaitDelay
	if cmd.WaitDelay == 0 {
		cmd.WaitDelay = 5 * time.Second
	}
	setProcessGroup(cmd)
	if err := setUser(cmd, s.User); err != nil {
		r.Finished = l.now()
		r.Status, r.ExitCode, r.Reason = api.RunFailed, -1, err.Error()
		return r
	}

	if err := cmd.Start(); err != nil {
		r.Finished = l.now()
		r.Status, r.ExitCode, r.Reason = api.RunFailed, -1, "start: "+err.Error()
		return r
	}
	if l.OnStart != nil {
		st := r
		st.Status = api.RunStarted
		l.OnStart(st)
	}
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()

	var timeout <-chan time.Time
	if s.Timeout > 0 {
		t := time.NewTimer(s.Timeout)
		defer t.Stop()
		timeout = t.C
	}
	var err error
	timedOut, canceled := false, false
	select {
	case err = <-done:
	case <-timeout:
		timedOut = true
		err = l.killGroup(cmd, done)
	case <-ctx.Done():
		canceled = true
		err = l.killGroup(cmd, done)
	}
	r.Finished = l.now()
	r.StdoutTail, r.StderrTail = stdout.String(), stderr.String()
	r.ExitCode, r.Reason = exitInfo(cmd, err)

	switch {
	case timedOut:
		r.Status = api.RunTimedOut
		r.Reason = fmt.Sprintf("timed out after %s; process group killed (%s)", s.Timeout, r.Reason)
	case canceled:
		r.Status = api.RunFailed
		r.Reason = fmt.Sprintf("canceled (%v); process group killed (%s)", ctx.Err(), r.Reason)
	case r.ExitCode == 0:
		r.Status = api.RunSucceeded
		r.Reason = ""
	default:
		r.Status = api.RunFailed
		if line := lastLine(r.StderrTail); line != "" {
			r.Reason += ": " + line
		}
	}
	if !timedOut && !canceled && len(s.Expect) > 0 {
		assert.Apply(&r, s.Expect, l.now())
	}
	return r
}

// killGroup sends SIGTERM to the process group, then SIGKILL after KillGrace, and returns Wait's error.
func (l *Local) killGroup(cmd *exec.Cmd, done <-chan error) error {
	grace := l.KillGrace
	if grace <= 0 {
		grace = 5 * time.Second
	}
	signalGroup(cmd, false)
	t := time.NewTimer(grace)
	defer t.Stop()
	select {
	case err := <-done:
		signalGroup(cmd, true) // reap stragglers that ignored SIGTERM but left the shell
		return err
	case <-t.C:
		signalGroup(cmd, true)
		return <-done
	}
}

func lastLine(s string) string {
	s = strings.TrimSpace(s)
	if i := strings.LastIndexByte(s, '\n'); i >= 0 {
		s = strings.TrimSpace(s[i+1:])
	}
	if len(s) > 200 {
		s = s[:200] + "…"
	}
	return s
}
