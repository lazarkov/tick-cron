package scheduler

import (
	"context"
	"fmt"
	"os"
	"sync"
	"time"

	"tick/api"
	"tick/internal/executor"
)

// Clock abstracts time for tests.
type Clock interface {
	Now() time.Time
	After(d time.Duration) <-chan time.Time
}

// RealClock is the wall clock.
type RealClock struct{}

// Now returns time.Now().
func (RealClock) Now() time.Time { return time.Now() }

// After is time.After.
func (RealClock) After(d time.Duration) <-chan time.Time { return time.After(d) }

// Job is one schedulable job.
type Job struct {
	ID       string
	Schedule Schedule // nil for @reboot-only jobs
	Reboot   bool     // run once at scheduler start (@reboot)
	CatchUp  bool     // run once after missed fire times (annotation catchup=true)
	Spec     executor.Spec
}

// Scheduler wires a Planner to an Executor and a run sink.
type Scheduler struct {
	Jobs  []Job
	Exec  executor.Executor
	Clock Clock // default RealClock

	// Record receives every finished run and every skipped/missed record. It must be safe for
	// concurrent use (jobs finish on their own goroutines).
	Record func(api.Run)
	// History returns the latest scheduled time already run for a job (e.g. from the journal),
	// used for catch-up and to avoid double-firing across restarts. Optional.
	History func(jobID string) time.Time
	// RunReboot reports whether @reboot jobs should run at this start (see RebootOnce).
	// Nil means always.
	RunReboot func() bool

	Host          string
	Logf          func(format string, args ...any)
	JumpThreshold time.Duration // see Planner
	BackwardReset time.Duration
	MaxSleep      time.Duration // wake at least this often to notice clock jumps (default 30s)
	ShutdownGrace time.Duration // how long running jobs get after ctx ends before being killed (default 30s)

	mu      sync.Mutex
	planner *Planner
	reload  chan []Job
}

func (s *Scheduler) logf(format string, args ...any) {
	if s.Logf != nil {
		s.Logf(format, args...)
	}
}

func (s *Scheduler) clock() Clock {
	if s.Clock != nil {
		return s.Clock
	}
	return RealClock{}
}

// NextFire is the next time job id will fire, once Run has started (zero otherwise).
func (s *Scheduler) NextFire(id string) time.Time {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.planner == nil {
		return time.Time{}
	}
	return s.planner.NextFire(id)
}

// Run schedules jobs until ctx ends, then lets running jobs finish (up to ShutdownGrace)
// before canceling them. It returns ctx.Err().
func (s *Scheduler) Run(ctx context.Context) error {
	clk := s.clock()
	start := clk.Now()
	if s.Host == "" {
		s.Host, _ = os.Hostname()
	}
	byID, p := s.build(s.Jobs, start, nil)
	s.mu.Lock()
	s.planner = p
	s.mu.Unlock()

	jobCtx, cancelJobs := context.WithCancel(context.Background())
	defer cancelJobs()
	var wg sync.WaitGroup
	dispatch := func(j *Job, scheduled time.Time, note string) {
		wg.Add(1)
		go func() {
			defer wg.Done()
			r := s.Exec.Run(jobCtx, j.Spec, scheduled)
			if note != "" {
				if r.Reason == "" {
					r.Reason = note
				} else {
					r.Reason = note + "; " + r.Reason
				}
			}
			s.record(r)
		}()
	}

	if s.RunReboot == nil || s.RunReboot() {
		for i := range s.Jobs {
			if j := &s.Jobs[i]; j.Reboot && byID[j.ID] == j {
				s.logf("scheduler: @reboot %s", j.ID)
				dispatch(j, start, "")
			}
		}
	}

	maxSleep := s.MaxSleep
	if maxSleep <= 0 {
		maxSleep = 30 * time.Second
	}
	for {
		now := clk.Now()
		s.mu.Lock()
		due, missed := p.Step(now)
		wake := p.NextWake()
		s.mu.Unlock()
		for _, m := range missed {
			s.handleMissed(m, now)
		}
		for _, d := range due {
			j := byID[d.JobID]
			note := ""
			if d.CatchUp {
				note = "catch-up run for missed fire time(s)"
			}
			dispatch(j, d.Scheduled, note)
		}

		sleep := maxSleep
		if !wake.IsZero() {
			if d := wake.Sub(now.Round(0)); d < sleep {
				sleep = d
			}
		}
		if sleep < 0 {
			sleep = 0
		}
		select {
		case <-ctx.Done():
			s.drain(&wg, cancelJobs)
			return ctx.Err()
		case <-clk.After(sleep):
		case jobs := <-s.reloadCh():
			// Running jobs keep running; fire times already handled are not repeated.
			now := clk.Now()
			s.mu.Lock()
			s.Jobs = jobs
			byID, p = s.build(jobs, now, p)
			s.planner = p
			s.mu.Unlock()
			s.logf("scheduler: reloaded %d job(s)", len(byID))
		}
	}
}

