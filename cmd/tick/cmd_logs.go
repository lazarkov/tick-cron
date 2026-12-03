package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"
	"time"

	"tick/api"
	"tick/internal/journal"
)

func init() {
	register(command{name: "logs", summary: "show recorded runs from the local journal", run: cmdLogs})
}

func cmdLogs(args []string) int {
	fs := flag.NewFlagSet("logs", flag.ContinueOnError)
	jpath := journalFlag(fs)
	failed := fs.Bool("failed", false, "only failed and timed-out runs")
	since := fs.String("since", "", "only runs started after this: a duration (24h, 7d) or a date (2026-12-01)")
	limit := fs.Int("limit", 20, "maximum runs to show (0 = all)")
	asJSON := fs.Bool("json", false, "print runs as JSON lines")
	output := fs.Bool("output", false, "include captured stdout/stderr")
	fs.Usage = func() {
		fmt.Fprintln(os.Stderr, "usage: tick logs [job] [--failed] [--since 24h] [--limit N] [--output] [--json]")
		fs.PrintDefaults()
	}
	pos, err := parseFlags(fs, args)
	if err != nil {
		return 2
	}
	if len(pos) > 1 {
		fs.Usage()
		return 2
	}
	q := journal.Query{OnlyFailed: *failed, Limit: *limit}
	if len(pos) == 1 {
		q.JobID = pos[0]
	}
	if q.Since, err = parseSince(*since, time.Now()); err != nil {
		return errorf("%v", err)
	}
	if _, err := os.Stat(*jpath); err != nil {
		return errorf("no journal at %s yet (runs are recorded by tick exec and tick run)", *jpath)
	}
	store, err := journal.Open(*jpath)
	if err != nil {
		return errorf("%v", err)
	}
	defer store.Close()
	runs, err := store.Runs(q)
	if err != nil {
		return errorf("%v", err)
	}
	if *asJSON {
		enc := json.NewEncoder(os.Stdout)
		for _, r := range runs {
			enc.Encode(r)
		}
		return 0
	}
	if len(runs) == 0 {
		fmt.Println("no runs match")
		return 0
	}
	// Oldest first reads naturally in a terminal; the query returned newest first.
	for i := len(runs) - 1; i >= 0; i-- {
		writeRun(os.Stdout, runs[i], *output)
	}
	return 0
}

func writeRun(w io.Writer, r api.Run, output bool) {
	dur := "-"
	if !r.Finished.IsZero() && !r.Started.IsZero() {
		dur = r.Finished.Sub(r.Started).Round(time.Millisecond).String()
	}
	att := ""
	if r.Attempt > 1 {
		att = fmt.Sprintf(" attempt %d", r.Attempt)
	}
	fmt.Fprintf(w, "%s  %-24s %-10s exit %-4d %8s%s\n", r.Started.Local().Format("2006-01-02 15:04:05"), r.JobID, r.Status, r.ExitCode, dur, att)
	if r.Reason != "" {
		fmt.Fprintf(w, "    %s\n", r.Reason)
	}
	for _, a := range r.Assertions {
		mark := "ok  "
		if !a.OK {
			mark = "FAIL"
		}
		fmt.Fprintf(w, "    %s %s: %s\n", mark, a.Key, a.Detail)
	}
	if output {
		for _, s := range []struct{ name, text string }{{"stdout", r.StdoutTail}, {"stderr", r.StderrTail}} {
			if s.text == "" {
				continue
			}
			fmt.Fprintf(w, "    --- %s\n", s.name)
			for _, line := range strings.Split(strings.TrimRight(s.text, "\n"), "\n") {
				fmt.Fprintf(w, "    %s\n", line)
			}
		}
	}
}
