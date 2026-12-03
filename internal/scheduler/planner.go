// Package scheduler is Tick's tick loop: it computes which jobs are due, dispatches them to an
// executor, and decides what happens to fire times that passed while the agent was down or
// the clock jumped (catch-up policy, off by default; "# tick: catchup=true" per job).
//
// Timing rules (deviations from cronie are marked):
//   - A fire time is dispatched at most once per scheduler lifetime, and never again across
//     restarts if History reports it as already run (no double-fire).
//   - Fire times at most JumpThreshold late (default 5m) are dispatched normally, each one,
//     like cronie's "small jump" handling.
//   - Fire times more than JumpThreshold late are "missed" (agent was down, host suspended,
//     clock jumped forward). With catch-up on, the job runs once, scheduled at the latest
//     missed time (anacron/systemd Persistent= style). With catch-up off, the misses are
//     recorded as one skipped run with a reason; they are never silent.
//     Deviation: cronie runs fixed-time jobs skipped by a forward jump of up to 3h; Tick
//     leaves that to DST handling in cronexpr and to the catch-up policy.
//   - Backward clock jumps of up to BackwardReset (default 3h) never re-run a fire time that
//     already ran: jobs wait until the wall clock passes their last fire. Deviation: cronie
//     keeps running wildcard (e.g. every-minute) jobs during the repeated interval.
//     Larger backward jumps (a badly wrong clock being corrected) reset every job to the
//     next fire after the new time.
//   - @reboot jobs run once when the scheduler starts, if RunReboot allows it.
package scheduler

import (
	"time"
)

// Schedule yields fire times. cronexpr.Schedule satisfies it.
type Schedule interface {
	// Next returns the first fire time strictly after t, or the zero time if there is none.
	Next(t time.Time) time.Time
}

// Defaults for Planner and Scheduler.
const (
	DefaultJumpThreshold = 5 * time.Minute
	DefaultBackwardReset = 3 * time.Hour
	DefaultMaxBurst      = 60     // on-time fires dispatched per job per step; extra are reported missed
	maxCount             = 100000 // fire times counted per step before giving up counting
)

// Due is one fire to dispatch.
type Due struct {
	JobID     string
	Scheduled time.Time
	CatchUp   bool // a catch-up run standing in for Missed fire times
}

// Missed describes fire times that were not run on time.
type Missed struct {
	JobID       string
	Count       int  // number of missed fire times (a lower bound if Truncated)
	Truncated   bool // counting stopped at an internal cap
	First, Last time.Time
	CaughtUp    bool // a catch-up run (or an on-time run in the same step) covers them
}

// PlanJob is the planner's view of a job.
type PlanJob struct {
	ID       string
	Schedule Schedule // nil: never fires periodically (e.g. @reboot only)
	CatchUp  bool
}

type jobState struct {
	PlanJob
	next      time.Time // next fire time to consider; zero = never
	lastFired time.Time // latest fire time dispatched or accounted for
}

// Planner is the pure scheduling state machine: feed it wall-clock times with Step and it
// returns what to run. It does no I/O and is not safe for concurrent use.
type Planner struct {
	JumpThreshold time.Duration
	BackwardReset time.Duration
	MaxBurst      int

	jobs []*jobState
	last time.Time
}

// NewPlanner prepares jobs at time now. last maps job IDs to the latest fire time already run
// (from the journal); it may be nil. A job with a last time resumes right after it, so a
// restart neither double-fires nor silently forgets what ran while the agent was down.
func NewPlanner(jobs []PlanJob, now time.Time, last map[string]time.Time) *Planner {
	now = now.Round(0)
	p := &Planner{last: now}
	for _, j := range jobs {
		st := &jobState{PlanJob: j}
		if j.Schedule != nil {
			// A last fire slightly in the future (clock stepped back since) still counts,
			// so it is not run twice; one far in the future is a clock that was wrong.
			if lf := last[j.ID]; !lf.IsZero() && lf.Sub(now) <= DefaultBackwardReset {
				st.lastFired = lf
				st.next = j.Schedule.Next(lf)
			} else {
				// Include a fire time within the current second (agent started at hh:mm:00.3).
				st.next = j.Schedule.Next(now.Truncate(time.Second).Add(-time.Nanosecond))
			}
		}
		p.jobs = append(p.jobs, st)
	}
	return p
}

