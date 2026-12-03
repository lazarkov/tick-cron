package controlplane

import (
	"context"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"tick/api"
)

// Scheduler computes the next expected fire time of a schedule expression.
type Scheduler interface {
	// Next returns the first fire time strictly after `after`. tz is an IANA zone name;
	// "" means the scheduler's default. It returns ErrNoSchedule for schedules without
	// periodic fire times (e.g. @reboot), which the engine silently skips.
	Next(schedule, tz string, after time.Time) (time.Time, error)
}

// NextFunc adapts a function to the Scheduler interface.
type NextFunc func(schedule, tz string, after time.Time) (time.Time, error)

// Next implements Scheduler.
func (f NextFunc) Next(schedule, tz string, after time.Time) (time.Time, error) {
	return f(schedule, tz, after)
}

// ErrNoSchedule marks a schedule that never fires periodically (@reboot, or a date that never comes).
var ErrNoSchedule = errors.New("controlplane: schedule has no periodic fire time")

// Clock is an injectable time source.
type Clock interface{ Now() time.Time }

// ClockFunc adapts a function to Clock.
type ClockFunc func() time.Time

// Now implements Clock.
func (f ClockFunc) Now() time.Time { return f() }

// SystemClock is the wall clock.
var SystemClock Clock = ClockFunc(time.Now)

// Defaults for EngineConfig.
const (
	DefaultGrace      = 5 * time.Minute
	DefaultP95Window  = 20 // succeeded runs considered for the p95 duration
	DefaultMinSamples = 5  // fewer succeeded runs than this: no p95-based too_long alerts
	LongRunFactor     = 3  // too_long when running beyond LongRunFactor × p95
)

// EngineConfig configures an Engine. Store and Scheduler are required.
type EngineConfig struct {
	Store     Store
	Scheduler Scheduler
	Notifier  Notifier // nil: alerts are stored but not sent
	Clock     Clock    // nil: SystemClock (used for ingest-time decisions only)
	Grace     time.Duration
	P95Window int
	// MinSamples is the minimum number of succeeded runs before p95-based too_long alerts apply.
	MinSamples int
	Logger     *slog.Logger
}

// Engine is the expected-schedule engine: it opens, dedupes and resolves alerts.
// Evaluate(now) handles time-driven alerts (missed, too_long); ObserveRun handles
// event-driven ones (failed) and resolutions. It holds no timers; the caller drives it.
type Engine struct {
	cfg EngineConfig
	log *slog.Logger

	mu       sync.Mutex
	badSched map[string]string // job ID -> schedule we already logged a parse error for
}

// NewEngine returns an Engine with defaults applied.
func NewEngine(cfg EngineConfig) *Engine {
	if cfg.Clock == nil {
		cfg.Clock = SystemClock
	}
	if cfg.Grace <= 0 {
		cfg.Grace = DefaultGrace
	}
	if cfg.P95Window <= 0 {
		cfg.P95Window = DefaultP95Window
	}
	if cfg.MinSamples <= 0 {
		cfg.MinSamples = DefaultMinSamples
	}
	if cfg.Notifier == nil {
		cfg.Notifier = NopNotifier{}
	}
	log := cfg.Logger
	if log == nil {
		log = discardLogger()
	}
	return &Engine{cfg: cfg, log: log, badSched: map[string]string{}}
}

// Now returns the engine clock's time.
func (e *Engine) Now() time.Time { return e.cfg.Clock.Now() }

// runAnchor is the instant a run "answers" a fire time: its scheduled time if known, else its start.
func runAnchor(r api.Run) time.Time {
	switch {
	case !r.Scheduled.IsZero():
		return r.Scheduled
	case !r.Started.IsZero():
		return r.Started
	default:
		return r.Finished
	}
}

// NextExpected returns the next fire time the engine is waiting for: the first fire
// after the later of the job's last run and its last schedule change. It may be in the past.
func (e *Engine) NextExpected(rec JobRecord) (time.Time, error) {
	baseline := rec.ScheduleChanged
	if last, ok, err := e.cfg.Store.LastRun(rec.Spec.ID); err != nil {
		return time.Time{}, err
	} else if ok {
		if a := runAnchor(last); a.After(baseline) {
			baseline = a
		}
	}
	return e.cfg.Scheduler.Next(rec.Spec.Schedule, rec.Spec.Timezone, baseline)
}

// Grace returns the missed-run grace period for a job (annotation late=, else the default).
func (e *Engine) Grace(j api.JobSpec) time.Duration {
	if d, ok := annotationDuration(j, "late"); ok {
		return d
	}
	return e.cfg.Grace
}

