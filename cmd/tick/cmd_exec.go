package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"strings"
	"sync"
	"time"

	"tick/api"
	"tick/internal/assert"
	"tick/internal/executor"
	"tick/internal/journal"
)

func init() {
	register(command{name: "exec", summary: "run one command with retries, timeout, lock and logging (for crond users)", run: cmdExec})
}

func cmdExec(args []string) int {
	fs := flag.NewFlagSet("exec", flag.ContinueOnError)
	job := fs.String("job", "", "job name (required): the key for logs, locks and alerts")
	timeout := fs.Duration("timeout", 0, "kill the process group after this long (0 = no limit)")
	retries := fs.Int("retries", 0, "retry a failed run this many times")
	backoff := fs.Duration("backoff", 10*time.Second, "wait before the first retry; doubles each time")
	lock := fs.Bool("lock", true, "skip the run if the previous run of this job is still going")
	lockDir := fs.String("lock-dir", lockDirDefault(), "directory for lock files")
	jpath := journalFlag(fs)
	cronEnv := fs.Bool("cron-env", false, "run in a fresh cron-like environment instead of the inherited one")
	shell := fs.String("shell", "/bin/sh", "shell that runs the command")
	maxOut := fs.Int("max-output", executor.DefaultMaxOutput, "bytes of stdout/stderr tail kept in the journal")
	quiet := fs.Bool("quiet", false, "do not pass the job's output through (it is still journaled)")
	upf := addUplinkFlags(fs)
	upTimeout := fs.Duration("uplink-timeout", 5*time.Second, "with --server: how long to try delivering each report before spooling it")
	var expects stringList
	fs.Var(&expects, "expect", "output assertion, e.g. --expect file=/backups/*.gz --expect minsize=1MB (repeatable)")
	fs.Usage = func() {
		fmt.Fprintln(os.Stderr, "usage: tick exec --job NAME [flags] -- COMMAND [ARGS...]\n\nIn a crontab:  0 2 * * * tick exec --job nightly-db --retries 2 --timeout 2h -- /usr/local/bin/backup.sh\n\nExit status: the job's, 124 on timeout, 0 when skipped by the lock.")
		fs.PrintDefaults()
	}
	cmdArgs, err := parseFlags(fs, args)
	if err != nil {
		return 2
	}
	if *job == "" || len(cmdArgs) == 0 {
		fs.Usage()
		return 2
	}
	expect := map[string]string{}
	for _, e := range expects {
		k, v, ok := strings.Cut(e, "=")
		if !ok {
			return errorf("--expect %q: want key=value", e)
		}
		if !strings.HasPrefix(k, assert.Prefix) {
			k = assert.Prefix + k
		}
		expect[k] = v
	}
	for _, w := range assert.Validate(expect) {
		fmt.Fprintf(os.Stderr, "tick: warning: %s\n", w)
	}

	spec := executor.Spec{
		JobID:     *job,
		Command:   shellCommand(cmdArgs),
		Shell:     *shell,
		Timeout:   *timeout,
		Retries:   *retries,
		Backoff:   *backoff,
		Lock:      *lock,
		LockDir:   *lockDir,
		MaxOutput: *maxOut,
		Expect:    expect,
	}
	if *cronEnv {
		spec.Env = executor.CronEnv(executor.CurrentAccount(), nil)
	} else {
		spec.Env = executor.EnvMap(os.Environ())
		spec.Dir, _ = os.Getwd()
	}
	if !*quiet {
		spec.Stdout, spec.Stderr = os.Stdout, os.Stderr
	}

	// The journal must never stop the job from running: on error, warn and carry on.
	var store journal.Store
	if s, err := journal.Open(*jpath); err != nil {
		fmt.Fprintf(os.Stderr, "tick: warning: journal unavailable, run not recorded: %v\n", err)
	} else {
		store = s
		defer s.Close()
	}
	put := func(r api.Run) {
		if store != nil {
			if err := store.Put(r); err != nil {
				fmt.Fprintf(os.Stderr, "tick: warning: journal: %v\n", err)
			}
		}
	}

	// Reporting to tickd, like the journal, must never stop or fail the job.
	var rep *reporter
	if cfg, ok, err := upf.config(*jpath); err != nil {
		fmt.Fprintf(os.Stderr, "tick: warning: not reporting to the control plane: %v\n", err)
	} else if ok {
		cfg.Attempts, cfg.BaseBackoff = 2, 500*time.Millisecond
		warnf := func(f string, a ...any) { fmt.Fprintf(os.Stderr, "tick: warning: "+f+"\n", a...) }
		if rep, err = newReporter(cfg, 0, warnf); err != nil {
			warnf("not reporting to the control plane: %v", err)
		}
	}
	var sending sync.WaitGroup
	report := func(r api.Run, now bool) {
		if rep == nil {
			return
		}
		rep.Record(r)
		if now { // deliver "started" right away so tickd can spot a hung run
			sending.Add(1)
			go func() {
				defer sending.Done()
				ctx, cancel := context.WithTimeout(context.Background(), *upTimeout)
				defer cancel()
				rep.flush(ctx)
			}()
		}
	}
	ex := &executor.Local{
		OnStart: func(r api.Run) { put(r); report(r, true) },
		OnAttempt: func(r api.Run) {
			put(r)
			report(r, false)
			fmt.Fprintf(os.Stderr, "tick: %s: %s\n", r.JobID, r.Reason)
		},
	}

	ctx, stop := signalContext()
	defer stop()
	// crond starts jobs at the top of the minute: that minute is the fire time the run answers.
	r := ex.Run(ctx, spec, time.Now().Truncate(time.Minute))
	put(r)
	if rep != nil {
		report(r, false)
		sending.Wait()
		fctx, cancel := context.WithTimeout(context.Background(), *upTimeout)
		rep.flush(fctx)
		cancel()
	}
	return execExitCode(r)
}

func execExitCode(r api.Run) int {
	switch r.Status {
	case api.RunSucceeded:
		return 0
	case api.RunSkipped:
		fmt.Fprintf(os.Stderr, "tick: %s: skipped: %s\n", r.JobID, r.Reason)
		return 0
	case api.RunTimedOut:
		fmt.Fprintf(os.Stderr, "tick: %s: %s\n", r.JobID, r.Reason)
		return 124
	}
	fmt.Fprintf(os.Stderr, "tick: %s: failed: %s\n", r.JobID, r.Reason)
	if r.ExitCode > 0 && r.ExitCode < 256 {
		return r.ExitCode
	}
	return 1
}

// shellCommand turns exec's argument vector into a command line for sh -c. A single argument
// is used as is (it may be a shell snippet, as in a crontab); several are quoted.
func shellCommand(args []string) string {
	if len(args) == 1 {
		return args[0]
	}
	q := make([]string, len(args))
	for i, a := range args {
		q[i] = shellQuote(a)
	}
	return strings.Join(q, " ")
}

func shellQuote(s string) string {
	if s != "" && strings.IndexFunc(s, func(r rune) bool {
		return !(r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || strings.ContainsRune("-_./=:,+@%", r))
	}) < 0 {
		return s
	}
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}
