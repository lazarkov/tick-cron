package cronexpr

import (
	"fmt"
	"strconv"
	"strings"
	"time"
)

var (
	monthNames = []string{"", "January", "February", "March", "April", "May", "June", "July",
		"August", "September", "October", "November", "December"}
	dayNames = []string{"Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"}
)

// Describe returns a short English description, e.g. "at 02:30 on Monday through
// Friday" or "every 5 minutes". It is meant for humans and its wording may change.
func (e *Expression) Describe() string {
	parts := []string{e.describeTime()}
	if d := e.describeDays(); d != "" {
		parts = append(parts, d)
	}
	if e.loc != time.Local && e.loc != nil {
		parts = append(parts, "("+e.loc.String()+")")
	}
	return strings.Join(parts, " ")
}

func (e *Expression) describeTime() string {
	secRaw, minRaw, hourRaw := e.raw[0], e.raw[1], e.raw[2]
	s, sOK := single(secRaw)
	m, mOK := single(minRaw)
	h, hOK := single(hourRaw)
	if mOK && hOK {
		if sOK {
			return "at " + clock(h, m, s)
		}
		return phrase(secRaw, "second", "seconds", nil) + " during " + clock(h, m, 0)
	}
	if mOK && sOK && hourRaw != "*" {
		if hours, ok := plainList(hourRaw); ok && len(hours) <= 6 {
			times := make([]string, len(hours))
			for i, hv := range hours {
				times[i] = clock(hv, m, s)
			}
			return "at " + joinAnd(times)
		}
	}
	var out []string
	if e.hasSeconds && secRaw != "0" {
		out = append(out, phrase(secRaw, "second", "seconds", nil))
	}
	switch {
	case minRaw == "*" && len(out) > 0:
		// "every 10 seconds" already covers every minute
	case mOK:
		out = append(out, "at minute "+strconv.Itoa(m))
	default:
		out = append(out, phrase(minRaw, "minute", "minutes", nil))
	}
	switch {
	case hourRaw == "*" && (minRaw == "*" || strings.HasPrefix(minRaw, "*/")):
	case hourRaw == "*":
		out = append(out, "every hour")
	default:
		out = append(out, "during "+phrase(hourRaw, "hour", "hours", nil))
	}
	return strings.Join(out, ", ")
}

func (e *Expression) describeDays() string {
	domRaw, monRaw, dowRaw := e.raw[3], e.raw[4], e.raw[5]
	var days string
	dom := "day-of-month " + phrase(domRaw, "day", "days", nil)
	if strings.HasPrefix(domRaw, "*/") {
		dom = phrase(domRaw, "day", "days", nil)
	}
	dow := phrase(dowRaw, "day", "days", func(v int) string { return dayNames[v] })
	switch {
	case !e.domStar && !e.dowStar:
		days = "on " + dom + " or on " + dow
	case !e.domStar:
		days = "on " + dom
	case !e.dowStar:
		days = "on " + dow
	}
	if monRaw != "*" {
		mon := "in " + phrase(monRaw, "month", "months", func(v int) string { return monthNames[v] })
		if days == "" {
			return mon
		}
		return days + " " + mon
	}
	return days
}

// phrase renders one field. name renders a value (nil: the number itself).
func phrase(raw, unit, plural string, name func(int) string) string {
	val := func(s string) string {
		v, ok := lookup(s, unit)
		if !ok {
			return s
		}
		if name != nil {
			return name(v)
		}
		return strconv.Itoa(v)
	}
	elems := strings.Split(raw, ",")
	out := make([]string, 0, len(elems))
	for _, el := range elems {
		rng, step, hasStep := strings.Cut(el, "/")
		switch {
		case (rng == "*" || rng == "?") && !hasStep:
			out = append(out, "every "+unit)
		case rng == "*" || rng == "?":
			out = append(out, "every "+step+" "+plural)
		case hasStep:
			a, b, isRange := strings.Cut(rng, "-")
			if isRange {
				out = append(out, fmt.Sprintf("every %s %s from %s through %s", step, plural, val(a), val(b)))
			} else {
				out = append(out, fmt.Sprintf("every %s %s starting at %s", step, plural, val(a)))
			}
		default:
			a, b, isRange := strings.Cut(rng, "-")
			if isRange {
				out = append(out, val(a)+" through "+val(b))
			} else {
				out = append(out, val(a))
			}
		}
	}
	return joinAnd(out)
}

// lookup resolves a number or a month/day name (unit "month" or "day").
func lookup(s, unit string) (int, bool) {
	if n, ok := parseDigits(s); ok {
		return n, true
	}
	switch unit {
	case "month":
		v, ok := monthSpec.names[strings.ToLower(s)]
		return v, ok
	case "day":
		v, ok := dowSpec.names[strings.ToLower(s)]
		return v, ok
	}
	return 0, false
}

func single(raw string) (int, bool) { return parseDigits(raw) }

func plainList(raw string) ([]int, bool) {
	var out []int
	for _, el := range strings.Split(raw, ",") {
		n, ok := parseDigits(el)
		if !ok {
			return nil, false
		}
		out = append(out, n)
	}
	return out, true
}

func clock(h, m, s int) string {
	if s != 0 {
		return fmt.Sprintf("%02d:%02d:%02d", h, m, s)
	}
	return fmt.Sprintf("%02d:%02d", h, m)
}

func joinAnd(items []string) string {
	switch len(items) {
	case 0:
		return ""
	case 1:
		return items[0]
	}
	return strings.Join(items[:len(items)-1], ", ") + " and " + items[len(items)-1]
}
