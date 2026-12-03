package main

// This file holds "tick run" (the daemon) and the helpers the agent commands share:
// journal location, crontab discovery and loading, entry → job conversion, flag parsing.

import (
	"bytes"
	"context"
	"crypto/sha1"
	"errors"
	"flag"
	"fmt"
	"log"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"syscall"
	"time"

	"tick/api"
	"tick/internal/assert"
	"tick/internal/cronexpr"
	"tick/internal/crontab"
	"tick/internal/executor"
	"tick/internal/journal"
	"tick/internal/scheduler"
)

func init() {
	register(command{name: "run", summary: "run crontabs as the cron daemon (replace mode)", run: cmdRun})
}

// ---- shared helpers ----

// parseFlags parses flags that may appear before or after positional arguments
// ("tick logs backup --failed"). Everything after "--" is positional.
func parseFlags(fs *flag.FlagSet, args []string) ([]string, error) {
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
		args = fs.Args()
		if len(args) == 0 {
			return append(pos, tail...), nil
		}
		pos = append(pos, args[0])
		args = args[1:]
	}
}

// stringList is a repeatable string flag.
type stringList []string

func (s *stringList) String() string     { return strings.Join(*s, ",") }
func (s *stringList) Set(v string) error { *s = append(*s, v); return nil }

func journalFlag(fs *flag.FlagSet) *string {
	return fs.String("journal", journal.DefaultPath(), "journal database (env "+journal.EnvPath+")")
}

func lockDirDefault() string { return filepath.Join(filepath.Dir(journal.DefaultPath()), "locks") }

func hostname() string {
	h, _ := os.Hostname()
	return h
}

func errorf(format string, args ...any) int {
	fmt.Fprintf(os.Stderr, "tick: "+format+"\n", args...)
	return 1
}

// parseSince accepts a duration back from now ("24h", "7d") or a date/time.
func parseSince(s string, now time.Time) (time.Time, error) {
	if s == "" {
		return time.Time{}, nil
	}
	if d, err := assert.ParseDuration(s); err == nil {
		return now.Add(-d), nil
	}
	for _, layout := range []string{time.RFC3339, "2006-01-02T15:04", "2006-01-02 15:04", "2006-01-02"} {
		if t, err := time.ParseInLocation(layout, s, time.Local); err == nil {
			return t, nil
		}
	}
	return time.Time{}, fmt.Errorf("bad --since %q: use a duration (24h, 7d) or a date (2026-12-01)", s)
}

// source is one crontab file to load.
type source struct {
	path  string // file path, or "crontab -l"
	kind  crontab.Kind
	owner string // user crontab owner; "" for system crontabs (user column) or the current user
}

// defaultSources mirrors cron: as root, the system crontabs and every user's spool file;
// otherwise the current user's crontab (via crontab -l).
func defaultSources() []source {
	if os.Geteuid() != 0 {
		return []source{{path: "crontab -l", kind: crontab.User}}
	}
	srcs := []source{}
	if _, err := os.Stat("/etc/crontab"); err == nil {
		srcs = append(srcs, source{path: "/etc/crontab", kind: crontab.System})
	}
	srcs = append(srcs, dirSources("/etc/cron.d", crontab.System)...)
	for _, spool := range []string{"/var/spool/cron/crontabs", "/var/spool/cron"} { // Debian, RHEL
		srcs = append(srcs, dirSources(spool, crontab.User)...)
	}
	return srcs
}

// dirSources lists crontab files in dir the way cron does: skipping dotfiles, editor backups
// and package-manager leftovers.
func dirSources(dir string, kind crontab.Kind) []source {
	ents, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}
	var out []source
	for _, e := range ents {
		n := e.Name()
		if !e.Type().IsRegular() || strings.HasPrefix(n, ".") || strings.HasSuffix(n, "~") ||
			strings.Contains(n, ".dpkg-") || strings.HasSuffix(n, ".rpmsave") || strings.HasSuffix(n, ".rpmnew") {
			continue
		}
		s := source{path: filepath.Join(dir, n), kind: kind}
		if kind == crontab.User {
			s.owner = n
		}
		out = append(out, s)
	}
	return out
}

func sourcesFromFlags(user, system []string) []source {
	if len(user) == 0 && len(system) == 0 {
		return defaultSources()
	}
	var out []source
	for _, p := range user {
		out = append(out, source{path: p, kind: crontab.User})
	}
	for _, p := range system {
		out = append(out, source{path: p, kind: crontab.System})
	}
	return out
}

