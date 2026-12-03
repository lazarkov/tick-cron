// Package cronexpr parses cron schedule expressions compatibly with cronie/vixie cron,
// plus the optional leading seconds field used by app-level cron libraries.
//
// # Syntax
//
// An expression has five fields, "minute hour day-of-month month day-of-week", or six
// with a leading seconds field. Each field is a comma-separated list of elements:
//
//   - every value          a        a single value
//     a-b      inclusive range      */n      every n-th value of the full range
//     a-b/n    every n-th in a-b    a/n      every n-th value from a to the field maximum
//
// Months (jan-dec) and days of the week (sun-sat) may be given as case-insensitive
// three-letter names, also inside ranges. Day-of-week 0 and 7 are both Sunday.
// "?" is accepted in the day-of-month and day-of-week fields as a synonym for "*"
// (Spring/Quartz habit). The keywords @yearly, @annually, @monthly, @weekly, @daily,
// @midnight and @hourly are accepted (lowercase only, like cronie); @reboot parses to
// [ErrReboot] because it has no periodic fire times.
//
// Rejected on purpose (with a descriptive [ParseError]): reversed ranges such as
// "18-06" (cronie would silently never match some of them), step 0, cronie's random
// "~" ranges, Quartz "L", "W" and "#", and full day names such as "monday" (cronie only
// knows three-letter names).
//
// # Day matching
//
// Cronie's day rule applies: when either the day-of-month or the day-of-week field
// starts with "*" (or "?"), a day must match both fields; when both are restricted,
// a day matches if it matches either one. So "0 0 1-7 * 1" fires on the first seven
// days of the month AND on every Monday, while "0 0 */2 * 1" fires only on Mondays
// that fall on odd days.
//
// # Time zones and DST
//
// Schedules are evaluated against wall-clock time in the configured location
// ([WithLocation], default time.Local), and follow cronie's daylight-saving behaviour.
// Cronie distinguishes "wildcard" jobs, whose minute or hour field starts with "*",
// from "fixed-time" jobs, whose minute and hour fields are both explicit:
//
//   - Skipped wall time (spring forward): a fixed-time job scheduled inside the gap
//     fires once, at the instant of the jump (e.g. "30 2 * * *" in America/New_York on
//     the spring-forward day fires at 03:00 EDT). Wildcard jobs do not catch up; they
//     continue on their normal pattern after the jump ("30 * * * *" next fires at 03:30).
//   - Repeated wall time (fall back): a fixed-time job fires only in the first
//     occurrence of the repeated hour. Wildcard jobs keep their interval and fire in
//     both occurrences ("*/30 * * * *" fires at 01:00 and 01:30 EDT, then again at
//     01:00 and 01:30 EST).
//
// Cronie applies this special handling only to clock jumps of up to a few hours; Tick
// applies it to offset changes of at most 3 hours (every real DST rule is within that).
// Larger offset changes (e.g. a zone switching sides of the date line) are treated as
// plain wall-clock discontinuities: skipped times are skipped, repeated times repeat.
// The seconds field does not affect the wildcard/fixed classification.
//
// [Expression.Next] searches at most ten years ahead and returns the zero time when
// nothing matches in that span (for example "0 0 30 2 *").
package cronexpr

