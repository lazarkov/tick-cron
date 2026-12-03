package uplink

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"tick/api"
)

// fakeTickd records requests; mode decides the response code per request.
type fakeTickd struct {
	srv  *httptest.Server
	mu   sync.Mutex
	runs []string // run IDs in delivery order
	reqs []string // "METHOD path"
	invs [][]api.JobSpec
	auth []string
	code atomic.Int32 // response status; 0 = 200
	// failAfter: when > 0, succeed this many /v1/runs requests then switch code to 503.
	failAfter atomic.Int32
}

func newFake(t *testing.T) *fakeTickd {
	f := &fakeTickd{}
	f.srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		f.mu.Lock()
		defer f.mu.Unlock()
		f.reqs = append(f.reqs, r.Method+" "+r.URL.EscapedPath())
		f.auth = append(f.auth, r.Header.Get("Authorization"))
		if fa := f.failAfter.Load(); fa > 0 && r.URL.Path == "/v1/runs" {
			if f.failAfter.Add(-1) == 0 {
				f.code.Store(http.StatusServiceUnavailable)
			}
		} else if c := f.code.Load(); c != 0 {
			http.Error(w, `{"error":"down"}`, int(c))
			return
		}
		switch {
		case r.URL.Path == "/v1/runs":
			var evs []api.RunEvent
			if err := json.Unmarshal(body, &evs); err != nil {
				t.Errorf("bad runs body: %v", err)
			}
			for _, ev := range evs {
				f.runs = append(f.runs, ev.Run.ID)
			}
		case strings.HasSuffix(r.URL.Path, "/jobs"):
			var jobs []api.JobSpec
			if err := json.Unmarshal(body, &jobs); err != nil {
				t.Errorf("bad jobs body: %v", err)
			}
			f.invs = append(f.invs, jobs)
		}
		w.Header().Set("Content-Type", "application/json")
		io.WriteString(w, "{}")
	}))
	t.Cleanup(f.srv.Close)
	return f
}

func (f *fakeTickd) delivered() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.runs...)
}

func (f *fakeTickd) requests() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]string(nil), f.reqs...)
}

type sleepRec struct {
	mu sync.Mutex
	d  []time.Duration
}

func (s *sleepRec) sleep(ctx context.Context, d time.Duration) error {
	s.mu.Lock()
	s.d = append(s.d, d)
	s.mu.Unlock()
	return ctx.Err()
}

func newClient(t *testing.T, url string, mod ...func(*Config)) (*Client, *sleepRec) {
	t.Helper()
	sl := &sleepRec{}
	var n atomic.Int64
	cfg := Config{
		URL: url, Host: "web1", Token: "tkh_secret", SpoolDir: filepath.Join(t.TempDir(), "spool"),
		BatchSize: 10, Attempts: 3, BaseBackoff: time.Second, MaxBackoff: 10 * time.Second,
		Sleep: sl.sleep, Rand: func() float64 { return 0.5 },
		Now: func() time.Time { return time.Unix(1_700_000_000, 0).Add(time.Duration(n.Add(1))) },
	}
	for _, m := range mod {
		m(&cfg)
	}
	c, err := New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	return c, sl
}

func events(prefix string, n int) []api.RunEvent {
	out := make([]api.RunEvent, n)
	for i := range out {
		out[i] = api.RunEvent{Run: api.Run{ID: fmt.Sprintf("%s%03d", prefix, i), JobID: "web1:job", Host: "web1", Status: api.RunSucceeded}}
	}
	return out
}

func ids(evs []api.RunEvent) []string {
	var out []string
	for _, e := range evs {
		out = append(out, e.Run.ID)
	}
	return out
}

func spoolCount(t *testing.T, c *Client) int {
	t.Helper()
	n, err := c.Pending()
	if err != nil {
		t.Fatal(err)
	}
	return n
}

func TestNewValidates(t *testing.T) {
	for _, cfg := range []Config{
		{},
		{URL: "ftp://x", Host: "h", Token: "t", SpoolDir: t.TempDir()},
		{URL: "http://", Host: "h", Token: "t", SpoolDir: t.TempDir()},
		{URL: "http://x", Host: "h", Token: "", SpoolDir: t.TempDir()},
	} {
		if _, err := New(cfg); err == nil {
			t.Errorf("New(%+v) accepted", cfg)
		}
	}
}

func TestFlushBatchesWithAuth(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL+"/")
	c.Enqueue(events("a", 25)...)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	if got := f.requests(); len(got) != 3 || got[0] != "POST /v1/runs" {
		t.Fatalf("requests = %v", got)
	}
	if d := f.delivered(); strings.Join(d, ",") != strings.Join(ids(events("a", 25)), ",") {
		t.Fatalf("delivered = %v", d)
	}
	for _, a := range f.auth {
		if a != "Bearer tkh_secret" {
			t.Fatalf("auth header = %q", a)
		}
	}
	// Empty flush sends nothing.
	if err := c.Flush(context.Background()); err != nil || len(f.requests()) != 3 {
		t.Fatal("empty flush made requests")
	}
}

