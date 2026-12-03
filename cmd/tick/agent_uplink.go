package main

// Reporting to tickd: flags/env for the control-plane connection and a thin wrapper around
// uplink.Client that maps local job names to control-plane job IDs. With no server
// configured nothing here runs and the agent behaves exactly as without a control plane.

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"tick/api"
	"tick/internal/uplink"
)

// Environment variables for the control-plane connection (flags override them).
const (
	EnvServer    = "TICK_SERVER"     // tickd base URL
	EnvToken     = "TICK_TOKEN"      // per-host bearer token
	EnvTokenFile = "TICK_TOKEN_FILE" // file holding the token (keeps it out of ps and crontabs)
	EnvHost      = "TICK_HOST"       // this host's name as known to tickd (default: hostname)
	EnvSpool     = "TICK_SPOOL"      // spool directory (default: "spool" next to the journal)
)

// uplinkFlags are the control-plane flags shared by run, exec and shadow.
type uplinkFlags struct {
	server, token, tokenFile, host, spool *string
}

func addUplinkFlags(fs *flag.FlagSet) *uplinkFlags {
	return &uplinkFlags{
		server:    fs.String("server", os.Getenv(EnvServer), "tickd URL to report runs to; empty: local only (env "+EnvServer+")"),
		token:     fs.String("token", os.Getenv(EnvToken), "per-host bearer token for --server (env "+EnvToken+"; prefer --token-file)"),
		tokenFile: fs.String("token-file", os.Getenv(EnvTokenFile), "file containing the bearer token (env "+EnvTokenFile+")"),
		host:      fs.String("host", os.Getenv(EnvHost), "host name reported to tickd (env "+EnvHost+"; default: hostname)"),
		spool:     fs.String("spool", os.Getenv(EnvSpool), "spool directory for undelivered reports (env "+EnvSpool+"; default: next to the journal)"),
	}
}

// config returns the uplink configuration, or ok=false when no server is configured.
func (f *uplinkFlags) config(journalPath string) (cfg uplink.Config, ok bool, err error) {
	if strings.TrimSpace(*f.server) == "" {
		return cfg, false, nil
	}
	tok := strings.TrimSpace(*f.token)
	if *f.tokenFile != "" {
		b, err := os.ReadFile(*f.tokenFile)
		if err != nil {
			return cfg, false, fmt.Errorf("--token-file: %v", err)
		}
		tok = strings.TrimSpace(string(b))
	}
	if tok == "" {
		return cfg, false, errors.New("--server needs a token: set --token-file, --token or " + EnvToken)
	}
	host := *f.host
	if host == "" {
		host = hostname()
	}
	spool := *f.spool
	if spool == "" {
		spool = filepath.Join(filepath.Dir(journalPath), "spool")
	}
	return uplink.Config{URL: *f.server, Host: host, Token: tok, SpoolDir: spool}, true, nil
}

// reporter sends runs and inventory to tickd through an uplink.Client.
type reporter struct {
	c     *uplink.Client
	host  string
	every time.Duration // flush interval of the background loop
	logf  func(string, ...any)

	inv  chan []api.JobSpec // latest inventory wins
	wg   sync.WaitGroup
	stop context.CancelFunc
}

func newReporter(cfg uplink.Config, every time.Duration, logf func(string, ...any)) (*reporter, error) {
	c, err := uplink.New(cfg)
	if err != nil {
		return nil, err
	}
	if every <= 0 {
		every = 10 * time.Second
	}
	return &reporter{c: c, host: cfg.Host, every: every, logf: logf, inv: make(chan []api.JobSpec, 1)}, nil
}

// wireID is the control-plane job ID for a local job name: unique across hosts.
func wireID(host, job string) string { return host + ":" + job }

// event turns a locally recorded run into the event tickd receives.
func (r *reporter) event(run api.Run) api.RunEvent {
	run.JobID = wireID(r.host, run.JobID)
	run.Host = r.host
	return api.RunEvent{Run: run}
}

