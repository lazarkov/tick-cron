package controlplane

import (
	"context"
	"errors"
	"strings"
	"sync"
	"time"
)

var t0 = time.Date(2026, 3, 1, 3, 0, 0, 0, time.UTC)

// fakeClock is a settable Clock.
type fakeClock struct {
	mu sync.Mutex
	t  time.Time
}

func (c *fakeClock) Now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.t
}

func (c *fakeClock) Set(t time.Time) {
	c.mu.Lock()
	c.t = t
	c.mu.Unlock()
}

// everySched understands "every <duration>" (fires on multiples of the duration since the epoch),
// "@reboot" (ErrNoSchedule) and fails on anything else.
var everySched = NextFunc(func(schedule, tz string, after time.Time) (time.Time, error) {
	if schedule == "@reboot" {
		return time.Time{}, ErrNoSchedule
	}
	rest, ok := strings.CutPrefix(schedule, "every ")
	if !ok {
		return time.Time{}, errors.New("fake: unsupported schedule " + schedule)
	}
	d, err := time.ParseDuration(rest)
	if err != nil {
		return time.Time{}, err
	}
	return after.Truncate(d).Add(d), nil
})

// recorder is a Notifier that remembers what it was asked to send.
type recorder struct {
	mu  sync.Mutex
	got []Notification
	err error
}

func (r *recorder) Notify(_ context.Context, n Notification) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.got = append(r.got, n)
	return r.err
}

func (r *recorder) all() []Notification {
	r.mu.Lock()
	defer r.mu.Unlock()
	return append([]Notification(nil), r.got...)
}

func (r *recorder) reset() {
	r.mu.Lock()
	r.got = nil
	r.mu.Unlock()
}
