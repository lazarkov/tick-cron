package cronexpr

import (
	"testing"
	"time"
)

// cronieModel is an independent, deliberately naive model of how cronie's main loop
// behaves: it wakes every real minute, looks at the wall clock, and on a wall-clock
// jump applies cronie's rules (fixed-time jobs catch up skipped minutes once, and do
// not run again for wall times already seen; wildcard jobs only ever look at the
// current wall time). It returns the fire instants in [from, to).
func cronieModel(e *Expression, from, to time.Time) []time.Time {
	var out []time.Time
	wallOf := func(t time.Time) time.Time {
		_, off := t.In(e.loc).Zone()
		return wall(t, off)
	}
	// Wall times are UTC-represented, so match them through a UTC copy of the expression.
	u := *e
	u.loc = time.UTC
	minute := u.Matches

	highWater := wallOf(from.Add(-time.Minute))
	prev := highWater
	for m := from; m.Before(to); m = m.Add(time.Minute) {
		w := wallOf(m)
		fire := false
		if e.FixedTime() {
			if w.After(highWater) {
				// Catch up every wall minute skipped since the last one we saw.
				for c := prev.Add(time.Minute); !c.After(w); c = c.Add(time.Minute) {
					if c.After(highWater) && minute(c) {
						fire = true
					}
				}
			}
		} else {
			fire = minute(w)
		}
		if fire {
			out = append(out, m)
		}
		if w.After(highWater) {
			highWater = w
		}
		prev = w
	}
	return out
}

func TestNextAgainstCronieModel(t *testing.T) {
	exprs := []string{
		"30 2 * * *", "0 2 * * *", "59 1 * * *", "0 3 * * *", "30 1 * * *", "0 1,2 * * *",
		"*/15 * * * *", "30 * * * *", "*/5 2 * * *", "*/20 1 * * *", "0 * * * *", "* * * * *",
		"15,45 1-3 * * *", "0 0 * * *", "7 2 8 3 *", "0 2 * * 0",
	}
	windows := []struct {
		tz       string
		from, to string
	}{
		{"America/New_York", "2026-03-07T00:00:00Z", "2026-03-10T00:00:00Z"},
		{"America/New_York", "2026-10-31T00:00:00Z", "2026-11-03T00:00:00Z"},
		{"Europe/Berlin", "2026-03-28T00:00:00Z", "2026-03-31T00:00:00Z"},
		{"Europe/Berlin", "2026-10-24T00:00:00Z", "2026-10-27T00:00:00Z"},
		{"Australia/Lord_Howe", "2026-04-04T00:00:00Z", "2026-04-07T00:00:00Z"}, // 30-minute DST
		{"Australia/Lord_Howe", "2026-10-03T00:00:00Z", "2026-10-06T00:00:00Z"},
	}
	for _, win := range windows {
		loc := loadLoc(t, win.tz)
		from, to := mustTime(t, win.from), mustTime(t, win.to)
		for _, ex := range exprs {
			e := mustParse(t, ex, loc)
			want := cronieModel(e, from, to)
			var got []time.Time
			for n := e.Next(from.Add(-time.Second)); n.Before(to); n = e.Next(n) {
				got = append(got, n)
			}
			if len(got) != len(want) {
				t.Errorf("%s %q: %d fires, model has %d", win.tz, ex, len(got), len(want))
				continue
			}
			for i := range got {
				if !got[i].Equal(want[i]) {
					t.Errorf("%s %q fire %d: Next=%s model=%s", win.tz, ex, i, got[i].In(loc), want[i].In(loc))
					break
				}
			}
		}
	}
}
