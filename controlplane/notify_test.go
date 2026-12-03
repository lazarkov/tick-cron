package controlplane

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"tick/api"
)

// hook is an httptest webhook receiver that fails the first `fail` requests with `code`.
type hook struct {
	srv    *httptest.Server
	mu     sync.Mutex
	bodies [][]byte
	calls  atomic.Int32
}

func newHook(t *testing.T, fail int, code int) *hook {
	h := &hook{}
	h.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := h.calls.Add(1)
		b, _ := io.ReadAll(r.Body)
		if r.Header.Get("Content-Type") != "application/json" {
			t.Errorf("content-type = %q", r.Header.Get("Content-Type"))
		}
		if int(n) <= fail {
			http.Error(w, "nope", code)
			return
		}
		h.mu.Lock()
		h.bodies = append(h.bodies, b)
		h.mu.Unlock()
	}))
	t.Cleanup(h.srv.Close)
	return h
}

func (h *hook) last(t *testing.T, v any) {
	t.Helper()
	h.mu.Lock()
	defer h.mu.Unlock()
	if len(h.bodies) == 0 {
		t.Fatal("no delivery")
	}
	if err := json.Unmarshal(h.bodies[len(h.bodies)-1], v); err != nil {
		t.Fatal(err)
	}
}

type sleeps struct {
	mu sync.Mutex
	d  []time.Duration
}

func (s *sleeps) sleep(_ context.Context, d time.Duration) error {
	s.mu.Lock()
	s.d = append(s.d, d)
	s.mu.Unlock()
	return nil
}

func testNotification() Notification {
	return Notification{
		Event: EventOpened,
		Alert: api.Alert{ID: "al_1", JobID: "web1:backup", Kind: api.AlertFailed, Opened: t0, Message: "exit 2"},
		Job:   api.JobSpec{ID: "web1:backup", Host: "web1", Name: "backup", Schedule: "0 2 * * *"},
	}
}

func TestWebhookPayloadAndRetry(t *testing.T) {
	h := newHook(t, 2, http.StatusBadGateway)
	sl := &sleeps{}
	w := &WebhookNotifier{URL: h.srv.URL, Retry: Retry{Attempts: 4, Base: 100 * time.Millisecond, Sleep: sl.sleep, Rand: func() float64 { return 0.5 }}}
	if err := w.Notify(context.Background(), testNotification()); err != nil {
		t.Fatal(err)
	}
	if h.calls.Load() != 3 {
		t.Fatalf("calls = %d, want 3", h.calls.Load())
	}
	// Full jitter at 0.5 of the doubling ceiling: 50ms, 100ms.
	if len(sl.d) != 2 || sl.d[0] != 50*time.Millisecond || sl.d[1] != 100*time.Millisecond {
		t.Fatalf("backoffs = %v", sl.d)
	}
	var p struct {
		Event string      `json:"event"`
		Alert api.Alert   `json:"alert"`
		Job   api.JobSpec `json:"job"`
		Text  string      `json:"text"`
	}
	h.last(t, &p)
	if p.Event != "opened" || p.Alert.Kind != api.AlertFailed || p.Job.Host != "web1" || !strings.Contains(p.Text, "ALERT [failed] backup on web1: exit 2") {
		t.Fatalf("payload = %+v", p)
	}
}

func TestWebhookPermanentAndExhausted(t *testing.T) {
	h := newHook(t, 100, http.StatusBadRequest)
	w := &WebhookNotifier{URL: h.srv.URL, Retry: Retry{Attempts: 5, Sleep: (&sleeps{}).sleep}}
	if err := w.Notify(context.Background(), testNotification()); err == nil || h.calls.Load() != 1 {
		t.Fatalf("4xx must not retry: err=%v calls=%d", err, h.calls.Load())
	}
	h2 := newHook(t, 100, http.StatusTooManyRequests)
	w2 := &WebhookNotifier{URL: h2.srv.URL, Retry: Retry{Attempts: 3, Sleep: (&sleeps{}).sleep}}
	err := w2.Notify(context.Background(), testNotification())
	if err == nil || h2.calls.Load() != 3 || !strings.Contains(err.Error(), "after 3 attempts") {
		t.Fatalf("429 retried: err=%v calls=%d", err, h2.calls.Load())
	}
}

func TestRetryStopsOnContext(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	calls := 0
	err := Retry{Attempts: 10}.Do(ctx, func() error {
		calls++
		cancel()
		return errors.New("down")
	})
	if !errors.Is(err, context.Canceled) || calls != 1 {
		t.Fatalf("err=%v calls=%d", err, calls)
	}
}

