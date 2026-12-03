package shadow

import (
	"strings"
	"testing"
	"time"

	"tick/api"
)

var ref = time.Date(2026, 12, 3, 12, 0, 0, 0, time.UTC)

const debianSyslog = `Dec  3 01:59:58 web1 systemd[1]: Starting Daily apt upgrade...
Dec  3 02:00:01 web1 CRON[1234]: pam_unix(cron:session): session opened for user root(uid=0) by (uid=0)
Dec  3 02:00:01 web1 CRON[1234]: (root) CMD (/usr/local/bin/backup.sh)
Dec  3 02:00:01 web1 CRON[1235]: (www-data) CMD (cd /srv/app && php artisan schedule:run >> /dev/null 2>&1)
Dec  3 02:00:02 web1 CRON[1235]: pam_unix(cron:session): session closed for user www-data
Dec  3 02:03:17 web1 CRON[1234]: (CRON) info (No MTA installed, discarding output)
Dec  3 02:03:17 web1 CRON[1234]: (CRON) error (grandchild #1236 failed with exit status 2)
Dec  3 02:03:17 web1 CRON[1234]: pam_unix(cron:session): session closed for user root
Dec  3 02:05:01 web1 CRON[1300]: (root) CMD (command -v debian-sa1 > /dev/null && debian-sa1 1 1)
Dec  3 02:05:01 web1 sshd[999]: (root) CMD (not cron)
garbage line
Dec 13 02:00:01 web1 CRON[1400]: (root) CMD (/usr/local/bin/backup.sh)
`

const rhelCron = `Dec  3 04:01:01 db1 CROND[5001]: (root) CMD (run-parts /etc/cron.hourly)
Dec  3 04:01:01 db1 crond[5002]: (postgres) CMD (pg_dump -Fc app > /backups/app-$(date +\%F).dump)
Dec  3 04:01:44 db1 CROND[5002]: (postgres) CMDEND (pg_dump -Fc app > /backups/app-$(date +\%F).dump)
Dec  3 04:01:01 db1 /USR/SBIN/CRON[5003]: (root) CMD (echo old debian)
`

const modern = `2026-12-03T06:00:01.123456+00:00 web2 CRON[42]: (deploy) CMD (/opt/app/bin/report --daily)
2026-12-03T06:00:01+0000 web2 CRON[43]: (root) CMD (certbot renew -q)
Dec 03 06:00:01 web2 CRON[44]: (root) CMD (journalctl style)
2026-12-03T06:00:01 web2 crond[7]: USER root pid  99 cmd /usr/bin/busybox-job
2026-12-03T06:00:01+00:00 web2 CRON[45]: (root) CMD (printf 'a#011b')
`

func parse(t *testing.T, log string) []Observed {
	t.Helper()
	obs, err := ParseLog(strings.NewReader(log), ref, time.UTC)
	if err != nil {
		t.Fatal(err)
	}
	return obs
}

func TestParseDebian(t *testing.T) {
	obs := parse(t, debianSyslog)
	if len(obs) != 4 {
		t.Fatalf("got %d runs: %+v", len(obs), obs)
	}
	b := obs[0]
	if b.User != "root" || b.Command != "/usr/local/bin/backup.sh" || b.PID != 1234 || b.Host != "web1" ||
		!b.Time.Equal(time.Date(2026, 12, 3, 2, 0, 1, 0, time.UTC)) {
		t.Errorf("backup: %+v", b)
	}
	if !b.ExitKnown || b.ExitCode != 2 || !b.Failed() || !b.Ended.Equal(time.Date(2026, 12, 3, 2, 3, 17, 0, time.UTC)) {
		t.Errorf("backup end/exit: %+v", b)
	}
	if len(b.Notes) != 1 || !strings.Contains(b.Notes[0], "output discarded") {
		t.Errorf("notes: %v", b.Notes)
	}
	a := obs[1]
	if a.User != "www-data" || a.Command != "cd /srv/app && php artisan schedule:run >> /dev/null 2>&1" || a.ExitKnown || a.Ended.IsZero() {
		t.Errorf("artisan: %+v", a)
	}
	// Dec 13 is after ref (Dec 3) by more than a day: it must be last year's line.
	if obs[3].Time.Year() != 2025 {
		t.Errorf("year inference: %v", obs[3].Time)
	}
}

