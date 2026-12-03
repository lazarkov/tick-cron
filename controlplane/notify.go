package controlplane

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math/rand/v2"
	"net/http"
	"strings"
	"sync"
	"time"

	"tick/api"
)

// Event says whether a notification opens or resolves an alert.
type Event string

// Notification events.
const (
	EventOpened   Event = "opened"
	EventResolved Event = "resolved"
)

// Notification is one alert state change to deliver.
type Notification struct {
	Event Event       `json:"event"`
	Alert api.Alert   `json:"alert"`
	Job   api.JobSpec `json:"job"`
}

// Text renders a one-line human summary.
func (n Notification) Text() string {
	name := n.Job.Name
	if name == "" {
		name = n.Job.ID
	}
	where := ""
	if n.Job.Host != "" {
		where = " on " + n.Job.Host
	}
	if n.Event == EventResolved {
		return fmt.Sprintf("RESOLVED [%s] %s%s", n.Alert.Kind, name, where)
	}
	return fmt.Sprintf("ALERT [%s] %s%s: %s", n.Alert.Kind, name, where, n.Alert.Message)
}

// Notifier delivers alert notifications.
type Notifier interface {
	Notify(ctx context.Context, n Notification) error
}

// NopNotifier drops notifications.
type NopNotifier struct{}

// Notify implements Notifier.
func (NopNotifier) Notify(context.Context, Notification) error { return nil }

// Retry is an exponential backoff policy with full jitter.
type Retry struct {
	Attempts int           // total attempts (default 5)
	Base     time.Duration // first backoff ceiling (default 500ms)
	Max      time.Duration // backoff ceiling (default 30s)
	// Sleep waits d or until ctx is done (default: timer). Tests inject a recorder.
	Sleep func(ctx context.Context, d time.Duration) error
	// Rand returns a float in [0,1) for jitter (default math/rand/v2).
	Rand func() float64
}

// permanentError marks an error that must not be retried.
type permanentError struct{ err error }

func (p permanentError) Error() string { return p.err.Error() }
func (p permanentError) Unwrap() error { return p.err }

// Permanent wraps err so Retry.Do stops immediately.
func Permanent(err error) error { return permanentError{err} }

func sleepCtx(ctx context.Context, d time.Duration) error {
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-t.C:
		return nil
	}
}

// Backoff returns the jittered wait before retry number n (0-based).
func (r Retry) Backoff(n int) time.Duration {
	base, max := r.Base, r.Max
	if base <= 0 {
		base = 500 * time.Millisecond
	}
	if max <= 0 {
		max = 30 * time.Second
	}
	ceil := base
	for i := 0; i < n && ceil < max; i++ {
		ceil *= 2
	}
	if ceil > max {
		ceil = max
	}
	rnd := r.Rand
	if rnd == nil {
		rnd = rand.Float64
	}
	return time.Duration(rnd() * float64(ceil))
}

// Do calls fn until it succeeds, returns a Permanent error, attempts run out, or ctx ends.
func (r Retry) Do(ctx context.Context, fn func() error) error {
	attempts := r.Attempts
	if attempts <= 0 {
		attempts = 5
	}
	sleep := r.Sleep
	if sleep == nil {
		sleep = sleepCtx
	}
	var err error
	for i := 0; i < attempts; i++ {
		if err = fn(); err == nil {
			return nil
		}
		var p permanentError
		if errors.As(err, &p) {
			return p.err
		}
		if i == attempts-1 {
			break
		}
		if serr := sleep(ctx, r.Backoff(i)); serr != nil {
			return errors.Join(err, serr)
		}
	}
	return fmt.Errorf("after %d attempts: %w", attempts, err)
}

