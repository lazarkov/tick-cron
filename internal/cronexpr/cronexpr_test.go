package cronexpr

import (
	"errors"
	"strings"
	"testing"
	"time"
)

func loadLoc(t testing.TB, name string) *time.Location {
	t.Helper()
	loc, err := time.LoadLocation(name)
	if err != nil {
		t.Skipf("time zone %s unavailable: %v", name, err)
	}
	return loc
}

func mustParse(t testing.TB, expr string, loc *time.Location) *Expression {
	t.Helper()
	s, err := Parse(expr, WithLocation(loc))
	if err != nil {
		t.Fatalf("Parse(%q): %v", expr, err)
	}
	return s.(*Expression)
}

func mustTime(t testing.TB, s string) time.Time {
	t.Helper()
	tm, err := time.Parse(time.RFC3339Nano, s)
	if err != nil {
		t.Fatalf("bad time %q: %v", s, err)
	}
	return tm
}

// Each case lists consecutive fire times after `from`. The expected values were worked
// out by hand from calendars (1 Jan 2026 is a Thursday, 1 Mar 2026 a Sunday) and the
// 2026 DST dates: America/New_York 8 Mar 02:00 EST->03:00 EDT and 1 Nov 02:00 EDT->01:00
// EST; Europe/Berlin 29 Mar 02:00 CET->03:00 CEST and 25 Oct 03:00 CEST->02:00 CET.
var nextCases = []struct {
	name string
	expr string
	tz   string
	from string
	want []string // empty: never fires
}{
	{"every minute", "* * * * *", "UTC", "2026-01-01T00:00:00Z", []string{"2026-01-01T00:01:00Z", "2026-01-01T00:02:00Z"}},
	{"every minute mid-minute", "* * * * *", "UTC", "2026-01-01T00:00:30Z", []string{"2026-01-01T00:01:00Z"}},
	{"sub-second from", "* * * * *", "UTC", "2026-01-01T00:00:59.5Z", []string{"2026-01-01T00:01:00Z"}},
	{"step", "*/15 * * * *", "UTC", "2026-01-01T00:07:00Z", []string{"2026-01-01T00:15:00Z", "2026-01-01T00:30:00Z", "2026-01-01T00:45:00Z", "2026-01-01T01:00:00Z"}},
	{"start/step", "5/20 * * * *", "UTC", "2026-01-01T00:00:00Z", []string{"2026-01-01T00:05:00Z", "2026-01-01T00:25:00Z", "2026-01-01T00:45:00Z", "2026-01-01T01:05:00Z"}},
	{"range/step", "10-20/5 * * * *", "UTC", "2026-01-01T00:00:00Z", []string{"2026-01-01T00:10:00Z", "2026-01-01T00:15:00Z", "2026-01-01T00:20:00Z", "2026-01-01T01:10:00Z"}},
	{"list and range", "0 8-9,17 * * *", "UTC", "2026-01-01T08:30:00Z", []string{"2026-01-01T09:00:00Z", "2026-01-01T17:00:00Z", "2026-01-02T08:00:00Z"}},
	{"leading zeros", "00 03 * * *", "UTC", "2026-01-01T00:00:00Z", []string{"2026-01-01T03:00:00Z"}},
	{"yearly fields", "0 0 1 1 *", "UTC", "2026-06-15T00:00:00Z", []string{"2027-01-01T00:00:00Z", "2028-01-01T00:00:00Z"}},
	{"@yearly", "@yearly", "UTC", "2026-06-15T00:00:00Z", []string{"2027-01-01T00:00:00Z"}},
	{"@annually", "@annually", "UTC", "2026-12-31T23:59:59Z", []string{"2027-01-01T00:00:00Z"}},
	{"@monthly", "@monthly", "UTC", "2026-01-31T12:00:00Z", []string{"2026-02-01T00:00:00Z", "2026-03-01T00:00:00Z"}},
	{"@weekly from Sunday", "@weekly", "UTC", "2026-03-01T00:00:00Z", []string{"2026-03-08T00:00:00Z"}},
	{"@daily", "@daily", "UTC", "2026-03-01T00:00:00Z", []string{"2026-03-02T00:00:00Z"}},
	{"@midnight", "@midnight", "UTC", "2026-03-01T23:00:00Z", []string{"2026-03-02T00:00:00Z"}},
	{"@hourly", "@hourly", "UTC", "2026-03-01T00:30:00Z", []string{"2026-03-01T01:00:00Z", "2026-03-01T02:00:00Z"}},
	{"leap day", "0 0 29 2 *", "UTC", "2026-01-01T00:00:00Z", []string{"2028-02-29T00:00:00Z", "2032-02-29T00:00:00Z"}},
	{"leap day across 2100", "0 0 29 2 *", "UTC", "2096-03-01T00:00:00Z", []string{"2104-02-29T00:00:00Z"}},
	{"31st skips short months", "0 0 31 * *", "UTC", "2026-04-01T00:00:00Z", []string{"2026-05-31T00:00:00Z", "2026-07-31T00:00:00Z", "2026-08-31T00:00:00Z", "2026-10-31T00:00:00Z"}},
	{"30 Feb never", "0 0 30 2 *", "UTC", "2026-01-01T00:00:00Z", nil},
	{"31 Apr/Jun never", "0 0 31 4,6 *", "UTC", "2026-01-01T00:00:00Z", nil},
	{"dom OR dow", "0 0 10 * 5", "UTC", "2026-03-07T00:00:00Z", []string{"2026-03-10T00:00:00Z", "2026-03-13T00:00:00Z", "2026-03-20T00:00:00Z", "2026-03-27T00:00:00Z"}},
	{"first week OR Mondays", "0 0 1-7 * 1", "UTC", "2026-02-28T00:00:00Z", []string{
		"2026-03-01T00:00:00Z", "2026-03-02T00:00:00Z", "2026-03-03T00:00:00Z", "2026-03-04T00:00:00Z",
		"2026-03-05T00:00:00Z", "2026-03-06T00:00:00Z", "2026-03-07T00:00:00Z", "2026-03-09T00:00:00Z"}},
	{"starred dom step ANDs with dow", "0 0 */2 * 1", "UTC", "2026-03-01T00:00:00Z", []string{"2026-03-09T00:00:00Z", "2026-03-23T00:00:00Z", "2026-04-13T00:00:00Z", "2026-04-27T00:00:00Z"}},
	{"dom ? behaves as *", "0 12 ? * MON", "UTC", "2026-03-01T00:00:00Z", []string{"2026-03-02T12:00:00Z", "2026-03-09T12:00:00Z"}},
	{"sunday as 7", "0 0 * * 7", "UTC", "2026-03-02T00:00:00Z", []string{"2026-03-08T00:00:00Z"}},
	{"sunday as 0", "0 0 * * 0", "UTC", "2026-03-02T00:00:00Z", []string{"2026-03-08T00:00:00Z"}},
	{"sunday by name", "0 0 * * Sun", "UTC", "2026-03-02T00:00:00Z", []string{"2026-03-08T00:00:00Z"}},
	{"range through 7", "0 0 * * 5-7", "UTC", "2026-03-01T00:00:00Z", []string{"2026-03-06T00:00:00Z", "2026-03-07T00:00:00Z", "2026-03-08T00:00:00Z", "2026-03-13T00:00:00Z"}},
	{"names mixed case", "0 9 * jan-MAR Mon-FRI", "UTC", "2026-03-31T09:00:00Z", []string{"2027-01-01T09:00:00Z", "2027-01-04T09:00:00Z"}},
	{"weekdays", "30 8 * * 1-5", "UTC", "2026-03-06T09:00:00Z", []string{"2026-03-09T08:30:00Z"}},
	{"seconds step", "*/10 * * * * *", "UTC", "2026-01-01T12:00:05Z", []string{"2026-01-01T12:00:10Z", "2026-01-01T12:00:20Z"}},
	{"seconds fixed", "30 0 12 * * *", "UTC", "2026-01-01T00:00:00Z", []string{"2026-01-01T12:00:30Z", "2026-01-02T12:00:30Z"}},
	{"seconds wrap minute", "0,30 * * * * *", "UTC", "2026-01-01T00:00:45Z", []string{"2026-01-01T00:01:00Z", "2026-01-01T00:01:30Z"}},
	{"end of year rollover", "59 23 31 12 *", "UTC", "2026-12-31T23:59:00Z", []string{"2027-12-31T23:59:00Z"}},
	{"in other zone", "0 9 * * *", "Asia/Tokyo", "2025-12-31T23:00:00Z", []string{"2026-01-01T09:00:00+09:00", "2026-01-02T09:00:00+09:00"}},

	// America/New_York spring forward: 2026-03-08 02:00 EST -> 03:00 EDT.
	{"NY gap fixed job runs at jump", "30 2 * * *", "America/New_York", "2026-03-07T12:00:00-05:00", []string{"2026-03-08T03:00:00-04:00", "2026-03-09T02:30:00-04:00"}},
	{"NY gap fixed job at 2:00", "0 2 * * *", "America/New_York", "2026-03-08T00:00:00-05:00", []string{"2026-03-08T03:00:00-04:00", "2026-03-09T02:00:00-04:00"}},
	{"NY gap from last second before jump", "30 2 * * *", "America/New_York", "2026-03-08T01:59:59-05:00", []string{"2026-03-08T03:00:00-04:00"}},
	{"NY gap from jump instant", "30 2 * * *", "America/New_York", "2026-03-08T03:00:00-04:00", []string{"2026-03-09T02:30:00-04:00"}},
	{"NY gap list fires once", "0 2,3 * * *", "America/New_York", "2026-03-08T00:00:00-05:00", []string{"2026-03-08T03:00:00-04:00", "2026-03-09T02:00:00-04:00"}},
	{"NY gap hour-wildcard skips", "30 * * * *", "America/New_York", "2026-03-08T01:30:00-05:00", []string{"2026-03-08T03:30:00-04:00"}},
	{"NY gap interval continues", "*/15 * * * *", "America/New_York", "2026-03-08T01:45:00-05:00", []string{"2026-03-08T03:00:00-04:00", "2026-03-08T03:15:00-04:00"}},
	{"NY gap minute-wildcard skips day", "*/5 2 * * *", "America/New_York", "2026-03-08T00:00:00-05:00", []string{"2026-03-09T02:00:00-04:00"}},
	{"NY 03:00 job unaffected", "0 3 * * *", "America/New_York", "2026-03-08T00:00:00-05:00", []string{"2026-03-08T03:00:00-04:00", "2026-03-09T03:00:00-04:00"}},
	{"NY gap seconds field", "15 30 2 * * *", "America/New_York", "2026-03-08T00:00:00-05:00", []string{"2026-03-08T03:00:00-04:00"}},

	// America/New_York fall back: 2026-11-01 02:00 EDT -> 01:00 EST.
	{"NY overlap fixed job once", "30 1 * * *", "America/New_York", "2026-11-01T00:00:00-04:00", []string{"2026-11-01T01:30:00-04:00", "2026-11-02T01:30:00-05:00"}},
	{"NY overlap from second occurrence", "30 1 * * *", "America/New_York", "2026-11-01T01:10:00-05:00", []string{"2026-11-02T01:30:00-05:00"}},
	{"NY overlap wildcard keeps interval", "*/30 * * * *", "America/New_York", "2026-11-01T00:45:00-04:00", []string{
		"2026-11-01T01:00:00-04:00", "2026-11-01T01:30:00-04:00", "2026-11-01T01:00:00-05:00", "2026-11-01T01:30:00-05:00", "2026-11-01T02:00:00-05:00"}},
	{"NY overlap hourly", "0 * * * *", "America/New_York", "2026-11-01T00:30:00-04:00", []string{"2026-11-01T01:00:00-04:00", "2026-11-01T01:00:00-05:00", "2026-11-01T02:00:00-05:00"}},
	{"NY overlap 2:00 job", "0 2 * * *", "America/New_York", "2026-11-01T00:00:00-04:00", []string{"2026-11-01T02:00:00-05:00"}},
	{"NY overlap minute-wildcard repeats", "*/20 1 * * *", "America/New_York", "2026-11-01T01:30:00-04:00", []string{"2026-11-01T01:40:00-04:00", "2026-11-01T01:00:00-05:00", "2026-11-01T01:20:00-05:00", "2026-11-01T01:40:00-05:00", "2026-11-02T01:00:00-05:00"}},

	// Europe/Berlin: 2026-03-29 02:00 CET -> 03:00 CEST; 2026-10-25 03:00 CEST -> 02:00 CET.
	{"Berlin gap fixed", "30 2 * * *", "Europe/Berlin", "2026-03-28T12:00:00+01:00", []string{"2026-03-29T03:00:00+02:00", "2026-03-30T02:30:00+02:00"}},
	{"Berlin gap 6-field", "0 30 2 * * *", "Europe/Berlin", "2026-03-28T12:00:00+01:00", []string{"2026-03-29T03:00:00+02:00"}},
	{"Berlin overlap fixed once", "30 2 * * *", "Europe/Berlin", "2026-10-24T12:00:00+02:00", []string{"2026-10-25T02:30:00+02:00", "2026-10-26T02:30:00+01:00"}},
	{"Berlin overlap after first", "15 2 * * *", "Europe/Berlin", "2026-10-25T02:30:00+02:00", []string{"2026-10-26T02:15:00+01:00"}},
	{"Berlin overlap list wildcard hour", "15,45 * * * *", "Europe/Berlin", "2026-10-25T02:30:00+02:00", []string{
		"2026-10-25T02:45:00+02:00", "2026-10-25T02:15:00+01:00", "2026-10-25T02:45:00+01:00", "2026-10-25T03:15:00+01:00"}},
	{"Berlin midnight unaffected", "0 0 * * *", "Europe/Berlin", "2026-03-28T12:00:00+01:00", []string{"2026-03-29T00:00:00+01:00", "2026-03-30T00:00:00+02:00"}},
	{"Berlin weekly across DST", "0 2 * * 0", "Europe/Berlin", "2026-03-22T12:00:00+01:00", []string{"2026-03-29T03:00:00+02:00", "2026-04-05T02:00:00+02:00"}},
}

