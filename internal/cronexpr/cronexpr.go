// Package cronexpr parses cron schedule expressions compatibly with cronie/vixie cron,
// plus the optional leading seconds field used by app-level cron libraries.
package cronexpr

import (
	"errors"
	"time"
)

// Schedule yields fire times.
type Schedule interface {
	// Next returns the first fire time strictly after t, in the schedule's location.
	// It returns the zero time if the schedule never fires again.
	Next(t time.Time) time.Time
	// String returns the normalized expression.
	String() string
}

// Option configures parsing.
type Option func(*options)

type options struct {
	loc            *time.Location
	allowSeconds   bool // accept 6-field "sec min hour dom month dow"
	requireSeconds bool
}

// WithLocation evaluates the schedule in loc (default time.Local).
func WithLocation(loc *time.Location) Option { return func(o *options) { o.loc = loc } }

// WithSeconds accepts an optional leading seconds field (default true).
func WithSeconds(allow bool) Option { return func(o *options) { o.allowSeconds = allow } }

// ErrReboot is returned by Parse for "@reboot", which has no fire times.
var ErrReboot = errors.New("cronexpr: @reboot has no periodic schedule")

// Parse parses expr (5 or 6 fields, or an @keyword).
func Parse(expr string, opts ...Option) (Schedule, error) {
	o := options{loc: time.Local, allowSeconds: true}
	for _, f := range opts {
		f(&o)
	}
	_ = o
	return nil, errors.New("cronexpr: not implemented")
}
