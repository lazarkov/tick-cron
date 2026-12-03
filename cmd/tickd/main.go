// Command tickd is the Tick control plane: it ingests runs and heartbeats from agents, knows
// every job's expected schedule, alerts on failed, missed and too-long runs, and keeps history
// and an audit log.
//
// Every flag can also be set through the environment variable shown in its usage text.
// Prefer TICKD_ADMIN_TOKEN over -admin-token so the token does not show up in ps.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"tick/controlplane"
	"tick/controlplane/sqlite"
)

type config struct {
	Listen       string
	DB           string
	AdminToken   string
	WebhookURL   string
	SlackURL     string
	SlackChannel string
	AlertDefault string
	EvalInterval time.Duration
	Grace        time.Duration
	DefaultTZ    string
	MaxBodyBytes int64
}

func parseConfig(args []string, getenv func(string) string, stderr io.Writer) (config, error) {
	var c config
	fs := flag.NewFlagSet("tickd", flag.ContinueOnError)
	fs.SetOutput(stderr)
	env := func(name, def string) string {
		if v := getenv(name); v != "" {
			return v
		}
		return def
	}
	envDur := func(name string, def time.Duration) time.Duration {
		if v := getenv(name); v != "" {
			if d, err := time.ParseDuration(v); err == nil {
				return d
			}
		}
		return def
	}
	fs.StringVar(&c.Listen, "listen", env("TICKD_LISTEN", ":8080"), "listen address ($TICKD_LISTEN)")
	fs.StringVar(&c.DB, "db", env("TICKD_DB", "tickd.db"), "SQLite database path ($TICKD_DB)")
	fs.StringVar(&c.AdminToken, "admin-token", env("TICKD_ADMIN_TOKEN", ""), "admin bearer token; empty disables admin endpoints ($TICKD_ADMIN_TOKEN)")
	fs.StringVar(&c.WebhookURL, "webhook-url", env("TICKD_WEBHOOK_URL", ""), "generic JSON webhook for alerts ($TICKD_WEBHOOK_URL)")
	fs.StringVar(&c.SlackURL, "slack-webhook-url", env("TICKD_SLACK_WEBHOOK_URL", ""), "Slack-compatible incoming webhook ($TICKD_SLACK_WEBHOOK_URL)")
	fs.StringVar(&c.SlackChannel, "slack-channel", env("TICKD_SLACK_CHANNEL", ""), "default Slack channel, e.g. #ops ($TICKD_SLACK_CHANNEL)")
	fs.StringVar(&c.AlertDefault, "alert-default", env("TICKD_ALERT_DEFAULT", ""), "routes for jobs without alert=, e.g. \"webhook,slack\"; default: every configured destination ($TICKD_ALERT_DEFAULT)")
	fs.DurationVar(&c.EvalInterval, "eval-interval", envDur("TICKD_EVAL_INTERVAL", 30*time.Second), "how often to check for missed and too-long runs ($TICKD_EVAL_INTERVAL)")
	fs.DurationVar(&c.Grace, "grace", envDur("TICKD_GRACE", controlplane.DefaultGrace), "default missed-run grace period ($TICKD_GRACE)")
	fs.StringVar(&c.DefaultTZ, "default-tz", env("TICKD_DEFAULT_TZ", "UTC"), "IANA zone for jobs that report no timezone ($TICKD_DEFAULT_TZ)")
	fs.Int64Var(&c.MaxBodyBytes, "max-body", controlplane.DefaultMaxBodyBytes, "maximum request body in bytes")
	if err := fs.Parse(args); err != nil {
		return c, err
	}
	if fs.NArg() > 0 {
		return c, fmt.Errorf("unexpected arguments: %v", fs.Args())
	}
	if c.EvalInterval <= 0 || c.Grace <= 0 {
		return c, errors.New("-eval-interval and -grace must be positive")
	}
	if c.AlertDefault == "" {
		var routes []string
		if c.WebhookURL != "" {
			routes = append(routes, "webhook")
		}
		if c.SlackURL != "" {
			routes = append(routes, "slack")
		}
		c.AlertDefault = strings.Join(routes, ",")
	}
	return c, nil
}