// Record queues a run for delivery. Safe for concurrent use.
func (r *reporter) Record(run api.Run) { r.c.Enqueue(r.event(run)) }

// SetInventory queues an inventory push; a newer inventory replaces one not yet sent.
func (r *reporter) SetInventory(jobs []api.JobSpec) {
	for {
		select {
		case r.inv <- jobs:
			return
		default:
		}
		select {
		case <-r.inv: // drop the stale one
		default:
		}
	}
}

// Start runs the delivery loop and the inventory pusher until Stop.
func (r *reporter) Start() {
	ctx, cancel := context.WithCancel(context.Background())
	r.stop = cancel
	r.wg.Add(2)
	go func() {
		defer r.wg.Done()
		r.c.Run(ctx, r.every)
	}()
	go func() {
		defer r.wg.Done()
		for {
			select {
			case <-ctx.Done():
				return
			case jobs := <-r.inv:
				r.pushInventory(ctx, jobs)
			}
		}
	}()
}

func (r *reporter) pushInventory(ctx context.Context, jobs []api.JobSpec) {
	err := r.c.PushInventory(ctx, jobs)
	switch {
	case err == nil:
		r.logf("uplink: pushed inventory of %d job(s)", len(jobs))
	case errors.Is(err, uplink.ErrSpooled):
		if ctx.Err() == nil {
			r.logf("uplink: control plane unreachable; inventory spooled: %v", err)
		}
	default:
		r.logf("uplink: inventory rejected: %v", err)
	}
}

// Stop ends the background loops, then pushes a still-queued inventory and flushes buffered
// runs within timeout. Whatever cannot be delivered stays in the spool for the next start.
func (r *reporter) Stop(timeout time.Duration) {
	if r.stop != nil {
		r.stop()
		r.wg.Wait()
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	select {
	case jobs := <-r.inv:
		r.pushInventory(ctx, jobs)
	default:
	}
	r.flush(ctx)
}

// flush delivers buffered and spooled runs now, logging (never failing) on problems.
func (r *reporter) flush(ctx context.Context) {
	if err := r.c.Flush(ctx); err != nil {
		if n, perr := r.c.Pending(); perr == nil && n > 0 {
			r.logf("uplink: %d run event(s) spooled for later delivery: %v", n, err)
		} else {
			r.logf("uplink: %v", err)
		}
	}
}

// ---- time zones ----

// localZoneName is the host's IANA zone name, sent with every job that sets no CRON_TZ, so the
// control plane evaluates schedules in the zone the agent runs them in. A var for tests.
var localZoneName = func() string { return detectZone(os.Getenv, os.Readlink, os.ReadFile, time.Local) }

// detectZone finds the IANA name of the local zone: $TZ, the /etc/localtime symlink,
// /etc/timezone, or "UTC" when the local zone is UTC. It returns "" if none is known.
func detectZone(getenv func(string) string, readlink func(string) (string, error), readFile func(string) ([]byte, error), local *time.Location) string {
	valid := func(name string) string {
		name = strings.TrimSpace(strings.TrimPrefix(name, ":"))
		if name == "" || name == "Local" || filepath.IsAbs(name) {
			return ""
		}
		if _, err := time.LoadLocation(name); err != nil {
			return ""
		}
		return name
	}
	if n := valid(getenv("TZ")); n != "" {
		return n
	}
	if target, err := readlink("/etc/localtime"); err == nil {
		if i := strings.LastIndex(target, "zoneinfo/"); i >= 0 {
			if n := valid(target[i+len("zoneinfo/"):]); n != "" {
				return n
			}
		}
	}
	if b, err := readFile("/etc/timezone"); err == nil {
		if n := valid(string(b)); n != "" {
			return n
		}
	}
	if local != nil {
		if name, off := time.Now().In(local).Zone(); off == 0 && (name == "UTC" || local == time.UTC) {
			return "UTC"
		}
	}
	return ""
}