import (
	"errors"
	"fmt"
	"strconv"
	"strings"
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

// ParseError describes why an expression was rejected.
type ParseError struct {
	Expr   string // the whole expression as given
	Field  string // "second", "minute", "hour", "day-of-month", "month", "day-of-week"; "" for the whole expression
	Value  string // the offending text (a field or list element); may be empty
	Reason string // short human-readable reason, stable enough to group by
}

func (e *ParseError) Error() string {
	if e.Field == "" {
		return "cronexpr: " + e.Reason
	}
	return fmt.Sprintf("cronexpr: %s field %q: %s", e.Field, e.Value, e.Reason)
}

// Keywords maps each periodic @keyword to its 5-field equivalent.
var Keywords = map[string]string{
	"@yearly":   "0 0 1 1 *",
	"@annually": "0 0 1 1 *",
	"@monthly":  "0 0 1 * *",
	"@weekly":   "0 0 * * 0",
	"@daily":    "0 0 * * *",
	"@midnight": "0 0 * * *",
	"@hourly":   "0 * * * *",
}

// Expression is a parsed schedule. It implements [Schedule]; the value returned by
// [Parse] is always an *Expression.
type Expression struct {
	src        string    // normalized source
	keyword    string    // "@daily" etc., "" for field expressions
	hasSeconds bool      // written with 6 fields
	raw        [6]string // field text: second, minute, hour, dom, month, dow

	sec, min, hour, dom, month, dow uint64 // bit sets
	domStar, dowStar                bool   // field starts with * or ? (cronie DOM_STAR/DOW_STAR)
	minStar, hourStar               bool   // cronie MIN_STAR/HR_STAR: decides DST handling

	loc *time.Location
}

// Parse parses expr (5 or 6 fields, or an @keyword).
func Parse(expr string, opts ...Option) (Schedule, error) {
	o := options{loc: time.Local, allowSeconds: true}
	for _, f := range opts {
		f(&o)
	}
	if o.loc == nil {
		o.loc = time.Local
	}
	e, err := parse(expr, o)
	if err != nil {
		return nil, err
	}
	return e, nil
}

func parse(expr string, o options) (*Expression, error) {
	s := strings.TrimSpace(expr)
	perr := func(reason string) error { return &ParseError{Expr: expr, Reason: reason} }
	if s == "" {
		return nil, perr("empty expression")
	}
	keyword := ""
	if s[0] == '@' {
		if strings.ContainsAny(s, " \t") {
			return nil, perr(fmt.Sprintf("unexpected text after keyword %q", strings.Fields(s)[0]))
		}
		if s == "@reboot" {
			return nil, ErrReboot
		}
		def, ok := Keywords[s]
		if !ok {
			if lower := strings.ToLower(s); lower == "@reboot" || Keywords[lower] != "" {
				return nil, perr(fmt.Sprintf("unknown keyword %q (keywords are lowercase)", s))
			}
			return nil, perr(fmt.Sprintf("unknown keyword %q", s))
		}
		keyword, s = s, def
	}
	f := strings.Fields(s)
	e := &Expression{loc: o.loc, keyword: keyword}
	switch len(f) {
	case 5:
		if o.requireSeconds && keyword == "" {
			return nil, perr("expected 6 fields (with seconds), got 5")
		}
		e.raw = [6]string{"0", f[0], f[1], f[2], f[3], f[4]}
	case 6:
		if !o.allowSeconds {
			return nil, perr("expected 5 fields, got 6 (seconds field not allowed)")
		}
		e.hasSeconds = true
		copy(e.raw[:], f)
	default:
		if o.allowSeconds {
			return nil, perr(fmt.Sprintf("expected 5 fields (or 6 with seconds), got %d", len(f)))
		}
		return nil, perr(fmt.Sprintf("expected 5 fields, got %d", len(f)))
	}
	var err error
	var star bool
	if e.sec, _, err = parseField(expr, secondSpec, e.raw[0]); err != nil {
		return nil, err
	}
	if e.min, e.minStar, err = parseField(expr, minuteSpec, e.raw[1]); err != nil {
		return nil, err
	}
	if e.hour, e.hourStar, err = parseField(expr, hourSpec, e.raw[2]); err != nil {
		return nil, err
	}
	if e.dom, e.domStar, err = parseField(expr, domSpec, e.raw[3]); err != nil {
		return nil, err
	}
	if e.month, _, err = parseField(expr, monthSpec, e.raw[4]); err != nil {
		return nil, err
	}
	if e.dow, star, err = parseField(expr, dowSpec, e.raw[5]); err != nil {
		return nil, err
	}
	e.dowStar = star
	if keyword != "" {
		e.src = keyword
	} else {
		e.src = strings.Join(f, " ")
	}
	return e, nil
}

type fieldSpec struct {
	name      string
	min, max  int
	names     map[string]int
	allowQues bool // "?" accepted as "*"
}

var (
	secondSpec = fieldSpec{name: "second", min: 0, max: 59}
	minuteSpec = fieldSpec{name: "minute", min: 0, max: 59}
	hourSpec   = fieldSpec{name: "hour", min: 0, max: 23}
	domSpec    = fieldSpec{name: "day-of-month", min: 1, max: 31, allowQues: true}
	monthSpec  = fieldSpec{name: "month", min: 1, max: 12, names: map[string]int{
		"jan": 1, "feb": 2, "mar": 3, "apr": 4, "may": 5, "jun": 6,
		"jul": 7, "aug": 8, "sep": 9, "oct": 10, "nov": 11, "dec": 12}}
	dowSpec = fieldSpec{name: "day-of-week", min: 0, max: 7, allowQues: true, names: map[string]int{
		"sun": 0, "mon": 1, "tue": 2, "wed": 3, "thu": 4, "fri": 5, "sat": 6}}
)

// parseField returns the bit set for one field and whether it starts with "*" (or "?").
func parseField(expr string, spec fieldSpec, field string) (uint64, bool, error) {
	fail := func(value, reason string) (uint64, bool, error) {
		return 0, false, &ParseError{Expr: expr, Field: spec.name, Value: value, Reason: reason}
	}
	if strings.ContainsRune(field, '~') {
		return fail(field, "random ranges (~) are not supported")
	}
	if strings.ContainsRune(field, '#') {
		return fail(field, "Quartz-style '#' (nth weekday) is not supported")
	}
	star := strings.HasPrefix(field, "*") || (spec.allowQues && strings.HasPrefix(field, "?"))
	var set uint64
	for _, part := range strings.Split(field, ",") {
		if part == "" {
			return fail(field, "empty list element")
		}
		rng, stepStr, hasStep := strings.Cut(part, "/")
		var lo, hi int
		switch {
		case rng == "*" || (spec.allowQues && rng == "?"):
			lo, hi = spec.min, spec.max
		case rng == "?":
			return fail(part, "'?' is only allowed in the day-of-month and day-of-week fields")
		default:
			a, b, isRange := strings.Cut(rng, "-")
			var err error
			if lo, err = parseValue(spec, a); err != nil {
				return fail(part, err.Error())
			}
			switch {
			case isRange:
				if hi, err = parseValue(spec, b); err != nil {
					return fail(part, err.Error())
				}
				if lo > hi {
					return fail(part, fmt.Sprintf("range %s is reversed: cron does not wrap ranges (write %d-%d,%d-%d)", rng, lo, spec.max, spec.min, hi))
				}
			case hasStep:
				hi = spec.max
			default:
				hi = lo
			}
		}
		step := 1
		if hasStep {
			n, ok := parseDigits(stepStr)
			if !ok {
				return fail(part, fmt.Sprintf("invalid step %q", stepStr))
			}
			if n == 0 {
				return fail(part, "step must be at least 1")
			}
			step = n
		}
		for v := lo; v <= hi; v += step {
			set |= 1 << uint(v)
		}
	}
	if spec.name == dowSpec.name && set&(1<<7) != 0 {
		set = set&^(1<<7) | 1 // 7 is Sunday, like 0
	}
	return set, star, nil
}

func parseValue(spec fieldSpec, s string) (int, error) {
	if s == "" {
		return 0, errors.New("missing value")
	}
	if n, ok := parseDigits(s); ok {
		if n < spec.min || n > spec.max {
			return 0, fmt.Errorf("value %s out of range %d-%d", s, spec.min, spec.max)
		}
		return n, nil
	}
	if s[0] >= '0' && s[0] <= '9' {
		if strings.HasSuffix(s, "W") || strings.HasSuffix(s, "L") {
			return 0, errors.New("Quartz-style L/W is not supported")
		}
		return 0, fmt.Errorf("invalid number %q", s)
	}
	if s == "L" || s == "LW" {
		return 0, errors.New("Quartz-style L/W is not supported")
	}
	if spec.names == nil {
		return 0, fmt.Errorf("invalid value %q", s)
	}
	if v, ok := spec.names[strings.ToLower(s)]; ok {
		return v, nil
	}
	if len(s) > 3 {
		if _, ok := spec.names[strings.ToLower(s[:3])]; ok {
			return 0, fmt.Errorf("unknown name %q (use three-letter names such as %q)", s, strings.ToLower(s[:3]))
		}
	}
	return 0, fmt.Errorf("unknown name %q", s)
}

// parseDigits parses a non-empty run of ASCII digits, rejecting absurdly long ones.
func parseDigits(s string) (int, bool) {
	if s == "" || len(s) > 6 {
		return 0, false
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return 0, false
		}
	}
	n, err := strconv.Atoi(s)
	return n, err == nil
}