func (s source) read() ([]byte, error) {
	if s.path == "crontab -l" {
		out, err := exec.Command("crontab", "-l").Output()
		if err != nil {
			var ee *exec.ExitError
			if errors.As(err, &ee) && bytes.Contains(ee.Stderr, []byte("no crontab")) {
				return nil, nil
			}
			return nil, fmt.Errorf("crontab -l: %v", err)
		}
		return out, nil
	}
	return os.ReadFile(s.path)
}

// fingerprint changes when any source's content changes (for reload).
func fingerprint(srcs []source) string {
	h := sha1.New()
	for _, s := range srcs {
		b, _ := s.read()
		fmt.Fprintf(h, "%s\x00%d\x00", s.path, len(b))
		h.Write(b)
	}
	return fmt.Sprintf("%x", h.Sum(nil))
}

// loadedJob is one crontab entry with everything derived from it.
type loadedJob struct {
	ID       string
	Source   string // path:line
	Owner    string // account the job runs as
	Entry    crontab.Entry
	Opts     scheduler.Options
	Schedule cronexpr.Schedule // nil for @reboot or on error
	Reboot   bool
	Err      error // schedule could not be parsed
}

// loadJobs parses every source. Problems are returned as warnings so one broken file never
// stops the others; err is set only if nothing at all could be read.
func loadJobs(srcs []source) ([]loadedJob, []string, error) {
	var jobs []loadedJob
	var warns []string
	cur := executor.CurrentAccount().Name
	read := 0
	for _, src := range srcs {
		data, err := src.read()
		if err != nil {
			warns = append(warns, fmt.Sprintf("%s: %v", src.path, err))
			continue
		}
		f, diags, err := crontab.Parse(bytes.NewReader(data), src.path, src.kind)
		if err != nil || f == nil {
			warns = append(warns, fmt.Sprintf("%s: %v", src.path, err))
			continue
		}
		read++
		for _, d := range diags {
			sev := "warning"
			if d.Severity == crontab.Error {
				sev = "error"
			}
			warns = append(warns, fmt.Sprintf("%s:%d: %s: %s", src.path, d.Line, sev, d.Message))
		}
		for _, e := range f.Entries {
			owner := src.owner
			if src.kind == crontab.System {
				owner = e.User
			}
			if owner == "" {
				owner = cur
			}
			opts, ow := scheduler.ParseOptions(e.Annotations)
			for _, w := range ow {
				warns = append(warns, fmt.Sprintf("%s:%d: %s", src.path, e.Line, w))
			}
			lj := loadedJob{Source: fmt.Sprintf("%s:%d", src.path, e.Line), Owner: owner, Entry: e, Opts: opts}
			lj.ID = opts.Name
			if lj.ID == "" {
				lj.ID = scheduler.DeriveName(owner, e.Schedule, e.Command)
			}
			if strings.EqualFold(strings.TrimSpace(e.Schedule), "@reboot") {
				lj.Reboot = true
			} else {
				var copts []cronexpr.Option
				if e.Timezone != "" {
					loc, err := time.LoadLocation(e.Timezone)
					if err != nil {
						lj.Err = fmt.Errorf("CRON_TZ=%s: %v", e.Timezone, err)
					} else {
						copts = append(copts, cronexpr.WithLocation(loc))
					}
				}
				if lj.Err == nil {
					lj.Schedule, lj.Err = cronexpr.Parse(e.Schedule, copts...)
				}
				if errors.Is(lj.Err, cronexpr.ErrReboot) {
					lj.Reboot, lj.Err = true, nil
				}
			}
			jobs = append(jobs, lj)
		}
	}
	// Disambiguate duplicate IDs (two entries named alike) with the source line.
	seen := map[string]int{}
	for i := range jobs {
		seen[jobs[i].ID]++
	}
	for i := range jobs {
		if seen[jobs[i].ID] > 1 {
			warns = append(warns, fmt.Sprintf("%s: job name %q is used more than once; using %q", jobs[i].Source, jobs[i].ID, jobs[i].ID+"@"+filepath.Base(jobs[i].Source)))
			jobs[i].ID += "@" + filepath.Base(jobs[i].Source)
		}
	}
	if read == 0 && len(srcs) > 0 {
		return jobs, warns, errors.New("no crontab could be read")
	}
	return jobs, warns, nil
}