func TestParseRHELAndOldDebian(t *testing.T) {
	obs := parse(t, rhelCron)
	if len(obs) != 3 {
		t.Fatalf("got %d: %+v", len(obs), obs)
	}
	if obs[1].User != "postgres" || !strings.Contains(obs[1].Command, `+\%F`) || !obs[1].Ended.Equal(time.Date(2026, 12, 3, 4, 1, 44, 0, time.UTC)) {
		t.Errorf("cronie: %+v", obs[1])
	}
	if obs[2].Command != "echo old debian" {
		t.Errorf("old debian: %+v", obs[2])
	}
}

func TestParseModernFormats(t *testing.T) {
	obs := parse(t, modern)
	if len(obs) != 5 {
		t.Fatalf("got %d: %+v", len(obs), obs)
	}
	want := time.Date(2026, 12, 3, 6, 0, 1, 0, time.UTC)
	for i, o := range obs {
		if !o.Time.Truncate(time.Second).Equal(want) {
			t.Errorf("line %d time %v", i, o.Time)
		}
	}
	if obs[0].User != "deploy" || obs[0].Host != "web2" {
		t.Errorf("%+v", obs[0])
	}
	if obs[3].User != "root" || obs[3].PID != 99 || obs[3].Command != "/usr/bin/busybox-job" {
		t.Errorf("busybox: %+v", obs[3])
	}
	if obs[4].Command != "printf 'a\tb'" {
		t.Errorf("rsyslog escape: %q", obs[4].Command)
	}
}

func FuzzFeed(f *testing.F) {
	for _, l := range strings.Split(debianSyslog+rhelCron+modern, "\n") {
		f.Add(l)
	}
	f.Fuzz(func(t *testing.T, line string) {
		p := &Parser{Ref: ref, Loc: time.UTC}
		p.Feed(line)
		p.Feed(line)
		_ = p.Observed()
	})
}

type everyMin struct{}

func (everyMin) Next(t time.Time) time.Time { return t.Truncate(time.Minute).Add(time.Minute) }

type dailyAt struct{ h, m int }

func (d dailyAt) Next(t time.Time) time.Time {
	c := time.Date(t.Year(), t.Month(), t.Day(), d.h, d.m, 0, 0, time.UTC)
	if !c.After(t) {
		c = c.AddDate(0, 0, 1)
	}
	return c
}

func TestMatch(t *testing.T) {
	obs := parse(t, debianSyslog+rhelCron)
	jobs := []Job{
		{ID: "backup", User: "root", Command: "/usr/local/bin/backup.sh", Schedule: dailyAt{2, 0}},
		{ID: "artisan", User: "www-data", Command: "cd  /srv/app &&  php artisan schedule:run >> /dev/null 2>&1"},
		{ID: "artisan-as-root", User: "root", Command: "cd /srv/app && php artisan schedule:run >> /dev/null 2>&1"},
		// The crontab parser has already split at % and unescaped \%.
		{ID: "pgdump", User: "postgres", Command: "pg_dump -Fc app > /backups/app-$(date +%F).dump"},
	}
	byJob, unmatched := Match(obs, jobs)
	if len(byJob["backup"]) != 2 || len(byJob["artisan"]) != 1 || len(byJob["artisan-as-root"]) != 0 || len(byJob["pgdump"]) != 1 {
		t.Errorf("byJob = %v", keysCount(byJob))
	}
	if len(unmatched) != 3 { // debian-sa1, run-parts, old debian echo
		t.Errorf("unmatched = %+v", unmatched)
	}
}

func TestMatchDisambiguatesBySchedule(t *testing.T) {
	obs := parse(t, "Dec  3 14:30:01 h CRON[1]: (root) CMD (/opt/sync)\n")
	jobs := []Job{
		{ID: "morning", User: "root", Command: "/opt/sync", Schedule: dailyAt{9, 30}},
		{ID: "afternoon", User: "root", Command: "/opt/sync", Schedule: dailyAt{14, 30}},
	}
	byJob, _ := Match(obs, jobs)
	if len(byJob["afternoon"]) != 1 {
		t.Fatalf("got %v", keysCount(byJob))
	}
}