// String returns the normalized expression: the keyword as written, or the fields
// separated by single spaces (5 or 6 fields, as written).
func (e *Expression) String() string { return e.src }

// HasSeconds reports whether the expression was written with a seconds field.
func (e *Expression) HasSeconds() bool { return e.hasSeconds }

// Location returns the location the schedule is evaluated in.
func (e *Expression) Location() *time.Location { return e.loc }

// FixedTime reports whether cronie would treat the job as fixed-time for DST purposes:
// both the minute and the hour field are explicit (neither starts with "*").
func (e *Expression) FixedTime() bool { return !e.minStar && !e.hourStar }

// Matches reports whether the wall-clock time of t (in the schedule's location) matches
// every field. It ignores the DST rules that [Expression.Next] applies.
func (e *Expression) Matches(t time.Time) bool {
	t = t.In(e.loc)
	return has(e.sec, t.Second()) && has(e.min, t.Minute()) && has(e.hour, t.Hour()) &&
		has(e.month, int(t.Month())) && e.dayMatch(t.Day(), int(t.Weekday()))
}

func has(set uint64, v int) bool { return set&(1<<uint(v)) != 0 }

func (e *Expression) dayMatch(dom, dow int) bool {
	d, w := has(e.dom, dom), has(e.dow, dow)
	if e.domStar || e.dowStar {
		return d && w
	}
	return d || w
}