// spec builds the executor spec for a loaded job.
func (lj loadedJob) spec(lockDir string) executor.Spec {
	acct := executor.Account{Name: lj.Owner}
	if a, err := executor.LookupAccount(lj.Owner); err == nil {
		acct = a
	}
	s := executor.Spec{
		JobID:   lj.ID,
		Command: lj.Entry.Command,
		Stdin:   lj.Entry.Stdin,
		Env:     executor.CronEnv(acct, lj.Entry.Env),
		LockDir: lockDir,
		User:    lj.Owner,
	}
	return lj.Opts.Apply(s)
}

// jobSpec is the control-plane view of a loaded job. localTZ is the host's IANA zone, used when
// the entry has no CRON_TZ/TZ, so tickd never has to guess the zone.
func (lj loadedJob) jobSpec(host, localTZ string) api.JobSpec {
	tz := lj.Entry.Timezone
	if tz == "" {
		tz = localTZ
	}
	return api.JobSpec{
		ID: wireID(host, lj.ID), Host: host, Name: lj.ID, Schedule: lj.Entry.Schedule, Timezone: tz,
		Command: lj.Entry.Command, User: lj.Owner, Source: lj.Source, Annotations: lj.Entry.Annotations,
	}
}

func schedulerJobs(loaded []loadedJob, lockDir string, logf func(string, ...any)) []scheduler.Job {
	var out []scheduler.Job
	for _, lj := range loaded {
		if lj.Err != nil {
			logf("%s: %s: not scheduled: %v", lj.Source, lj.ID, lj.Err)
			continue
		}
		j := scheduler.Job{ID: lj.ID, Reboot: lj.Reboot, CatchUp: lj.Opts.CatchUp, Spec: lj.spec(lockDir)}
		if lj.Schedule != nil {
			j.Schedule = lj.Schedule
		}
		out = append(out, j)
	}
	return out
}

// lastScheduled returns the latest scheduled time the journal has for a job.
func lastScheduled(store journal.Store) func(string) time.Time {
	return func(id string) time.Time {
		runs, err := store.Runs(journal.Query{JobID: id, Limit: 5})
		if err != nil {
			return time.Time{}
		}
		var t time.Time
		for _, r := range runs {
			if r.Status != api.RunObserved && r.Scheduled.After(t) {
				t = r.Scheduled
			}
		}
		return t
	}
}

// ---- tick run ----

func cmdRun(args []string) int {
	fs := flag.NewFlagSet("run", flag.ContinueOnError)
	jpath := journalFlag(fs)
	var userFiles, systemFiles stringList
	fs.Var(&userFiles, "crontab", "user crontab file to run (repeatable; default: system crontabs as root, else crontab -l)")
	fs.Var(&systemFiles, "system", "system crontab file with a user column (repeatable)")
	lockDir := fs.String("lock-dir", lockDirDefault(), "directory for overlap lock files")
	reloadEvery := fs.Duration("reload", time.Minute, "how often to check crontabs for changes")
	keepAge := fs.Duration("keep", journal.DefaultRetention.MaxAge, "journal retention: max age of runs")
	keepRuns := fs.Int("keep-runs", journal.DefaultRetention.MaxPerJob, "journal retention: max runs per job")
	flushEvery := fs.Duration("flush", 10*time.Second, "with --server: how often to send buffered runs")
	upf := addUplinkFlags(fs)
	fs.Usage = func() {
		fmt.Fprintln(os.Stderr, "usage: tick run [--crontab FILE]... [--system FILE]... [--journal PATH] [--server URL --token-file FILE]\n\nRuns the crontabs like crond does, adding retries, timeouts, locks, logs and assertions.\nStop crond first (replace mode), or every job runs twice.")
		fs.PrintDefaults()
	}
	if _, err := parseFlags(fs, args); err != nil {
		return 2
	}
	logger := log.New(os.Stderr, "tick: ", log.LstdFlags)
	d := &daemon{
		srcs:        sourcesFromFlags(userFiles, systemFiles),
		journalPath: *jpath,
		lockDir:     *lockDir,
		reloadEvery: *reloadEvery,
		retention:   journal.Retention{MaxAge: *keepAge, MaxPerJob: *keepRuns},
		host:        hostname(),
		logf:        logger.Printf,
		procs:       listProcesses,
	}
	ucfg, ok, err := upf.config(*jpath)
	if err != nil {
		return errorf("%v", err)
	}
	if ok {
		if d.up, err = newReporter(ucfg, *flushEvery, logger.Printf); err != nil {
			return errorf("%v", err)
		}
	}
	ctx, stop := signalContext()
	defer stop()
	hup := make(chan os.Signal, 1)
	signal.Notify(hup, syscall.SIGHUP)
	defer signal.Stop(hup)
	d.hup = hup
	if err := d.run(ctx); err != nil {
		return errorf("%v", err)
	}
	return 0
}