func TestMatchStdinAndTruncation(t *testing.T) {
	long := "/usr/bin/rsync -az --delete --exclude=.cache --exclude=node_modules /home/app/ backup@nas:/volume1/backups/app/ " + strings.Repeat("--x ", 40)
	obs := parse(t, "Dec  3 03:00:01 h CRON[1]: (u) CMD (mail -s hi root%body line%)\nDec  3 03:00:01 h CRON[2]: (u) CMD ("+long[:150]+")\n")
	jobs := []Job{{ID: "mail", Command: "mail -s hi root", Stdin: "body line\n"}, {ID: "rsync", Command: long}}
	byJob, unmatched := Match(obs, jobs)
	if len(byJob["mail"]) != 1 || len(byJob["rsync"]) != 1 || len(unmatched) != 0 {
		t.Fatalf("got %v unmatched %v", keysCount(byJob), unmatched)
	}
}

func keysCount(m map[string][]Observed) map[string]int {
	out := map[string]int{}
	for k, v := range m {
		out[k] = len(v)
	}
	return out
}

func TestMissedFires(t *testing.T) {
	from := time.Date(2026, 12, 3, 10, 0, 0, 0, time.UTC)
	to := from.Add(10 * time.Minute)
	var seen []time.Time
	for _, m := range []int{1, 2, 3, 5, 6, 9} {
		seen = append(seen, from.Add(time.Duration(m)*time.Minute+time.Second))
	}
	got := MissedFires(everyMin{}, seen, from, to, 30*time.Second)
	var mins []int
	for _, g := range got {
		mins = append(mins, g.Minute())
	}
	if len(mins) != 3 || mins[0] != 4 || mins[1] != 7 || mins[2] != 8 { // 10:10 is not past grace yet... it is: to-grace = 10:09:30
		t.Fatalf("missed minutes %v", mins)
	}
}

func TestAnalyzeAndToRun(t *testing.T) {
	obs := parse(t, debianSyslog)
	jobs := []Job{
		{ID: "backup", User: "root", Command: "/usr/local/bin/backup.sh", Schedule: dailyAt{2, 0}},
		{ID: "never-ran", User: "root", Command: "/opt/never", Schedule: dailyAt{3, 0}},
	}
	from, to := time.Date(2026, 12, 1, 0, 0, 0, 0, time.UTC), ref
	reps, _ := Analyze(jobs, obs, from, to, 2*time.Minute)
	if reps[0].Failures != 1 || len(reps[0].Missed) != 2 || reps[0].Missed[0].Day() != 1 || reps[0].Missed[1].Day() != 2 {
		t.Errorf("backup report: failures %d missed %v", reps[0].Failures, reps[0].Missed)
	}
	if len(reps[1].Runs) != 0 || len(reps[1].Missed) != 3 || !reps[1].Last.IsZero() {
		t.Errorf("never-ran report: %+v", reps[1])
	}

	r := ToRun(obs[0], "backup")
	if r.Status != api.RunFailed || r.ExitCode != 2 || !strings.Contains(r.Reason, "exit status 2") || !strings.Contains(r.Reason, "output discarded") ||
		r.Finished.IsZero() || r.Host != "web1" || r.ID == "" {
		t.Errorf("ToRun failed run: %+v", r)
	}
	if again := ToRun(parse(t, debianSyslog)[0], "backup"); again.ID != r.ID {
		t.Error("observed run IDs are not stable across re-reads")
	}
	r2 := ToRun(obs[2], "x")
	if r2.Status != api.RunObserved || r2.ExitCode != 0 {
		t.Errorf("ToRun observed: %+v", r2)
	}
	m := MissedRun("never-ran", "web1", reps[1].Missed[0], ref)
	if m.Status != api.RunSkipped || m.ID == MissedRun("never-ran", "web1", reps[1].Missed[1], ref).ID {
		t.Errorf("MissedRun: %+v", m)
	}
}