func TestNext(t *testing.T) {
	for _, tc := range nextCases {
		t.Run(tc.name, func(t *testing.T) {
			loc := loadLoc(t, tc.tz)
			e := mustParse(t, tc.expr, loc)
			cur := mustTime(t, tc.from)
			if len(tc.want) == 0 {
				if got := e.Next(cur); !got.IsZero() {
					t.Fatalf("Next(%s) = %s, want never", tc.from, got.Format(time.RFC3339))
				}
				return
			}
			for i, w := range tc.want {
				got := e.Next(cur)
				want := mustTime(t, w)
				if !got.Equal(want) {
					t.Fatalf("%q step %d: Next(%s) = %s, want %s", tc.expr, i, cur.In(loc).Format(time.RFC3339), got.Format(time.RFC3339), want.In(loc).Format(time.RFC3339))
				}
				if got.Location() != loc {
					t.Fatalf("Next returned location %v, want %v", got.Location(), loc)
				}
				cur = got
			}
		})
	}
}

func TestPrevInvertsNext(t *testing.T) {
	for _, tc := range nextCases {
		if len(tc.want) < 2 {
			continue
		}
		t.Run(tc.name, func(t *testing.T) {
			loc := loadLoc(t, tc.tz)
			e := mustParse(t, tc.expr, loc)
			// The latest fire before want[i] is want[i-1].
			for i := 1; i < len(tc.want); i++ {
				target := mustTime(t, tc.want[i])
				want := mustTime(t, tc.want[i-1])
				if got := e.Prev(target); !got.Equal(want) {
					t.Fatalf("Prev(%s) = %s, want %s", tc.want[i], got.Format(time.RFC3339), want.Format(time.RFC3339))
				}
			}
		})
	}
}