// daemon is "tick run" with its dependencies injectable for tests.
type daemon struct {
	srcs        []source
	journalPath string
	lockDir     string
	reloadEvery time.Duration
	retention   journal.Retention
	host        string
	logf        func(string, ...any)

	clock         scheduler.Clock           // nil: wall clock
	up            *reporter                 // nil: no control plane
	procs         func() ([]process, error) // for the crond check; nil: skip
	hup           <-chan os.Signal          // reload now
	shutdownGrace time.Duration             // see scheduler.Scheduler.ShutdownGrace
	uplinkTimeout time.Duration             // final flush budget on stop (default 10s)

	started chan *scheduler.Scheduler // tests: receives the scheduler once it runs
}

func (d *daemon) now() time.Time {
	if d.clock != nil {
		return d.clock.Now()
	}
	return time.Now()
}

// inventory is the job list pushed to the control plane.
func (d *daemon) inventory(loaded []loadedJob) []api.JobSpec {
	tz := localZoneName()
	out := make([]api.JobSpec, 0, len(loaded))
	for _, lj := range loaded {
		out = append(out, lj.jobSpec(d.up.host, tz))
	}
	return out
}

// run schedules the crontabs until ctx ends.
func (d *daemon) run(ctx context.Context) error {
	logf := d.logf
	warnIfCronRunning(d.procs, logf)

	store, err := journal.Open(d.journalPath)
	if err != nil {
		return err
	}
	defer store.Close()
	if n, err := store.Prune(d.now(), d.retention); err != nil {
		logf("journal prune: %v", err)
	} else if n > 0 {
		logf("journal: pruned %d old run(s)", n)
	}

	if d.up != nil {
		d.up.Start()
		timeout := d.uplinkTimeout
		if timeout <= 0 {
			timeout = 10 * time.Second
		}
		defer d.up.Stop(timeout)
	}
	load := func() []scheduler.Job {
		loaded, warns, err := loadJobs(d.srcs)
		for _, w := range warns {
			logf("%s", w)
		}
		if err != nil {
			logf("%v", err)
		}
		if d.up != nil && err == nil {
			d.up.SetInventory(d.inventory(loaded))
		}
		return schedulerJobs(loaded, d.lockDir, logf)
	}
	jobs := load()
	server := ""
	if d.up != nil {
		server = "; reporting to the control plane as " + d.up.host
	}
	logf("scheduling %d job(s) from %d crontab(s); journal %s%s", len(jobs), len(d.srcs), d.journalPath, server)

	record := func(r api.Run) {
		if err := store.Put(r); err != nil {
			logf("journal: %v", err)
		}
		if d.up != nil {
			d.up.Record(r)
		}
		if r.Status != api.RunStarted && r.Status != api.RunSucceeded {
			logf("%s: %s: %s", r.JobID, r.Status, r.Reason)
		}
	}
	ex := &executor.Local{Host: d.host, OnAttempt: record, OnStart: record}
	if d.clock != nil {
		ex.Now = d.clock.Now
	}
	s := &scheduler.Scheduler{
		Jobs:          jobs,
		Exec:          ex,
		Clock:         d.clock,
		Record:        record,
		History:       lastScheduled(store),
		RunReboot:     scheduler.RebootOnce(filepath.Join(filepath.Dir(d.journalPath), "reboot.id"), scheduler.LinuxBootID),
		Host:          d.host,
		Logf:          logf,
		ShutdownGrace: d.shutdownGrace,
	}

	reloadEvery := d.reloadEvery
	if reloadEvery <= 0 {
		reloadEvery = time.Minute
	}
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		fp := fingerprint(d.srcs)
		t := time.NewTicker(reloadEvery)
		defer t.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-d.hup:
			case <-t.C:
				nfp := fingerprint(d.srcs)
				if nfp == fp {
					continue
				}
				fp = nfp
			}
			logf("crontab changed; reloading")
			if err := s.Reload(ctx, load()); err != nil {
				return
			}
			if n, err := store.Prune(d.now(), d.retention); err == nil && n > 0 {
				logf("journal: pruned %d old run(s)", n)
			}
		}
	}()
	if d.started != nil {
		d.started <- s
	}
	s.Run(ctx)
	wg.Wait()
	logf("stopped")
	return nil
}

// sortLoaded orders loaded jobs by ID.
func sortLoaded(jobs []loadedJob) {
	sort.SliceStable(jobs, func(i, j int) bool { return jobs[i].ID < jobs[j].ID })
}