// Evaluate checks every job at time now and opens missed / too_long alerts.
// It is safe to call repeatedly; alerts are deduped per job+kind.
func (e *Engine) Evaluate(ctx context.Context, now time.Time) error {
	recs, err := e.cfg.Store.JobRecords()
	if err != nil {
		return err
	}
	var errs []error
	for _, rec := range recs {
		if err := ctx.Err(); err != nil {
			return err
		}
		if err := e.checkMissed(ctx, rec, now); err != nil {
			errs = append(errs, fmt.Errorf("job %s: missed: %w", rec.Spec.ID, err))
		}
		if err := e.checkTooLong(ctx, rec, now); err != nil {
			errs = append(errs, fmt.Errorf("job %s: too_long: %w", rec.Spec.ID, err))
		}
	}
	return errors.Join(errs...)
}

func (e *Engine) checkMissed(ctx context.Context, rec JobRecord, now time.Time) error {
	j := rec.Spec
	if j.Schedule == "" {
		return nil
	}
	expected, err := e.NextExpected(rec)
	if errors.Is(err, ErrNoSchedule) || (err == nil && expected.IsZero()) {
		return nil
	}
	if err != nil {
		e.logBadSchedule(j, err)
		return nil // a bad schedule is the agent's diagnostic to report, not an engine failure
	}
	grace := e.Grace(j)
	if !now.After(expected.Add(grace)) {
		return nil
	}
	msg := fmt.Sprintf("no run started for the fire time %s (grace %s)", expected.UTC().Format(time.RFC3339), grace)
	if last, ok, _ := e.cfg.Store.LastRun(j.ID); ok {
		msg += fmt.Sprintf("; last run %s at %s", last.Status, runAnchor(last).UTC().Format(time.RFC3339))
	} else {
		msg += "; never seen running"
	}
	return e.open(ctx, j, api.AlertMissed, now, msg)
}

func (e *Engine) logBadSchedule(j api.JobSpec, err error) {
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.badSched[j.ID] == j.Schedule {
		return
	}
	e.badSched[j.ID] = j.Schedule
	e.log.Warn("cannot compute next fire time; missed-run detection disabled for job",
		"job", j.ID, "schedule", j.Schedule, "tz", j.Timezone, "err", err)
}

// LongRunThreshold returns how long a run of j may take before it is too_long, and whether
// a threshold applies (timeout= annotation, else LongRunFactor × p95 of recent successes).
func (e *Engine) LongRunThreshold(j api.JobSpec) (time.Duration, string, bool, error) {
	if d, ok := annotationDuration(j, "timeout"); ok {
		return d, "timeout=" + d.String(), true, nil
	}
	ds, err := e.cfg.Store.RecentDurations(j.ID, e.cfg.P95Window)
	if err != nil || len(ds) < e.cfg.MinSamples {
		return 0, "", false, err
	}
	p := P95(ds)
	return LongRunFactor * p, fmt.Sprintf("%d× p95 %s", LongRunFactor, p), true, nil
}

func (e *Engine) checkTooLong(ctx context.Context, rec JobRecord, now time.Time) error {
	j := rec.Spec
	last, ok, err := e.cfg.Store.LastRun(j.ID)
	if err != nil || !ok || last.Status != api.RunStarted || last.Started.IsZero() {
		return err
	}
	limit, why, ok, err := e.LongRunThreshold(j)
	if err != nil || !ok {
		return err
	}
	elapsed := now.Sub(last.Started)
	if elapsed <= limit {
		return nil
	}
	msg := fmt.Sprintf("run %s still running after %s (limit %s)", last.ID, elapsed.Round(time.Second), why)
	return e.open(ctx, j, api.AlertTooLong, now, msg)
}

// ObserveRun reacts to an ingested run (call after Store.PutRun): failures open a failed
// alert, success resolves all open alerts of the job, and a shadow-mode observation resolves
// a missed alert. Events older than the job's latest run only update history.
func (e *Engine) ObserveRun(ctx context.Context, r api.Run) error {
	if last, ok, err := e.cfg.Store.LastRun(r.JobID); err != nil {
		return err
	} else if ok && last.ID != r.ID && last.Started.After(r.Started) {
		return nil // stale (e.g. drained from an agent spool): a newer run already decided state
	}
	job := e.jobOrStub(r)
	at := r.Finished
	if at.IsZero() {
		at = e.Now()
	}
	switch {
	case r.Status == api.RunFailed || r.Status == api.RunTimedOut || failedAssertions(r) != "":
		return e.open(ctx, job, api.AlertFailed, at, failureMessage(r))
	case r.Status == api.RunSucceeded:
		return e.resolve(ctx, job, "", at)
	case r.Status == api.RunObserved:
		return e.resolve(ctx, job, api.AlertMissed, at)
	}
	return nil
}

// JobRemoved resolves the open alerts of a job that left the inventory.
func (e *Engine) JobRemoved(ctx context.Context, j api.JobSpec, at time.Time) error {
	return e.resolve(ctx, j, "", at)
}