func TestRetryWithJitteredBackoff(t *testing.T) {
	f := newFake(t)
	var calls atomic.Int32
	f.srv.Config.Handler = http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) < 3 {
			http.Error(w, "busy", http.StatusServiceUnavailable)
			return
		}
		io.WriteString(w, "{}")
	})
	c, sl := newClient(t, f.srv.URL)
	c.Enqueue(events("a", 1)...)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	// Full jitter (Rand = 0.5) over ceilings 1s, 2s.
	if len(sl.d) != 2 || sl.d[0] != 500*time.Millisecond || sl.d[1] != time.Second {
		t.Fatalf("backoffs = %v", sl.d)
	}
	if spoolCount(t, c) != 0 {
		t.Fatal("spooled after successful retry")
	}
}

func TestBackoffCappedAndJittered(t *testing.T) {
	c, _ := newClient(t, "http://127.0.0.1:1", func(cfg *Config) { cfg.Rand = func() float64 { return 0.9999 } })
	for n, ceil := range []time.Duration{1, 2, 4, 8, 10, 10} {
		ceil *= time.Second
		if got := c.backoff(n); got > ceil || got < ceil*99/100 {
			t.Errorf("backoff(%d) = %v, want just under %v", n, got, ceil)
		}
	}
	c.cfg.Rand = func() float64 { return 0 }
	if c.backoff(5) != 0 {
		t.Error("full jitter must reach zero")
	}
}

func TestOfflineSpoolsThenDrainsInOrder(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusServiceUnavailable)
	c, _ := newClient(t, f.srv.URL)

	c.Enqueue(events("a", 15)...)
	if err := c.Flush(context.Background()); !errors.Is(err, ErrSpooled) {
		t.Fatalf("Flush offline = %v, want ErrSpooled", err)
	}
	if n := spoolCount(t, c); n != 15 {
		t.Fatalf("spooled %d, want 15", n)
	}
	// Still offline: new events join the spool behind the old ones.
	c.Enqueue(events("b", 3)...)
	if err := c.Flush(context.Background()); !errors.Is(err, ErrSpooled) {
		t.Fatalf("second Flush = %v", err)
	}
	if n := spoolCount(t, c); n != 18 {
		t.Fatalf("spooled %d, want 18", n)
	}

	// Reconnect: spool drains oldest first, then new events follow.
	f.code.Store(0)
	c.Enqueue(events("c", 2)...)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	want := append(append(ids(events("a", 15)), ids(events("b", 3))...), ids(events("c", 2))...)
	if got := f.delivered(); strings.Join(got, ",") != strings.Join(want, ",") {
		t.Fatalf("delivered:\n%v\nwant:\n%v", got, want)
	}
	if spoolCount(t, c) != 0 {
		t.Fatal("spool not empty after drain")
	}
}

func TestUnreachableServerSpools(t *testing.T) {
	f := newFake(t)
	url := f.srv.URL
	f.srv.Close() // connection refused
	c, _ := newClient(t, url)
	c.Enqueue(events("a", 2)...)
	if err := c.Flush(context.Background()); !errors.Is(err, ErrSpooled) {
		t.Fatalf("err = %v", err)
	}
	if spoolCount(t, c) != 2 {
		t.Fatal("not spooled")
	}
}

func TestPartialDrainKeepsOnlyUndelivered(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusServiceUnavailable)
	c, _ := newClient(t, f.srv.URL, func(cfg *Config) { cfg.Attempts = 1 })
	c.Enqueue(events("a", 25)...) // one spool file, 3 batches
	_ = c.Flush(context.Background())

	f.code.Store(0)
	f.failAfter.Store(1) // first batch lands, then the server goes down again
	if err := c.Flush(context.Background()); !errors.Is(err, ErrSpooled) {
		t.Fatalf("err = %v", err)
	}
	if got := f.delivered(); len(got) != 10 {
		t.Fatalf("delivered %d", len(got))
	}
	if n := spoolCount(t, c); n != 15 {
		t.Fatalf("spool kept %d, want the 15 undelivered", n)
	}
	f.code.Store(0)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	if got := f.delivered(); len(got) != 25 || got[10] != "a010" {
		t.Fatalf("delivered = %v (no duplicates expected)", got)
	}
}

func TestPermanentRejectionDropsBatch(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusBadRequest)
	c, sl := newClient(t, f.srv.URL)
	c.Enqueue(events("a", 1)...)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatalf("permanent rejection should drop, got %v", err)
	}
	if spoolCount(t, c) != 0 || len(sl.d) != 0 || len(f.requests()) != 1 {
		t.Fatal("400 was retried or spooled")
	}
}

