package controlplane

import (
	"errors"
	"fmt"
	"time"

	"tick/internal/cronexpr"
)

// CronScheduler is the production Scheduler backed by internal/cronexpr.
//
// A job with Timezone "" is evaluated in DefaultLocation (UTC if nil): the control plane
// does not know each host's local zone, so agents should send an explicit IANA zone.
type CronScheduler struct {
	DefaultLocation *time.Location
}

// Next implements Scheduler.
func (c CronScheduler) Next(schedule, tz string, after time.Time) (time.Time, error) {
	loc := c.DefaultLocation
	if loc == nil {
		loc = time.UTC
	}
	if tz != "" {
		l, err := time.LoadLocation(tz)
		if err != nil {
			return time.Time{}, fmt.Errorf("timezone %q: %w", tz, err)
		}
		loc = l
	}
	s, err := cronexpr.Parse(schedule, cronexpr.WithLocation(loc))
	if errors.Is(err, cronexpr.ErrReboot) {
		return time.Time{}, ErrNoSchedule
	}
	if err != nil {
		return time.Time{}, err
	}
	next := s.Next(after)
	if next.IsZero() {
		return time.Time{}, ErrNoSchedule
	}
	return next, nil
}
