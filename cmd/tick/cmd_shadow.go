package main

import (
	"bytes"
	"context"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"sort"
	"strings"
	"time"

	"tick/api"
	"tick/internal/journal"
	"tick/internal/shadow"
)

func init() {
	register(command{name: "shadow", summary: "observe-only: inventory jobs and find missed runs from cron's logs", run: cmdShadow})
}

// defaultLogs are where distributions write CRON lines.
var defaultLogs = []string{"/var/log/syslog", "/var/log/cron", "/var/log/cron.log", "/var/log/messages"}

func cmdShadow(args []string) int {
	fs := flag.NewFlagSet("shadow", flag.ContinueOnError)
	var logs, userFiles, systemFiles stringList
	fs.Var(&logs, "log", "log file with CRON lines, or - for stdin (repeatable; default: /var/log/syslog, /var/log/cron, ... or journalctl)")
	fs.Var(&userFiles, "crontab", "user crontab file (repeatable; default: system crontabs as root, else crontab -l)")
	fs.Var(&systemFiles, "system", "system crontab file with a user column (repeatable)")
	since := fs.String("since", "24h", "look back this far: a duration (24h, 7d) or a date")
	grace := fs.Duration("grace", 2*time.Minute, "how late a start may be and still count as on time")
	record := fs.Bool("record", false, "write observed and missed runs to the journal (idempotent)")
	jpath := journalFlag(fs)
	push := fs.Bool("push", false, "send the inventory and observed runs to the control plane (needs --server)")
	upf := addUplinkFlags(fs)
	upTimeout := fs.Duration("uplink-timeout", 30*time.Second, "with --push: how long to try before spooling")
	fs.Usage = func() {
		fmt.Fprintln(os.Stderr, "usage: tick shadow [--log FILE]... [--crontab FILE]... [--since 24h] [--record]\n\nReads cron's own log lines; executes nothing and changes nothing.")
		fs.PrintDefaults()
	}
	if _, err := parseFlags(fs, args); err != nil {
		return 2
	}
	now := time.Now()
	from, err := parseSince(*since, now)
	if err != nil {
		return errorf("%v", err)
	}

	logText, used, err := readCronLogs(logs, from)
	if err != nil {
		return errorf("%v", err)
	}
	obs, err := shadow.ParseLog(bytes.NewReader(logText), now, time.Local)
	if err != nil {
		return errorf("reading logs: %v", err)
	}
	var inWindow []shadow.Observed
	for _, o := range obs {
		if !o.Time.Before(from) {
			inWindow = append(inWindow, o)
		}
	}

	loaded, warns, lerr := loadJobs(sourcesFromFlags(userFiles, systemFiles))
	for _, w := range warns {
		fmt.Fprintf(os.Stderr, "tick: %s\n", w)
	}
	if lerr != nil {
		fmt.Fprintf(os.Stderr, "tick: %v; listing log lines only\n", lerr)
	}
	sortLoaded(loaded)
	var jobs []shadow.Job
	schedules := map[string]string{}
	for _, lj := range loaded {
		j := shadow.Job{ID: lj.ID, User: lj.Owner, Command: lj.Entry.Command, Stdin: lj.Entry.Stdin}
		if lj.Schedule != nil {
			j.Schedule = lj.Schedule
		}
		jobs = append(jobs, j)
		schedules[lj.ID] = lj.Entry.Schedule
	}
	reports, unmatched := shadow.Analyze(jobs, inWindow, from, now, *grace)

	fmt.Printf("shadow: %d cron run(s) in %s since %s\n\n", len(inWindow), strings.Join(used, ", "), from.Format("2006-01-02 15:04"))
	fmt.Printf("%-28s %-16s %-10s %5s %6s %7s  %s\n", "JOB", "SCHEDULE", "USER", "RUNS", "FAILED", "MISSED", "LAST SEEN")
	for _, rep := range reports {
		last := "never"
		if !rep.Last.IsZero() {
			last = rep.Last.Format("2006-01-02 15:04:05")
		}
		missed := "-"
		if rep.Job.Schedule != nil {
			missed = fmt.Sprint(len(rep.Missed))
		}
		fmt.Printf("%-28s %-16s %-10s %5d %6d %7s  %s\n", rep.Job.ID, schedules[rep.Job.ID], rep.Job.User, len(rep.Runs), rep.Failures, missed, last)
		for i, m := range rep.Missed {
			if i == 3 {
				fmt.Printf("    ... and %d more\n", len(rep.Missed)-3)
				break
			}
			fmt.Printf("    missed %s\n", m.Format("2006-01-02 15:04"))
		}
	}
	if len(unmatched) > 0 {
		fmt.Printf("\n%d run(s) of commands not in the crontab(s) read:\n", len(unmatched))
		seen := map[string]int{}
		var order []string
		for _, o := range unmatched {
			k := o.User + "\x00" + o.Command
			if seen[k] == 0 {
				order = append(order, k)
			}
			seen[k]++
		}
		for _, k := range order {
			user, cmd, _ := strings.Cut(k, "\x00")
			fmt.Printf("  %4dx (%s) %s\n", seen[k], user, cmd)
		}
	}

	if *push {
		if code := pushShadow(upf, *jpath, *upTimeout, loaded, lerr, reports); code != 0 {
			return code
		}
	}
	if *record {
		store, err := journal.Open(*jpath)
		if err != nil {
			return errorf("%v", err)
		}
		defer store.Close()
		host := hostname()
		n := 0
		for _, rep := range reports {
			for _, o := range rep.Runs {
				if store.Put(shadow.ToRun(o, rep.Job.ID)) == nil {
					n++
				}
			}
			for _, m := range rep.Missed {
				if store.Put(shadow.MissedRun(rep.Job.ID, host, m, now)) == nil {
					n++
				}
			}
		}
		fmt.Printf("\nrecorded %d run(s) in %s\n", n, *jpath)
	}
	return 0
}