func (p *Planner) jumpThreshold() time.Duration {
	if p.JumpThreshold > 0 {
		return p.JumpThreshold
	}
	return DefaultJumpThreshold
}

func (p *Planner) backwardReset() time.Duration {
	if p.BackwardReset > 0 {
		return p.BackwardReset
	}
	return DefaultBackwardReset
}

func (p *Planner) maxBurst() int {
	if p.MaxBurst > 0 {
		return p.MaxBurst
	}
	return DefaultMaxBurst
}

// Step advances to now and returns the fires to dispatch and the misses to record.
func (p *Planner) Step(now time.Time) ([]Due, []Missed) {
	now = now.Round(0) // compare wall clocks, not monotonic readings: jumps are the point
	if p.last.Sub(now) > p.backwardReset() {
		for _, j := range p.jobs {
			j.lastFired = time.Time{}
			if j.Schedule != nil {
				j.next = j.Schedule.Next(now)
			}
		}
	}
	p.last = now

	var due []Due
	var missed []Missed
	threshold := p.jumpThreshold()
	for _, j := range p.jobs {
		if j.Schedule == nil || j.next.IsZero() || j.next.After(now) {
			continue
		}
		var onTime []time.Time
		var m Missed
		f := j.next
		n := 0
		for !f.IsZero() && !f.After(now) {
			if n++; n > maxCount {
				m.Truncated = true
				f = j.Schedule.Next(now)
				break
			}
			if now.Sub(f) <= threshold {
				onTime = append(onTime, f)
			} else {
				if m.Count == 0 {
					m.First = f
				}
				m.Count++
				m.Last = f
			}
			nf := j.Schedule.Next(f)
			if !nf.After(f) { // defensive: a broken schedule must not spin
				nf = j.Schedule.Next(now)
				if !nf.After(now) {
					nf = time.Time{}
				}
			}
			f = nf
		}
		j.next = f
		if burst := p.maxBurst(); len(onTime) > burst {
			extra := onTime[:len(onTime)-burst]
			if m.Count == 0 {
				m.First = extra[0]
			}
			m.Count += len(extra)
			if m.Last.Before(extra[len(extra)-1]) {
				m.Last = extra[len(extra)-1]
			}
			onTime = onTime[len(onTime)-burst:]
		}
		for _, t := range onTime {
			due = append(due, Due{JobID: j.ID, Scheduled: t})
			j.lastFired = t
		}
		if m.Count > 0 {
			m.JobID = j.ID
			switch {
			case len(onTime) > 0:
				m.CaughtUp = true // the on-time run already covers the misses
			case j.CatchUp:
				m.CaughtUp = true
				due = append(due, Due{JobID: j.ID, Scheduled: m.Last, CatchUp: true})
				j.lastFired = m.Last
			default:
				if m.Last.After(j.lastFired) {
					j.lastFired = m.Last
				}
			}
			missed = append(missed, m)
		}
	}
	return due, missed
}

// NextWake is the earliest upcoming fire time across jobs, or zero if none will fire.
func (p *Planner) NextWake() time.Time {
	var w time.Time
	for _, j := range p.jobs {
		if j.next.IsZero() {
			continue
		}
		if w.IsZero() || j.next.Before(w) {
			w = j.next
		}
	}
	return w
}

// NextFire is the next fire time the planner will consider for job id (zero if none or unknown).
func (p *Planner) NextFire(id string) time.Time {
	for _, j := range p.jobs {
		if j.ID == id {
			return j.next
		}
	}
	return time.Time{}
}

// LastFired is the latest fire time job id dispatched or accounted for (zero if none).
func (p *Planner) LastFired(id string) time.Time {
	for _, j := range p.jobs {
		if j.ID == id {
			return j.lastFired
		}
	}
	return time.Time{}
}
