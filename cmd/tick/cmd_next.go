package main

import (
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"strings"
	"time"

	"tick/internal/cronexpr"
	"tick/internal/crontab"
)

func init() {
	register(command{
		name:    "next",
		summary: "show the next fire times of a schedule or of every entry in a crontab",
		run: func(args []string) int {
			return runNext(args, os.Stdout, os.Stderr, time.Now)
		},
	})
}

const nextTimeLayout = "2006-01-02 15:04:05 -07:00 MST Mon"

// runNext implements "tick next [-n N] [--tz Zone] [--from TIME] [--system] <expr | file>".
func runNext(args []string, stdout, stderr io.Writer, now func() time.Time) int {
	fs := flag.NewFlagSet("next", flag.ContinueOnError)
	fs.SetOutput(stderr)
	n := fs.Int("n", 10, "number of fire times (default 10 for an expression, 5 per entry for a file)")
	tz := fs.String("tz", "", "time zone for the schedule (default: local; CRON_TZ in a file wins)")
	from := fs.String("from", "", "start time, RFC 3339 (default: now)")
	system := fs.Bool("system", false, "read the file in system format (user column)")
	fs.Usage = func() {
		fmt.Fprintln(stderr, "usage: tick next [-n N] [--tz Zone] [--from TIME] [--system] <expr | crontab-file>\n\n"+
			"Prints the next fire times of a schedule expression (quote it: tick next '*/5 * * * *')\n"+
			"or of every entry in a crontab file.\n\nflags:")
		fs.PrintDefaults()
	}
	pos, err := coreFlagArgs(fs, args)
	if err != nil {
		return 2
	}
	if len(pos) == 0 {
		fs.Usage()
		return 2
	}
	count := *n
	nSet := false
	fs.Visit(func(f *flag.Flag) { nSet = nSet || f.Name == "n" })
	if count < 1 {
		fmt.Fprintln(stderr, "tick next: -n must be at least 1")
		return 2
	}
	loc := time.Local
	if *tz != "" {
		if loc, err = time.LoadLocation(*tz); err != nil {
			fmt.Fprintf(stderr, "tick next: unknown time zone %q\n", *tz)
			return 2
		}
	}
	start := now()
	if *from != "" {
		if start, err = time.Parse(time.RFC3339, *from); err != nil {
			fmt.Fprintf(stderr, "tick next: --from: %v\n", err)
			return 2
		}
	}

	if len(pos) == 1 {
		if st, err := os.Stat(pos[0]); err == nil && st.Mode().IsRegular() {
			if !nSet {
				count = 5
			}
			return nextFile(pos[0], *system, loc, start, count, stdout, stderr)
		}
	}
	expr := strings.Join(pos, " ")
	s, err := cronexpr.Parse(expr, cronexpr.WithLocation(loc))
	if errors.Is(err, cronexpr.ErrReboot) {
		fmt.Fprintln(stdout, "@reboot: runs once when tick starts; no periodic fire times")
		return 0
	}
	if err != nil {
		if len(pos) == 1 && !strings.ContainsAny(expr, " \t") && !strings.HasPrefix(expr, "@") {
			fmt.Fprintf(stderr, "tick next: %q is neither a readable file nor a schedule\n", expr)
		} else {
			fmt.Fprintf(stderr, "tick next: %v\n", err)
		}
		return 1
	}
	if d, ok := s.(interface{ Describe() string }); ok {
		fmt.Fprintf(stderr, "%s: %s\n", s, d.Describe())
	}
	printTimes(stdout, "", s, start, count)
	return 0
}

func printTimes(w io.Writer, indent string, s cronexpr.Schedule, start time.Time, count int) {
	t := start
	for i := 0; i < count; i++ {
		t = s.Next(t)
		if t.IsZero() {
			if i == 0 {
				fmt.Fprintf(w, "%snever (no matching time within 10 years)\n", indent)
			}
			return
		}
		fmt.Fprintf(w, "%s%s\n", indent, t.Format(nextTimeLayout))
	}
}

func nextFile(path string, system bool, loc *time.Location, start time.Time, count int, stdout, stderr io.Writer) int {
	fh, err := os.Open(path)
	if err != nil {
		fmt.Fprintf(stderr, "tick next: %v\n", err)
		return 1
	}
	defer fh.Close()
	kind := crontab.KindForPath(path)
	if system {
		kind = crontab.System
	}
	f, diags, err := crontab.Parse(fh, path, kind)
	if err != nil {
		fmt.Fprintf(stderr, "tick next: %v\n", err)
		return 1
	}
	exit := 0
	for _, d := range diags {
		if d.Severity == crontab.Error {
			fmt.Fprintf(stderr, "%s:%d: %s: %s\n", path, d.Line, d.Severity, d.Message)
			exit = 1
		}
	}
	for i, e := range f.Entries {
		if i > 0 {
			fmt.Fprintln(stdout)
		}
		head := fmt.Sprintf("%s:%d: %s", path, e.Line, e.Schedule)
		if e.User != "" {
			head += " " + e.User
		}
		head += " " + e.Command
		if name := e.Annotations["name"]; name != "" {
			head += "  [" + name + "]"
		}
		fmt.Fprintln(stdout, head)
		s, err := e.Expr(loc)
		switch {
		case errors.Is(err, cronexpr.ErrReboot):
			fmt.Fprintln(stdout, "  runs once when tick starts")
			continue
		case err != nil:
			fmt.Fprintf(stdout, "  cannot evaluate: %v\n", err)
			exit = 1
			continue
		}
		if d, ok := s.(interface{ Describe() string }); ok {
			fmt.Fprintf(stdout, "  %s\n", d.Describe())
		}
		printTimes(stdout, "  ", s, start, count)
	}
	if len(f.Entries) == 0 {
		fmt.Fprintf(stderr, "%s: no entries\n", path)
	}
	return exit
}