func TestPrev(t *testing.T) {
	cases := []struct{ expr, tz, at, want string }{
		{"0 0 29 2 *", "UTC", "2027-01-01T00:00:00Z", "2024-02-29T00:00:00Z"},
		{"* * * * *", "UTC", "2026-01-01T00:00:30Z", "2026-01-01T00:00:00Z"},
		{"* * * * *", "UTC", "2026-01-01T00:01:00Z", "2026-01-01T00:00:00Z"},
		{"*/10 * * * * *", "UTC", "2026-01-01T00:00:00.5Z", "2026-01-01T00:00:00Z"},
		{"0 0 1 1 *", "UTC", "2026-06-01T00:00:00Z", "2026-01-01T00:00:00Z"},
		{"30 2 * * *", "America/New_York", "2026-03-08T12:00:00-04:00", "2026-03-08T03:00:00-04:00"},
		{"0 0 30 2 *", "UTC", "2026-01-01T00:00:00Z", ""},
	}
	for _, tc := range cases {
		e := mustParse(t, tc.expr, loadLoc(t, tc.tz))
		got := e.Prev(mustTime(t, tc.at))
		if tc.want == "" {
			if !got.IsZero() {
				t.Errorf("%q Prev(%s) = %s, want zero", tc.expr, tc.at, got)
			}
			continue
		}
		if want := mustTime(t, tc.want); !got.Equal(want) {
			t.Errorf("%q Prev(%s) = %s, want %s", tc.expr, tc.at, got.Format(time.RFC3339), tc.want)
		}
	}
}