func TestAuthFailureSpoolsWithoutHammering(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusUnauthorized)
	c, _ := newClient(t, f.srv.URL)
	c.Enqueue(events("a", 1)...)
	if err := c.Flush(context.Background()); !errors.Is(err, ErrSpooled) {
		t.Fatalf("err = %v", err)
	}
	if len(f.requests()) != 1 || spoolCount(t, c) != 1 {
		t.Fatalf("requests=%d spooled=%d", len(f.requests()), spoolCount(t, c))
	}
}

func TestCorruptSpoolLinesSkipped(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL)
	good, _ := json.Marshal(events("a", 1)[0])
	content := string(good) + "\n{not json\n\n" + string(good[:len(good)-1]) + "\n"
	if err := os.WriteFile(filepath.Join(c.cfg.SpoolDir, "runs-00000000000000000001-000001.jsonl"), []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	// Temp files from an interrupted write are ignored.
	os.WriteFile(filepath.Join(c.cfg.SpoolDir, ".tmp-123"), []byte("garbage"), 0o600)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	if got := f.delivered(); len(got) != 1 || got[0] != "a000" {
		t.Fatalf("delivered = %v", got)
	}
}

func TestSpoolCapacityDropsOldest(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusServiceUnavailable)
	c, _ := newClient(t, f.srv.URL, func(cfg *Config) { cfg.MaxSpoolBytes = 500; cfg.Attempts = 1 })
	for i := 0; i < 5; i++ {
		c.Enqueue(events(fmt.Sprintf("f%d-", i), 2)...)
		_ = c.Flush(context.Background())
	}
	files, _ := c.spoolFiles()
	if len(files) >= 5 || len(files) == 0 {
		t.Fatalf("files = %d, want capped", len(files))
	}
	f.code.Store(0)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	got := f.delivered()
	if len(got) == 0 || got[len(got)-1] != "f4-001" || got[0] == "f0-000" {
		t.Fatalf("delivered = %v, want newest kept and oldest dropped", got)
	}
}

func TestEnqueueOverflowSpillsToDisk(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL, func(cfg *Config) { cfg.MaxBuffer = 5 })
	c.Enqueue(events("a", 6)...)
	if len(f.requests()) != 0 {
		t.Fatal("Enqueue made a network request")
	}
	if spoolCount(t, c) != 6 {
		t.Fatal("overflow not spilled")
	}
	if err := c.Flush(context.Background()); err != nil || len(f.delivered()) != 6 {
		t.Fatalf("drain after spill: %v %v", err, f.delivered())
	}
}

func TestInventoryPushAndSpool(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL, func(cfg *Config) { cfg.Host = "web 1/a" })
	jobs := []api.JobSpec{{ID: "j1", Schedule: "0 2 * * *"}}
	if err := c.PushInventory(context.Background(), jobs); err != nil {
		t.Fatal(err)
	}
	if got := f.requests(); len(got) != 1 || got[0] != "PUT /v1/hosts/web%201%2Fa/jobs" {
		t.Fatalf("requests = %v", got)
	}

	f.code.Store(http.StatusBadGateway)
	if err := c.PushInventory(context.Background(), []api.JobSpec{{ID: "old"}}); !errors.Is(err, ErrSpooled) {
		t.Fatalf("err = %v", err)
	}
	if err := c.PushInventory(context.Background(), []api.JobSpec{{ID: "newest"}}); !errors.Is(err, ErrSpooled) {
		t.Fatalf("err = %v", err)
	}
	f.code.Store(0)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	f.mu.Lock()
	last := f.invs[len(f.invs)-1]
	n := len(f.invs)
	f.mu.Unlock()
	if n != 2 || len(last) != 1 || last[0].ID != "newest" {
		t.Fatalf("inventories = %d, last = %+v (latest spooled inventory wins)", n, last)
	}
	if _, err := os.Stat(filepath.Join(c.cfg.SpoolDir, inventoryFile)); !os.IsNotExist(err) {
		t.Fatal("spooled inventory not removed after delivery")
	}
	// nil jobs push an empty array (clears the host's inventory), not null.
	if err := c.PushInventory(context.Background(), nil); err != nil {
		t.Fatal(err)
	}
}

func TestRunLoopFlushesOnFullBatchAndSpoolsOnStop(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { c.Run(ctx, time.Hour); close(done) }()

	c.Enqueue(events("a", 10)...) // full batch kicks a flush without waiting for the ticker
	deadline := time.Now().Add(5 * time.Second)
	for len(f.delivered()) < 10 {
		if time.Now().After(deadline) {
			t.Fatal("full batch not flushed")
		}
		time.Sleep(5 * time.Millisecond)
	}
	c.Enqueue(events("b", 3)...)
	cancel()
	<-done
	if n := spoolCount(t, c); n != 3 {
		t.Fatalf("on stop spooled %d, want 3", n)
	}
}