// postJSON POSTs body and classifies the response: 2xx ok, 429/5xx/network retryable, other 4xx permanent.
func postJSON(ctx context.Context, c *http.Client, url string, body any) error {
	b, err := json.Marshal(body)
	if err != nil {
		return Permanent(err)
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewReader(b))
	if err != nil {
		return Permanent(err)
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("User-Agent", "tickd")
	if c == nil {
		c = &http.Client{Timeout: 10 * time.Second}
	}
	resp, err := c.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	snippet, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
	if resp.StatusCode/100 == 2 {
		return nil
	}
	err = fmt.Errorf("webhook: HTTP %d: %s", resp.StatusCode, strings.TrimSpace(string(snippet)))
	if resp.StatusCode == http.StatusTooManyRequests || resp.StatusCode >= 500 {
		return err
	}
	return Permanent(err)
}

// WebhookNotifier POSTs the Notification as JSON (plus a "text" summary) to URL.
type WebhookNotifier struct {
	URL    string
	Client *http.Client
	Retry  Retry
}

// WebhookPayload is the generic webhook body.
type WebhookPayload struct {
	Notification
	Text string `json:"text"`
}

// Notify implements Notifier.
func (w *WebhookNotifier) Notify(ctx context.Context, n Notification) error {
	p := WebhookPayload{Notification: n, Text: n.Text()}
	return w.Retry.Do(ctx, func() error { return postJSON(ctx, w.Client, w.URL, p) })
}

// SlackNotifier posts Slack incoming-webhook payloads ({"text", "channel"}) to URL.
type SlackNotifier struct {
	URL     string
	Channel string // default channel; "" lets the webhook's own channel apply
	Client  *http.Client
	Retry   Retry
}

// SlackPayload is a Slack-compatible incoming-webhook body.
type SlackPayload struct {
	Text    string `json:"text"`
	Channel string `json:"channel,omitempty"`
}

// Notify implements Notifier using the default channel.
func (s *SlackNotifier) Notify(ctx context.Context, n Notification) error {
	return s.NotifyChannel(ctx, n, s.Channel)
}

// NotifyChannel posts n to channel ("" = webhook default).
func (s *SlackNotifier) NotifyChannel(ctx context.Context, n Notification, channel string) error {
	prefix := ":rotating_light: "
	if n.Event == EventResolved {
		prefix = ":white_check_mark: "
	}
	p := SlackPayload{Text: prefix + n.Text(), Channel: channel}
	return s.Retry.Do(ctx, func() error { return postJSON(ctx, s.Client, s.URL, p) })
}

// Router picks destinations per job from the "alert" annotation, else Default.
//
// Route syntax (comma-separated): "webhook", "slack" (default channel), "slack:#chan", "none".
// Destinations are configured server-side only, so agents cannot point tickd at arbitrary URLs.
type Router struct {
	Webhook Notifier       // nil: "webhook" routes fail
	Slack   *SlackNotifier // nil: "slack" routes fail
	Default string         // routes for jobs without an alert= annotation, e.g. "webhook,slack"
	Logger  *slog.Logger
}

// Routes returns the parsed routes for a job.
func (r *Router) Routes(j api.JobSpec) []string {
	spec, ok := j.Annotations["alert"]
	if !ok {
		spec = r.Default
	}
	var out []string
	for _, part := range strings.Split(spec, ",") {
		if p := strings.TrimSpace(part); p != "" {
			out = append(out, p)
		}
	}
	return out
}

// Notify implements Notifier, delivering to every route and joining errors.
func (r *Router) Notify(ctx context.Context, n Notification) error {
	var errs []error
	for _, route := range r.Routes(n.Job) {
		kind, arg, _ := strings.Cut(route, ":")
		var err error
		switch kind {
		case "none":
			continue
		case "webhook":
			if r.Webhook == nil {
				err = errors.New("no webhook configured")
			} else {
				err = r.Webhook.Notify(ctx, n)
			}
		case "slack":
			if r.Slack == nil {
				err = errors.New("no slack webhook configured")
			} else {
				ch := r.Slack.Channel
				if arg != "" {
					ch = arg
				}
				err = r.Slack.NotifyChannel(ctx, n, ch)
			}
		default:
			err = fmt.Errorf("unknown alert route %q", route)
		}
		if err != nil {
			errs = append(errs, fmt.Errorf("route %s: %w", route, err))
		}
	}
	return errors.Join(errs...)
}

// AsyncNotifier queues notifications and delivers them on a background goroutine, so
// retries never block ingest or evaluation. Close drains the queue.
type AsyncNotifier struct {
	next   Notifier
	log    *slog.Logger
	q      chan Notification
	done   chan struct{}
	ctx    context.Context
	cancel context.CancelFunc

	mu     sync.RWMutex
	closed bool
}

// NewAsyncNotifier starts a worker delivering to next with a queue of size buf.
func NewAsyncNotifier(next Notifier, buf int, log *slog.Logger) *AsyncNotifier {
	if log == nil {
		log = discardLogger()
	}
	ctx, cancel := context.WithCancel(context.Background())
	a := &AsyncNotifier{next: next, log: log, q: make(chan Notification, buf), done: make(chan struct{}), ctx: ctx, cancel: cancel}
	go a.loop()
	return a
}

func (a *AsyncNotifier) loop() {
	defer close(a.done)
	for n := range a.q {
		if err := a.next.Notify(a.ctx, n); err != nil {
			a.log.Error("alert delivery failed", "job", n.Job.ID, "kind", n.Alert.Kind, "event", n.Event, "err", err)
		}
	}
}

// Notify enqueues n; it returns an error if the queue is full (the alert stays in the store).
func (a *AsyncNotifier) Notify(_ context.Context, n Notification) error {
	a.mu.RLock()
	defer a.mu.RUnlock()
	if a.closed {
		return errors.New("notifier closed")
	}
	select {
	case a.q <- n:
		return nil
	default:
		return errors.New("notification queue full")
	}
}

// Close stops accepting notifications and waits for queued ones until ctx ends,
// after which in-flight retries are cancelled.
func (a *AsyncNotifier) Close(ctx context.Context) error {
	a.mu.Lock()
	if !a.closed {
		a.closed = true
		close(a.q)
	}
	a.mu.Unlock()
	select {
	case <-a.done:
		a.cancel()
		return nil
	case <-ctx.Done():
		a.cancel()
		<-a.done
		return ctx.Err()
	}
}