// A zone jumping more than maxDSTShift is not DST: the skipped day is simply skipped.
// Samoa skipped 30 Dec 2011 when it moved across the date line.
func TestLargeOffsetChangeIsNotCaughtUp(t *testing.T) {
	loc := loadLoc(t, "Pacific/Apia")
	e := mustParse(t, "0 12 30 12 *", loc)
	got := e.Next(time.Date(2011, 12, 29, 0, 0, 0, 0, loc))
	if got.Year() != 2012 || got.Month() != 12 || got.Day() != 30 || got.Hour() != 12 {
		t.Fatalf("Next = %s, want 2012-12-30 12:00 local", got)
	}
}

func TestNextIsStrictlyAfterAndMatches(t *testing.T) {
	exprs := []string{"* * * * *", "*/7 * * * *", "0 0 * * 1", "15 3 1,15 * *", "*/13 */5 * * * *", "0 0 13 * 5", "@hourly"}
	start := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	for _, ex := range exprs {
		e := mustParse(t, ex, time.UTC)
		cur := start
		for i := 0; i < 500; i++ {
			n := e.Next(cur)
			if !n.After(cur) {
				t.Fatalf("%q: Next(%s) = %s is not after", ex, cur, n)
			}
			if !e.Matches(n) {
				t.Fatalf("%q: Next(%s) = %s does not match", ex, cur, n)
			}
			cur = n
		}
	}
}