// Reload replaces the job set of a running scheduler (e.g. after a crontab edit) without
// interrupting running jobs. @reboot jobs are not run again. It blocks until Run picks it up.
func (s *Scheduler) Reload(ctx context.Context, jobs []Job) error {
	select {
	case s.reloadCh() <- jobs:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (s *Scheduler) reloadCh() chan []Job {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.reload == nil {
		s.reload = make(chan []Job)
	}
	return s.reload
}

// build indexes jobs and makes a planner. Fire times already handled by prev (if any) or
// recorded in History are not repeated.
func (s *Scheduler) build(jobs []Job, now time.Time, prev *Planner) (map[string]*Job, *Planner) {
	byID := make(map[string]*Job, len(jobs))
	var plan []PlanJob
	last := map[string]time.Time{}
	for i := range jobs {
		j := &jobs[i]
		if _, dup := byID[j.ID]; dup {
			s.logf("scheduler: duplicate job ID %q: later entry ignored", j.ID)
			continue
		}
		byID[j.ID] = j
		plan = append(plan, PlanJob{ID: j.ID, Schedule: j.Schedule, CatchUp: j.CatchUp})
		if j.Schedule == nil {
			continue
		}
		var t time.Time
		if s.History != nil {
			t = s.History(j.ID)
		}
		if prev != nil {
			if lf := prev.LastFired(j.ID); lf.After(t) {
				t = lf
			}
		}
		if !t.IsZero() {
			last[j.ID] = t
		}
	}
	p := NewPlanner(plan, now, last)
	p.JumpThreshold, p.BackwardReset = s.JumpThreshold, s.BackwardReset
	return byID, p
}

func (s *Scheduler) drain(wg *sync.WaitGroup, cancel context.CancelFunc) {
	grace := s.ShutdownGrace
	if grace <= 0 {
		grace = 30 * time.Second
	}
	done := make(chan struct{})
	go func() { wg.Wait(); close(done) }()
	t := time.NewTimer(grace)
	defer t.Stop()
	select {
	case <-done:
	case <-t.C:
		s.logf("scheduler: shutdown grace %s over; canceling running jobs", grace)
		cancel()
		<-done
	}
}

func (s *Scheduler) record(r api.Run) {
	if s.Record != nil {
		s.Record(r)
	}
}

func (s *Scheduler) handleMissed(m Missed, now time.Time) {
	count := fmt.Sprint(m.Count)
	if m.Truncated {
		count = "at least " + count
	}
	span := fmt.Sprintf("%s fire time(s) from %s to %s", count, m.First.Format(time.RFC3339), m.Last.Format(time.RFC3339))
	if m.CaughtUp {
		s.logf("scheduler: %s: missed %s; one run covers them", m.JobID, span)
		return
	}
	s.logf("scheduler: %s: missed %s (catch-up off)", m.JobID, span)
	s.record(api.Run{
		ID:        executor.NewRunID(now),
		JobID:     m.JobID,
		Host:      s.Host,
		Scheduled: m.Last,
		Started:   now,
		Finished:  now,
		Status:    api.RunSkipped,
		ExitCode:  0,
		Attempt:   0,
		Reason: "missed " + span + ": the agent was not running or the clock jumped; " +
			"catch-up is off (add catchup=true to the job's # tick: comment to run once after downtime)",
	})
}
