package shadow

import (
	"crypto/sha1"
	"encoding/hex"
	"fmt"
	"sort"
	"strings"
	"time"

	"tick/api"
)

// Schedule yields fire times (cronexpr.Schedule satisfies it).
type Schedule interface {
	Next(t time.Time) time.Time
}

// Job is a crontab entry as shadow mode sees it.
type Job struct {
	ID       string
	User     string   // owner (user crontab) or user column (system crontab); "" matches any
	Command  string   // command text before the first unescaped %
	Stdin    string   // text after it (with % turned into newlines), "" if none
	Schedule Schedule // optional: disambiguates identical commands, enables missed-run detection
}

// minPrefix is the shortest logged command treated as a truncated version of a longer one
// (syslog daemons cut long lines).
const minPrefix = 120

func normalize(s string) string { return strings.Join(strings.Fields(s), " ") }

// commandForms are the ways cron may log a job's command.
func (j Job) commandForms() []string {
	forms := []string{normalize(j.Command)}
	if j.Stdin != "" {
		raw := j.Command + "%" + strings.ReplaceAll(j.Stdin, "\n", "%")
		forms = append(forms, normalize(raw), normalize(strings.TrimSuffix(raw, "%")), normalize(raw+"%"))
	}
	return forms
}

func (j Job) matches(o Observed) bool {
	if j.User != "" && o.User != "" && j.User != o.User {
		return false
	}
	got := normalize(o.Command)
	for _, f := range j.commandForms() {
		if got == f || len(got) >= minPrefix && strings.HasPrefix(f, got) {
			return true
		}
		// cron logs the raw line; the parser unescaped \% → %.
		if got == strings.ReplaceAll(f, "%", `\%`) || strings.ReplaceAll(got, `\%`, "%") == f {
			return true
		}
	}
	return false
}

// firesAt reports whether s fires within the minute (or second) containing t.
func firesAt(s Schedule, t time.Time) bool {
	for _, unit := range []time.Duration{time.Second, time.Minute} {
		start := t.Truncate(unit)
		if n := s.Next(start.Add(-time.Nanosecond)); !n.IsZero() && !n.Before(start) && !n.After(t) {
			return true
		}
	}
	return false
}

// Match assigns observed runs to jobs by command and user. When several jobs share a
// command, the one whose schedule fires at the observed time wins. It returns runs per job ID
// and the runs that match no job (e.g. a crontab Tick was not shown).
func Match(obs []Observed, jobs []Job) (map[string][]Observed, []Observed) {
	byJob := map[string][]Observed{}
	var unmatched []Observed
	for _, o := range obs {
		var cands []Job
		for _, j := range jobs {
			if j.matches(o) {
				cands = append(cands, j)
			}
		}
		if len(cands) == 0 {
			unmatched = append(unmatched, o)
			continue
		}
		pick := cands[0]
		for _, c := range cands {
			if c.Schedule != nil && firesAt(c.Schedule, o.Time) {
				pick = c
				break
			}
		}
		byJob[pick.ID] = append(byJob[pick.ID], o)
	}
	return byJob, unmatched
}

// MissedFires returns the fire times of s in (from, to-grace] with no observed start within
// [fire, fire+grace]. seen need not be sorted.
func MissedFires(s Schedule, seen []time.Time, from, to time.Time, grace time.Duration) []time.Time {
	sorted := append([]time.Time(nil), seen...)
	sort.Slice(sorted, func(i, j int) bool { return sorted[i].Before(sorted[j]) })
	var missed []time.Time
	i := 0
	for f, n := s.Next(from), 0; !f.IsZero() && !f.After(to.Add(-grace)) && n < 100000; f, n = s.Next(f), n+1 {
		for i < len(sorted) && sorted[i].Before(f) {
			i++
		}
		if i < len(sorted) && !sorted[i].After(f.Add(grace)) {
			i++
			continue
		}
		missed = append(missed, f)
	}
	return missed
}

// JobReport is one job's observed history over a window.
type JobReport struct {
	Job      Job
	Runs     []Observed
	Last     time.Time   // latest observed start, zero if never seen
	Failures int         // runs with a logged non-zero exit
	Missed   []time.Time // expected fire times with no observed start (nil without a Schedule)
}

// Analyze matches observed runs to jobs and, for jobs with a schedule, finds missed fire times
// in (from, to]. grace is how late a start may be and still count (cron logs within seconds;
// 2 minutes is generous).
func Analyze(jobs []Job, obs []Observed, from, to time.Time, grace time.Duration) ([]JobReport, []Observed) {
	byJob, unmatched := Match(obs, jobs)
	reports := make([]JobReport, 0, len(jobs))
	for _, j := range jobs {
		rep := JobReport{Job: j, Runs: byJob[j.ID]}
		var seen []time.Time
		for _, o := range rep.Runs {
			seen = append(seen, o.Time)
			if o.Time.After(rep.Last) {
				rep.Last = o.Time
			}
			if o.Failed() {
				rep.Failures++
			}
		}
		if j.Schedule != nil {
			rep.Missed = MissedFires(j.Schedule, seen, from, to, grace)
		}
		reports = append(reports, rep)
	}
	return reports, unmatched
}

// ToRun converts an observation into a journal/uplink run. The ID is derived from host, PID,
// time and command, so re-reading the same log never duplicates runs.
func ToRun(o Observed, jobID string) api.Run {
	sum := sha1.Sum([]byte(fmt.Sprintf("%s|%d|%d|%s", o.Host, o.PID, o.Time.UnixNano(), o.Command)))
	r := api.Run{
		ID:        "obs-" + hex.EncodeToString(sum[:10]),
		JobID:     jobID,
		Host:      o.Host,
		Scheduled: o.Time.Truncate(time.Minute),
		Started:   o.Time,
		Finished:  o.Ended,
		Status:    api.RunObserved,
		Attempt:   1,
		Reason:    "observed in the cron log; exit status unknown",
	}
	if o.ExitKnown {
		r.ExitCode = o.ExitCode
		if o.ExitCode != 0 {
			r.Status = api.RunFailed
			r.Reason = fmt.Sprintf("exit status %d (from the cron log)", o.ExitCode)
		} else {
			r.Reason = "observed in the cron log"
		}
	}
	if len(o.Notes) > 0 {
		r.Reason += "; " + strings.Join(o.Notes, "; ")
	}
	return r
}

// MissedRun is a skipped-run record for a fire time that cron never started.
func MissedRun(jobID, host string, fire, now time.Time) api.Run {
	sum := sha1.Sum([]byte(fmt.Sprintf("missed|%s|%s|%d", host, jobID, fire.UnixNano())))
	return api.Run{
		ID: "obs-" + hex.EncodeToString(sum[:10]), JobID: jobID, Host: host,
		Scheduled: fire, Started: now, Finished: now, Status: api.RunSkipped,
		Reason: "missed: no CRON line in the log for this fire time (cron down, wrong crontab, or log rotated)",
	}
}