func TestParseErrors(t *testing.T) {
	cases := []struct {
		expr string
		opts []Option
		want string // substring of the error
	}{
		{"", nil, "empty expression"},
		{"* * * *", nil, "expected 5 fields (or 6 with seconds), got 4"},
		{"* * * * * * *", nil, "got 7"},
		{"* * * * * *", []Option{WithSeconds(false)}, "seconds field not allowed"},
		{"60 * * * *", nil, "out of range 0-59"},
		{"* 24 * * *", nil, "out of range 0-23"},
		{"* * 0 * *", nil, "out of range 1-31"},
		{"* * 32 * *", nil, "out of range 1-31"},
		{"* * * 13 *", nil, "out of range 1-12"},
		{"* * * * 8", nil, "out of range 0-7"},
		{"60 * * * * *", nil, "second field"},
		{"*/0 * * * *", nil, "step must be at least 1"},
		{"*/x * * * *", nil, "invalid step"},
		{"*/ * * * *", nil, "invalid step"},
		{"5-1 * * * *", nil, "reversed"},
		{"0 18-06 * * *", nil, "reversed"},
		{"a * * * *", nil, "invalid value"},
		{"* * * foo *", nil, "unknown name"},
		{"* * * * monday", nil, "three-letter"},
		{"* * * * 1-2-3", nil, "invalid number"},
		{"1,,2 * * * *", nil, "empty list element"},
		{"-5 * * * *", nil, "missing value"},
		{"? * * * *", nil, "only allowed"},
		{"0~30 * * * *", nil, "random ranges"},
		{"0 0 L * *", nil, "Quartz"},
		{"0 0 15W * *", nil, "Quartz"},
		{"0 0 * * 5#2", nil, "Quartz"},
		{"99999999999 * * * *", nil, "invalid number"},
		{"@Daily", nil, "keywords are lowercase"},
		{"@every 5m", nil, "unexpected text after keyword"},
		{"@fortnightly", nil, "unknown keyword"},
		{"@daily extra", nil, "unexpected text"},
	}
	for _, tc := range cases {
		_, err := Parse(tc.expr, tc.opts...)
		if err == nil {
			t.Errorf("Parse(%q) succeeded, want error containing %q", tc.expr, tc.want)
			continue
		}
		if !strings.Contains(err.Error(), tc.want) {
			t.Errorf("Parse(%q) = %q, want it to contain %q", tc.expr, err, tc.want)
		}
		var pe *ParseError
		if !errors.As(err, &pe) {
			t.Errorf("Parse(%q) error %T is not a *ParseError", tc.expr, err)
		}
	}
}