// run starts tickd and blocks until ctx is cancelled, then shuts down gracefully.
// onListen, if set, is called with the bound address (used by tests).
func run(ctx context.Context, args []string, getenv func(string) string, stderr io.Writer, onListen func(addr string)) error {
	cfg, err := parseConfig(args, getenv, stderr)
	if err != nil {
		return err
	}
	log := slog.New(slog.NewTextHandler(stderr, nil))

	loc, err := time.LoadLocation(cfg.DefaultTZ)
	if err != nil {
		return fmt.Errorf("-default-tz: %w", err)
	}
	store, err := sqlite.Open(cfg.DB, nil)
	if err != nil {
		return err
	}
	defer store.Close()

	router := &controlplane.Router{Default: cfg.AlertDefault, Logger: log}
	if cfg.WebhookURL != "" {
		router.Webhook = &controlplane.WebhookNotifier{URL: cfg.WebhookURL}
	}
	if cfg.SlackURL != "" {
		router.Slack = &controlplane.SlackNotifier{URL: cfg.SlackURL, Channel: cfg.SlackChannel}
	}
	notifier := controlplane.NewAsyncNotifier(router, 1024, log)

	engine := controlplane.NewEngine(controlplane.EngineConfig{
		Store:     store,
		Scheduler: controlplane.CronScheduler{DefaultLocation: loc},
		Notifier:  notifier,
		Grace:     cfg.Grace,
		Logger:    log,
	})
	if cfg.AdminToken == "" {
		log.Warn("no admin token configured: admin endpoints (queries, host tokens) are disabled")
	}
	srv := &http.Server{
		Handler: controlplane.NewServer(controlplane.ServerConfig{
			Store: store, Engine: engine, AdminToken: cfg.AdminToken, MaxBodyBytes: cfg.MaxBodyBytes, Logger: log,
		}),
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       time.Minute,
		WriteTimeout:      time.Minute,
		IdleTimeout:       2 * time.Minute,
	}
	ln, err := net.Listen("tcp", cfg.Listen)
	if err != nil {
		return err
	}
	log.Info("tickd listening", "addr", ln.Addr().String(), "db", cfg.DB, "alert_default", cfg.AlertDefault)
	if onListen != nil {
		onListen(ln.Addr().String())
	}

	serveErr := make(chan error, 1)
	go func() { serveErr <- srv.Serve(ln) }()

	evalDone := make(chan struct{})
	evalCtx, stopEval := context.WithCancel(context.Background())
	go func() {
		defer close(evalDone)
		evalLoop(evalCtx, engine, cfg.EvalInterval, log)
	}()

	select {
	case <-ctx.Done():
	case err = <-serveErr:
	}
	log.Info("tickd shutting down")
	stopEval()
	<-evalDone
	shutCtx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	if serr := srv.Shutdown(shutCtx); serr != nil {
		log.Error("http shutdown", "err", serr)
	}
	if nerr := notifier.Close(shutCtx); nerr != nil {
		log.Error("pending alert notifications dropped", "err", nerr)
	}
	if errors.Is(err, http.ErrServerClosed) {
		err = nil
	}
	return err
}

// evalLoop drives the engine; it is the only place tickd uses a ticker.
func evalLoop(ctx context.Context, e *controlplane.Engine, every time.Duration, log *slog.Logger) {
	t := time.NewTicker(every)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			if err := e.Evaluate(ctx, e.Now()); err != nil && ctx.Err() == nil {
				log.Error("evaluate", "err", err)
			}
		}
	}
}

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx, os.Args[1:], os.Getenv, os.Stderr, nil); err != nil {
		if errors.Is(err, flag.ErrHelp) {
			os.Exit(0)
		}
		fmt.Fprintln(os.Stderr, "tickd:", err)
		os.Exit(1)
	}
}
