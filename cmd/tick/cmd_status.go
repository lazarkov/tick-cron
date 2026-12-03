package main

import (
	"flag"
	"fmt"
	"os"
	"sort"
	"time"

	"tick/api"
	"tick/internal/journal"
)

func init() {
	register(command{name: "status", summary: "last and next run of every job", run: cmdStatus})
}

func cmdStatus(args []string) int {
	fs := flag.NewFlagSet("status", flag.ContinueOnError)
	jpath := journalFlag(fs)
	var userFiles, systemFiles stringList
	fs.Var(&userFiles, "crontab", "user crontab file (repeatable; default: system crontabs as root, else crontab -l)")
	fs.Var(&systemFiles, "system", "system crontab file with a user column (repeatable)")
	noCrontab := fs.Bool("journal-only", false, "do not read crontabs; list only jobs in the journal")
	if _, err := parseFlags(fs, args); err != nil {
		return 2
	}
	now := time.Now()

	summaries := map[string]journal.JobSummary{}
	if _, err := os.Stat(*jpath); err == nil {
		store, err := journal.Open(*jpath)
		if err != nil {
			return errorf("%v", err)
		}
		jobs, err := store.Jobs()
		store.Close()
		if err != nil {
			return errorf("%v", err)
		}
		for _, j := range jobs {
			summaries[j.JobID] = j
		}
	}

	var loaded []loadedJob
	if !*noCrontab {
		var warns []string
		var err error
		loaded, warns, err = loadJobs(sourcesFromFlags(userFiles, systemFiles))
		for _, w := range warns {
			fmt.Fprintf(os.Stderr, "tick: %s\n", w)
		}
		if err != nil {
			fmt.Fprintf(os.Stderr, "tick: %v; showing journal only\n", err)
		}
		sortLoaded(loaded)
	}

	fmt.Printf("%-28s %-16s %-22s %-22s %s\n", "JOB", "SCHEDULE", "LAST RUN", "NEXT RUN", "LAST FAILURE")
	shown := map[string]bool{}
	for _, lj := range loaded {
		shown[lj.ID] = true
		next := "-"
		switch {
		case lj.Err != nil:
			next = "error: " + lj.Err.Error()
		case lj.Reboot:
			next = "at boot"
		case lj.Schedule != nil:
			if t := lj.Schedule.Next(now); !t.IsZero() {
				next = t.Local().Format("2006-01-02 15:04:05")
			}
		}
		s := summaries[lj.ID]
		fmt.Printf("%-28s %-16s %-22s %-22s %s\n", lj.ID, lj.Entry.Schedule, lastRun(s.Last), next, lastFailure(s.LastFailure, now))
	}
	for _, id := range sortedSummaryIDs(summaries) {
		if shown[id] {
			continue
		}
		s := summaries[id]
		fmt.Printf("%-28s %-16s %-22s %-22s %s\n", id, "(not in crontab)", lastRun(s.Last), "-", lastFailure(s.LastFailure, now))
	}
	if len(loaded) == 0 && len(summaries) == 0 {
		fmt.Println("no jobs found")
	}
	return 0
}

func lastRun(r api.Run) string {
	if r.ID == "" {
		return "never"
	}
	return fmt.Sprintf("%s %s", r.Started.Local().Format("01-02 15:04"), r.Status)
}

func lastFailure(r api.Run, now time.Time) string {
	if r.ID == "" {
		return "-"
	}
	reason := r.Reason
	if len(reason) > 60 {
		reason = reason[:60] + "…"
	}
	return fmt.Sprintf("%s ago: %s", now.Sub(r.Started).Round(time.Minute), reason)
}

func sortedSummaryIDs(m map[string]journal.JobSummary) []string {
	ids := make([]string, 0, len(m))
	for id := range m {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	return ids
}