func TestParseValid(t *testing.T) {
	cases := []struct{ expr, str string }{
		{"*  *\t* * *", "* * * * *"},
		{"  0 0 * * SUN,sat ", "0 0 * * SUN,sat"},
		{"0 0 ? * MON-FRI", "0 0 ? * MON-FRI"},
		{"*/60 * * * *", "*/60 * * * *"},
		{"0 0 12 * * *", "0 0 12 * * *"},
		{"@daily", "@daily"},
		{"0 0 * * 7", "0 0 * * 7"},
		{"1-59/2 * * * *", "1-59/2 * * * *"},
	}
	for _, tc := range cases {
		s, err := Parse(tc.expr)
		if err != nil {
			t.Errorf("Parse(%q): %v", tc.expr, err)
			continue
		}
		if s.String() != tc.str {
			t.Errorf("Parse(%q).String() = %q, want %q", tc.expr, s.String(), tc.str)
		}
	}
}

func TestReboot(t *testing.T) {
	if _, err := Parse("@reboot"); !errors.Is(err, ErrReboot) {
		t.Fatalf("Parse(@reboot) = %v, want ErrReboot", err)
	}
}

func TestRequireSeconds(t *testing.T) {
	o := options{loc: time.UTC, allowSeconds: true, requireSeconds: true}
	if _, err := parse("* * * * *", o); err == nil {
		t.Fatal("5-field accepted with requireSeconds")
	}
	if _, err := parse("* * * * * *", o); err != nil {
		t.Fatal(err)
	}
}