// readCronLogs concatenates the requested logs, or finds the system's: classic log files
// first, then the systemd journal.
func readCronLogs(paths []string, since time.Time) ([]byte, []string, error) {
	var buf bytes.Buffer
	var used []string
	if len(paths) == 0 {
		for _, p := range defaultLogs {
			if _, err := os.Stat(p); err == nil {
				paths = append(paths, p)
			}
		}
	}
	for _, p := range paths {
		var r io.Reader
		if p == "-" {
			r = os.Stdin
		} else {
			f, err := os.Open(p)
			if err != nil {
				return nil, nil, err
			}
			defer f.Close()
			r = f
		}
		if _, err := io.Copy(&buf, r); err != nil {
			return nil, nil, fmt.Errorf("%s: %v", p, err)
		}
		buf.WriteByte('\n')
		used = append(used, p)
	}
	if len(used) > 0 {
		return buf.Bytes(), used, nil
	}
	if _, err := exec.LookPath("journalctl"); err != nil {
		return nil, nil, fmt.Errorf("no cron log found (tried %s and journalctl); pass --log FILE", strings.Join(defaultLogs, ", "))
	}
	out, err := exec.Command("journalctl", "--no-pager", "-q", "-o", "short-iso",
		"-t", "CRON", "-t", "CROND", "-t", "crond", "-t", "cron",
		"--since", "@"+fmt.Sprint(since.Unix())).Output()
	if err != nil {
		return nil, nil, fmt.Errorf("journalctl: %v", err)
	}
	return out, []string{"journalctl"}, nil
}

// pushShadow sends the inventory and the observed runs to tickd. Missed fire times are not
// sent: tickd computes those itself from the inventory, and a "skipped" record would count
// as an answer to the fire time and suppress its missed alert.
func pushShadow(upf *uplinkFlags, jpath string, timeout time.Duration, loaded []loadedJob, lerr error, reports []shadow.JobReport) int {
	cfg, ok, err := upf.config(jpath)
	if err != nil {
		return errorf("%v", err)
	}
	if !ok {
		return errorf("--push needs --server (or %s)", EnvServer)
	}
	logf := func(f string, a ...any) { fmt.Fprintf(os.Stderr, "tick: "+f+"\n", a...) }
	rep, err := newReporter(cfg, 0, logf)
	if err != nil {
		return errorf("%v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	if lerr == nil { // an empty inventory after a read failure would delete every job on tickd
		tz := localZoneName()
		specs := make([]api.JobSpec, 0, len(loaded))
		for _, lj := range loaded {
			specs = append(specs, lj.jobSpec(cfg.Host, tz))
		}
		rep.pushInventory(ctx, specs)
	}
	var runs []api.Run
	for _, rp := range reports {
		for _, o := range rp.Runs {
			runs = append(runs, shadow.ToRun(o, rp.Job.ID))
		}
	}
	sort.SliceStable(runs, func(i, j int) bool { return runs[i].Started.Before(runs[j].Started) })
	for _, r := range runs {
		rep.Record(r)
	}
	rep.flush(ctx)
	fmt.Printf("\npushed inventory and %d observed run(s) to %s as %s\n", len(runs), cfg.URL, cfg.Host)
	return 0
}