// ScheduleChanged resolves a missed alert computed from a schedule that no longer applies.
func (e *Engine) ScheduleChanged(ctx context.Context, j api.JobSpec, at time.Time) error {
	return e.resolve(ctx, j, api.AlertMissed, at)
}

func (e *Engine) jobOrStub(r api.Run) api.JobSpec {
	if rec, ok, err := e.cfg.Store.Job(r.JobID); err == nil && ok {
		return rec.Spec
	}
	return api.JobSpec{ID: r.JobID, Host: r.Host, Name: r.JobID}
}

func (e *Engine) open(ctx context.Context, j api.JobSpec, kind api.AlertKind, at time.Time, msg string) error {
	a, existed, err := e.cfg.Store.OpenAlert(api.Alert{JobID: j.ID, Kind: kind, Opened: at, Message: msg})
	if err != nil || existed {
		return err
	}
	e.log.Info("alert opened", "job", j.ID, "kind", kind, "msg", msg)
	e.notify(ctx, Notification{Event: EventOpened, Alert: a, Job: j})
	return nil
}

// resolve resolves open alerts of j (all kinds if kind == "") and notifies each resolution.
func (e *Engine) resolve(ctx context.Context, j api.JobSpec, kind api.AlertKind, at time.Time) error {
	open, err := e.cfg.Store.JobAlerts(j.ID, true)
	if err != nil {
		return err
	}
	var hit []api.Alert
	for _, a := range open {
		if kind == "" || a.Kind == kind {
			hit = append(hit, a)
		}
	}
	if len(hit) == 0 {
		return nil
	}
	if kind == "" {
		err = e.cfg.Store.ResolveAlerts(j.ID, at)
	} else {
		err = e.cfg.Store.ResolveAlertKind(j.ID, kind, at)
	}
	if err != nil {
		return err
	}
	for _, a := range hit {
		a.Resolved = at
		e.log.Info("alert resolved", "job", j.ID, "kind", a.Kind)
		e.notify(ctx, Notification{Event: EventResolved, Alert: a, Job: j})
	}
	return nil
}

func (e *Engine) notify(ctx context.Context, n Notification) {
	if err := e.cfg.Notifier.Notify(ctx, n); err != nil {
		e.log.Error("alert notification failed", "job", n.Job.ID, "kind", n.Alert.Kind, "event", n.Event, "err", err)
	}
}

func failedAssertions(r api.Run) string {
	var bad []string
	for _, a := range r.Assertions {
		if !a.OK {
			s := a.Key
			if a.Detail != "" {
				s += ": " + a.Detail
			}
			bad = append(bad, s)
		}
	}
	return strings.Join(bad, "; ")
}

func failureMessage(r api.Run) string {
	var parts []string
	switch r.Status {
	case api.RunTimedOut:
		parts = append(parts, "timed out")
	case api.RunFailed:
		parts = append(parts, fmt.Sprintf("failed with exit code %d", r.ExitCode))
	}
	if r.Reason != "" {
		parts = append(parts, r.Reason)
	}
	if fa := failedAssertions(r); fa != "" {
		parts = append(parts, "assertions failed: "+fa)
	}
	if r.Attempt > 1 {
		parts = append(parts, fmt.Sprintf("attempt %d", r.Attempt))
	}
	return "run " + r.ID + " " + strings.Join(parts, "; ")
}

// P95 returns the 95th percentile (nearest-rank) of ds. ds must be non-empty.
func P95(ds []time.Duration) time.Duration {
	s := append([]time.Duration(nil), ds...)
	sort.Slice(s, func(i, j int) bool { return s[i] < s[j] })
	rank := int(math.Ceil(0.95*float64(len(s)))) - 1
	if rank < 0 {
		rank = 0
	}
	return s[rank]
}

// annotationDuration parses a duration annotation: Go syntax ("90s", "1h30m") plus a "d" day suffix ("2d").
func annotationDuration(j api.JobSpec, key string) (time.Duration, bool) {
	v, ok := j.Annotations[key]
	if !ok {
		return 0, false
	}
	d, err := ParseDuration(v)
	if err != nil || d <= 0 {
		return 0, false
	}
	return d, true
}

// ParseDuration is time.ParseDuration plus whole days ("2d", "1d12h").
func ParseDuration(s string) (time.Duration, error) {
	s = strings.TrimSpace(s)
	if i := strings.IndexByte(s, 'd'); i > 0 {
		days, err := strconv.Atoi(s[:i])
		if err != nil {
			return 0, fmt.Errorf("invalid duration %q", s)
		}
		rest := time.Duration(0)
		if s[i+1:] != "" {
			if rest, err = time.ParseDuration(s[i+1:]); err != nil {
				return 0, err
			}
		}
		return time.Duration(days)*24*time.Hour + rest, nil
	}
	return time.ParseDuration(s)
}

func discardLogger() *slog.Logger { return slog.New(slog.NewTextHandler(io.Discard, nil)) }
