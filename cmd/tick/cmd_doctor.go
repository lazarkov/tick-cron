package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"strings"
	"time"

	"tick/internal/doctor"
	"tick/internal/executor"
)

func init() {
	register(command{name: "doctor", summary: "diagnose \"works in my shell, not in cron\" for a command or job", run: cmdDoctor})
}

func cmdDoctor(args []string) int {
	fs := flag.NewFlagSet("doctor", flag.ContinueOnError)
	job := fs.String("job", "", "diagnose this crontab job (by name) instead of a command")
	var userFiles, systemFiles stringList
	fs.Var(&userFiles, "crontab", "user crontab file to find --job in (repeatable; default: crontab -l, or system crontabs as root)")
	fs.Var(&systemFiles, "system", "system crontab file (repeatable)")
	static := fs.Bool("static", false, "analyze only; do not run the command")
	timeout := fs.Duration("timeout", time.Minute, "time limit for each run")
	current := fs.Bool("current-env", false, "compare against this process's environment instead of a fresh login shell")
	fs.Usage = func() {
		fmt.Fprintln(os.Stderr, "usage: tick doctor [flags] COMMAND...      e.g. tick doctor 'python3 /opt/report.py'\n       tick doctor [flags] --job NAME\n\nRuns the command twice, in a cron-like environment and in your login shell's, and explains\nthe differences. Use --static to skip running it (the command runs for real otherwise).")
		fs.PrintDefaults()
	}
	pos, err := parseFlags(fs, args)
	if err != nil {
		return 2
	}
	// "tick doctor NAME" with a single word that names a job also works.
	if *job == "" && len(pos) == 0 {
		fs.Usage()
		return 2
	}

	acct := executor.CurrentAccount()
	opts := doctor.Options{Execute: !*static, Timeout: *timeout}
	var entryEnv map[string]string
	if *job != "" || len(pos) == 1 && !strings.ContainsAny(pos[0], " /") {
		name := *job
		if name == "" {
			name = pos[0]
		}
		loaded, warns, lerr := loadJobs(sourcesFromFlags(userFiles, systemFiles))
		var found *loadedJob
		for i := range loaded {
			if loaded[i].ID == name {
				found = &loaded[i]
			}
		}
		switch {
		case found != nil:
			opts.Command, opts.Stdin, opts.Raw = found.Entry.Command, found.Entry.Stdin, false
			entryEnv = found.Entry.Env
			if a, err := executor.LookupAccount(found.Owner); err == nil {
				acct = a
			}
			fmt.Printf("job %s (%s): %s\n", found.ID, found.Source, found.Entry.Raw)
		case *job != "":
			for _, w := range warns {
				fmt.Fprintf(os.Stderr, "tick: %s\n", w)
			}
			if lerr != nil {
				return errorf("job %q: %v", name, lerr)
			}
			return errorf("no job named %q in the crontab(s)", name)
		}
	}
	if opts.Command == "" {
		opts.Command, opts.Raw = shellCommand(pos), true
	}

	cronVars := executor.CronEnv(acct, entryEnv)
	opts.Cron = doctor.Env{Name: "cron", Vars: cronVars, Shell: cronVars["SHELL"], Dir: cronVars["HOME"]}

	shellVars := executor.EnvMap(os.Environ())
	if !*current {
		if env, err := doctor.LoginShellEnv(context.Background(), os.Getenv("SHELL")); err == nil {
			shellVars = env
		} else {
			fmt.Fprintf(os.Stderr, "tick: %v; comparing against the current environment\n", err)
		}
	}
	cwd, _ := os.Getwd()
	opts.Shell = doctor.Env{Name: "shell", Vars: shellVars, Shell: shellVars["SHELL"], Dir: cwd}

	if opts.Execute {
		fmt.Fprintln(os.Stderr, "tick: running the command in both environments (use --static to skip)…")
	}
	r := doctor.Diagnose(context.Background(), opts)
	r.Write(os.Stdout)
	if r.Problems() > 0 {
		return 1
	}
	return 0
}
