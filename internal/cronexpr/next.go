package cronexpr

import (
	"math/bits"
	"time"
)

const (
	// searchYears bounds the search for the next fire time. The longest legitimate
	// gap is 8 years ("0 0 29 2 *" across a non-leap century year such as 2100).
	searchYears = 10
	// maxDSTShift is the largest UTC-offset change treated as a DST transition.
	maxDSTShift = 3 * 60 * 60
)

// Next returns the first fire time strictly after t, in the schedule's location,
// applying cronie's DST rules (see the package documentation). It returns the zero
// time if nothing matches within ten years.
func (e *Expression) Next(t time.Time) time.Time {
	from := t.Truncate(time.Second).Add(time.Second)
	deadline := from.AddDate(searchYears, 0, 0)
	fixed := e.FixedTime()
	for from.Before(deadline) {
		lf := from.In(e.loc)
		_, off := lf.Zone()
		segStart, segEnd := lf.ZoneBounds()

		var prevOff int
		if !segStart.IsZero() {
			_, prevOff = segStart.Add(-time.Second).In(e.loc).Zone()
		}

		// Spring forward: a fixed-time job scheduled inside the skipped wall-clock
		// interval fires once, at the instant of the jump.
		if fixed && !segStart.IsZero() && segStart.Equal(from) {
			if gap := off - prevOff; gap > 0 && gap <= maxDSTShift {
				if _, ok := e.civilNext(wall(segStart, prevOff), wall(segStart, off)); ok {
					return segStart.In(e.loc)
				}
			}
		}

		// Fall back: wall times before dupUntil already happened in the previous
		// segment; fixed-time jobs do not fire twice.
		var dupUntil time.Time
		if fixed && !segStart.IsZero() {
			if shift := prevOff - off; shift > 0 && shift <= maxDSTShift {
				dupUntil = wall(segStart, prevOff)
			}
		}

		end := deadline
		if !segEnd.IsZero() && segEnd.Before(deadline) {
			end = segEnd
		}
		wFrom, wEnd := wall(from, off), wall(end, off)
		for {
			w, ok := e.civilNext(wFrom, wEnd)
			if !ok {
				break
			}
			if w.Before(dupUntil) {
				wFrom = dupUntil
				continue
			}
			return time.Unix(w.Unix()-int64(off), 0).In(e.loc)
		}
		if !end.Before(deadline) {
			break
		}
		from = end
	}
	return time.Time{}
}

// Prev returns the latest fire time strictly before t (the zero time if there is none
// within about ten years). It is defined in terms of Next, so it agrees with Next's
// DST behaviour: Next(Prev(t)) >= t whenever Prev(t) is non-zero.
func (e *Expression) Prev(t time.Time) time.Time {
	// fires(s) reports whether some fire time lies in (s, t).
	fires := func(s int64) bool {
		n := e.Next(time.Unix(s, 0))
		return !n.IsZero() && n.Before(t)
	}
	hi := t.Unix() // fires(hi) is false: Next(hi) > hi >= floor(t), and fires are whole seconds
	if t.Nanosecond() > 0 {
		hi++ // still false: Next(ceil t) > t
	}
	limit := int64(searchYears) * 366 * 24 * 3600
	for w := int64(1); w <= limit; w *= 4 {
		lo := hi - w
		if !fires(lo) {
			hi = lo // (lo, t) has no fire; keep searching further back
			continue
		}
		// Invariant: fires(lo) && !fires(hi). Find the largest s with fires(s).
		for hi-lo > 1 {
			mid := lo + (hi-lo)/2
			if fires(mid) {
				lo = mid
			} else {
				hi = mid
			}
		}
		return e.Next(time.Unix(lo, 0))
	}
	return time.Time{}
}

// wall converts an instant to its wall-clock reading at UTC offset off, represented
// as a UTC time so that calendar arithmetic is free of DST.
func wall(t time.Time, off int) time.Time {
	return time.Unix(t.Unix()+int64(off), 0).UTC()
}

// civilNext finds the first wall-clock time in [from, limit) that matches every field.
// Both bounds are UTC-represented wall times (see wall).
func (e *Expression) civilNext(from, limit time.Time) (time.Time, bool) {
	t := from
	for t.Before(limit) {
		y, mo, d := t.Date()
		if !has(e.month, int(mo)) {
			t = time.Date(y, mo+1, 1, 0, 0, 0, 0, time.UTC)
			continue
		}
		if !e.dayMatch(d, int(t.Weekday())) {
			t = time.Date(y, mo, d+1, 0, 0, 0, 0, time.UTC)
			continue
		}
		h := t.Hour()
		nh := nextBit(e.hour, h)
		if nh < 0 {
			t = time.Date(y, mo, d+1, 0, 0, 0, 0, time.UTC)
			continue
		}
		if nh != h {
			t = time.Date(y, mo, d, nh, 0, 0, 0, time.UTC)
			continue
		}
		m := t.Minute()
		nm := nextBit(e.min, m)
		if nm < 0 {
			t = time.Date(y, mo, d, h+1, 0, 0, 0, time.UTC)
			continue
		}
		if nm != m {
			t = time.Date(y, mo, d, h, nm, 0, 0, time.UTC)
			continue
		}
		s := t.Second()
		ns := nextBit(e.sec, s)
		if ns < 0 {
			t = time.Date(y, mo, d, h, m+1, 0, 0, time.UTC)
			continue
		}
		t = time.Date(y, mo, d, h, m, ns, 0, time.UTC)
		return t, t.Before(limit)
	}
	return time.Time{}, false
}

// nextBit returns the smallest set bit >= from, or -1.
func nextBit(set uint64, from int) int {
	if from >= 64 {
		return -1
	}
	rest := set >> uint(from)
	if rest == 0 {
		return -1
	}
	return from + bits.TrailingZeros64(rest)
}