func TestFixedTime(t *testing.T) {
	cases := map[string]bool{
		"30 2 * * *": true, "0 0 1 1 *": true, "*/5 2 * * *": false, "30 * * * *": false,
		"* * * * *": false, "@daily": true, "@hourly": false, "*/10 30 2 * * *": true, "0-30 2 * * *": true,
	}
	for expr, want := range cases {
		if got := mustParse(t, expr, time.UTC).FixedTime(); got != want {
			t.Errorf("FixedTime(%q) = %v, want %v", expr, got, want)
		}
	}
}

func TestDescribe(t *testing.T) {
	cases := []struct{ expr, want string }{
		{"* * * * *", "every minute"},
		{"*/5 * * * *", "every 5 minutes"},
		{"30 2 * * *", "at 02:30"},
		{"@daily", "at 00:00"},
		{"@hourly", "at minute 0, every hour"},
		{"0 9 * * 1-5", "at 09:00 on Monday through Friday"},
		{"0 0,12 * * *", "at 00:00 and 12:00"},
		{"*/15 9-17 * * *", "every 15 minutes, during 9 through 17"},
		{"0 0 1 * *", "at 00:00 on day-of-month 1"},
		{"0 0 13 * 5", "at 00:00 on day-of-month 13 or on Friday"},
		{"0 0 1 jan *", "at 00:00 on day-of-month 1 in January"},
		{"*/10 * * * * *", "every 10 seconds"},
		{"0 0 * * 7", "at 00:00 on Sunday"},
	}
	for _, tc := range cases {
		if got := mustParse(t, tc.expr, time.Local).Describe(); got != tc.want {
			t.Errorf("Describe(%q) = %q, want %q", tc.expr, got, tc.want)
		}
	}
	if got := mustParse(t, "0 3 * * *", time.UTC).Describe(); got != "at 03:00 (UTC)" {
		t.Errorf("Describe with zone = %q", got)
	}
}

func FuzzParse(f *testing.F) {
	for _, s := range []string{
		"* * * * *", "*/5 * * * *", "0 0 29 2 *", "0 0 1-7 * 1", "5/20 1-5,7 * jan-mar mon-fri",
		"*/10 * * * * *", "@daily", "@reboot", "0 0 30 2 *", "1,2,3-59/7 */3 ? * 0-7", "60 * * * *", "",
	} {
		f.Add(s)
	}
	ny, err := time.LoadLocation("America/New_York")
	if err != nil {
		ny = time.UTC
	}
	start := time.Date(2026, 3, 7, 23, 59, 30, 0, time.UTC)
	f.Fuzz(func(t *testing.T, expr string) {
		s, err := Parse(expr, WithLocation(time.UTC))
		if err != nil {
			return
		}
		e := s.(*Expression)
		n := e.Next(start)
		if !n.IsZero() {
			if !n.After(start) {
				t.Fatalf("%q: Next not after start: %s", expr, n)
			}
			if !e.Matches(n) {
				t.Fatalf("%q: Next %s does not match", expr, n)
			}
			if p := e.Prev(n.Add(time.Second)); !p.Equal(n) {
				t.Fatalf("%q: Prev(Next+1s) = %s, want %s", expr, p, n)
			}
		}
		again, err := Parse(e.String(), WithLocation(time.UTC))
		if err != nil {
			t.Fatalf("String() %q does not reparse: %v", e.String(), err)
		}
		if got := again.Next(start); !got.Equal(n) {
			t.Fatalf("reparsed %q Next = %s, want %s", e.String(), got, n)
		}
		_ = e.Describe()
		s2, _ := Parse(expr, WithLocation(ny))
		if n2 := s2.Next(start); !n2.IsZero() && !n2.After(start) {
			t.Fatalf("%q in New York: Next not after start", expr)
		}
	})
}
