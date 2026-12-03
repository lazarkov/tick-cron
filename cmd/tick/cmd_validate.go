package main

import (
	"flag"
	"fmt"
	"io"
	"os"

	"tick/internal/crontab"
)

func init() {
	register(command{
		name:    "validate",
		summary: "check crontab files and print errors and warnings",
		run: func(args []string) int {
			return runValidate(args, os.Stdin, os.Stdout, os.Stderr)
		},
	})
}

// runValidate implements "tick validate [--system|--user] [-q] [file…]". It prints one
// "file:line: warning|error: message" line per diagnostic on stdout and a per-file
// summary on stderr. It returns 1 if any file has an error or cannot be read, 2 on
// usage errors, else 0.
func runValidate(args []string, stdin io.Reader, stdout, stderr io.Writer) int {
	fs := flag.NewFlagSet("validate", flag.ContinueOnError)
	fs.SetOutput(stderr)
	system := fs.Bool("system", false, "system crontab format (user column after the schedule)")
	user := fs.Bool("user", false, "user crontab format, even for /etc/crontab and /etc/cron.d/* paths")
	quiet := fs.Bool("q", false, "no per-file summary")
	fs.Usage = func() {
		fmt.Fprintln(stderr, "usage: tick validate [--system|--user] [-q] [file…]\n\n"+
			"Parses crontab files (\"-\" or no file: stdin) and prints file:line: severity: message.\n"+
			"/etc/crontab and /etc/cron.d/* are read in system format automatically. Exits 1 on any error.\n\nflags:")
		fs.PrintDefaults()
	}
	files, err := coreFlagArgs(fs, args)
	if err != nil {
		return 2
	}
	if *system && *user {
		fmt.Fprintln(stderr, "tick validate: --system and --user are mutually exclusive")
		return 2
	}
	if len(files) == 0 {
		files = []string{"-"}
	}
	exit := 0
	for _, path := range files {
		kind := crontab.KindForPath(path)
		switch {
		case *system:
			kind = crontab.System
		case *user:
			kind = crontab.User
		}
		name, r := path, io.Reader(nil)
		if path == "-" {
			name, r = "<stdin>", stdin
		} else {
			fh, err := os.Open(path)
			if err != nil {
				fmt.Fprintf(stderr, "tick validate: %v\n", err)
				exit = 1
				continue
			}
			defer fh.Close()
			r = fh
		}
		f, diags, err := crontab.Parse(r, name, kind)
		nerr, nwarn := 0, 0
		for _, d := range diags {
			fmt.Fprintf(stdout, "%s:%d: %s: %s\n", name, d.Line, d.Severity, d.Message)
			if d.Severity == crontab.Error {
				nerr++
			} else {
				nwarn++
			}
		}
		if err != nil {
			fmt.Fprintf(stderr, "tick validate: %s: %v\n", name, err)
			exit = 1
		}
		if nerr > 0 {
			exit = 1
		}
		if !*quiet {
			fmt.Fprintf(stderr, "%s: %s crontab, %s, %s, %s\n", name, kind,
				plural(len(f.Entries), "entry", "entries"), plural(nerr, "error", "errors"), plural(nwarn, "warning", "warnings"))
		}
	}
	return exit
}

func plural(n int, one, many string) string {
	if n == 1 {
		return "1 " + one
	}
	return fmt.Sprintf("%d %s", n, many)
}

// coreFlagArgs parses fs from args, allowing flags after positional arguments
// ("tick validate file --system"). Everything after "--" is positional.
func coreFlagArgs(fs *flag.FlagSet, args []string) ([]string, error) {
	var tail []string
	for i, a := range args {
		if a == "--" {
			args, tail = args[:i], args[i+1:]
			break
		}
	}
	var pos []string
	for {
		if err := fs.Parse(args); err != nil {
			return nil, err
		}
		if fs.NArg() == 0 {
			return append(pos, tail...), nil
		}
		// Parse stopped at a positional argument (or a lone "-"): keep it, continue after it.
		pos = append(pos, fs.Arg(0))
		args = fs.Args()[1:]
	}
}