func TestBackoffBounds(t *testing.T) {
	r := Retry{Base: time.Second, Max: 5 * time.Second, Rand: func() float64 { return 0.999999 }}
	for n, want := range []time.Duration{time.Second, 2 * time.Second, 4 * time.Second, 5 * time.Second, 5 * time.Second} {
		if got := r.Backoff(n); got > want || got < want*99/100 {
			t.Errorf("Backoff(%d) = %v, want ~%v", n, got, want)
		}
	}
	if (Retry{Rand: func() float64 { return 0 }}).Backoff(3) != 0 {
		t.Error("jitter floor should be zero")
	}
}

func TestSlackPayload(t *testing.T) {
	h := newHook(t, 0, 0)
	s := &SlackNotifier{URL: h.srv.URL, Channel: "#default"}
	n := testNotification()
	n.Event = EventResolved
	if err := s.Notify(context.Background(), n); err != nil {
		t.Fatal(err)
	}
	var p SlackPayload
	h.last(t, &p)
	if p.Channel != "#default" || !strings.HasPrefix(p.Text, ":white_check_mark: RESOLVED [failed] backup on web1") {
		t.Fatalf("payload = %+v", p)
	}
}

func TestRouter(t *testing.T) {
	slack := newHook(t, 0, 0)
	web := &recorder{}
	r := &Router{Webhook: web, Slack: &SlackNotifier{URL: slack.srv.URL}, Default: "webhook"}

	n := testNotification()
	if err := r.Notify(context.Background(), n); err != nil {
		t.Fatal(err)
	}
	if len(web.all()) != 1 || slack.calls.Load() != 0 {
		t.Fatal("default route not webhook-only")
	}

	n.Job.Annotations = map[string]string{"alert": "slack:#ops"}
	web.reset()
	if err := r.Notify(context.Background(), n); err != nil {
		t.Fatal(err)
	}
	var p SlackPayload
	slack.last(t, &p)
	if p.Channel != "#ops" || len(web.all()) != 0 {
		t.Fatalf("slack route: payload=%+v webhook=%d", p, len(web.all()))
	}

	n.Job.Annotations = map[string]string{"alert": "slack, webhook"}
	if err := r.Notify(context.Background(), n); err != nil {
		t.Fatal(err)
	}
	p = SlackPayload{}
	slack.last(t, &p)
	if p.Channel != "" || len(web.all()) != 1 {
		t.Fatalf("multi route: payload=%+v webhook=%d", p, len(web.all()))
	}

	n.Job.Annotations = map[string]string{"alert": "none"}
	before := slack.calls.Load()
	if err := r.Notify(context.Background(), n); err != nil || slack.calls.Load() != before {
		t.Fatal("none route delivered")
	}

	n.Job.Annotations = map[string]string{"alert": "pagerduty:svc"}
	if err := r.Notify(context.Background(), n); err == nil || !strings.Contains(err.Error(), "unknown alert route") {
		t.Fatalf("unknown route err = %v", err)
	}
	if err := (&Router{Default: "slack"}).Notify(context.Background(), testNotification()); err == nil {
		t.Fatal("unconfigured slack route did not error")
	}
}

func TestAsyncNotifier(t *testing.T) {
	rec := &recorder{}
	a := NewAsyncNotifier(rec, 10, nil)
	for i := 0; i < 5; i++ {
		if err := a.Notify(context.Background(), testNotification()); err != nil {
			t.Fatal(err)
		}
	}
	if err := a.Close(context.Background()); err != nil {
		t.Fatal(err)
	}
	if len(rec.all()) != 5 {
		t.Fatalf("delivered %d, want 5", len(rec.all()))
	}
	if err := a.Notify(context.Background(), testNotification()); err == nil {
		t.Fatal("Notify after Close succeeded")
	}
	if err := a.Close(context.Background()); err != nil {
		t.Fatal("second Close:", err)
	}
}

type blockingNotifier struct{ release chan struct{} }

func (b blockingNotifier) Notify(ctx context.Context, _ Notification) error {
	select {
	case <-b.release:
	case <-ctx.Done():
	}
	return nil
}

func TestAsyncNotifierQueueFullAndCloseTimeout(t *testing.T) {
	b := blockingNotifier{release: make(chan struct{})}
	a := NewAsyncNotifier(b, 1, nil)
	var full bool
	for i := 0; i < 5; i++ {
		if err := a.Notify(context.Background(), testNotification()); err != nil {
			full = true
		}
	}
	if !full {
		t.Fatal("queue never reported full")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	if err := a.Close(ctx); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("Close = %v, want deadline exceeded (in-flight delivery cancelled)", err)
	}
}
