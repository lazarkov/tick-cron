package uplink

import (
	"bytes"
	"context"
	"errors"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"tick/api"
)

// syncBuf is a goroutine-safe log sink.
type syncBuf struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *syncBuf) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.Write(p)
}

func (s *syncBuf) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.String()
}

func withLog(buf *syncBuf) func(*Config) {
	return func(c *Config) { c.Logger = slog.New(slog.NewTextHandler(buf, nil)) }
}

func TestNewAppliesDefaults(t *testing.T) {
	dir := filepath.Join(t.TempDir(), "a", "b")
	c, err := New(Config{URL: "https://tick.example.com/", Host: "h", Token: "t", SpoolDir: dir})
	if err != nil {
		t.Fatal(err)
	}
	cfg := c.cfg
	if cfg.BatchSize != DefaultBatchSize || cfg.MaxBuffer != DefaultMaxBuffer || cfg.MaxSpoolBytes != DefaultMaxSpoolBytes ||
		cfg.Attempts != DefaultAttempts || cfg.BaseBackoff != DefaultBaseBackoff || cfg.MaxBackoff != DefaultMaxBackoff ||
		cfg.HTTPClient == nil || cfg.Sleep == nil || cfg.Rand == nil || cfg.Now == nil || c.base != "https://tick.example.com" {
		t.Fatalf("defaults not applied: %+v base %q", cfg, c.base)
	}
	if st, err := os.Stat(dir); err != nil || !st.IsDir() || st.Mode().Perm() != 0o700 {
		t.Fatalf("spool dir: %v %v", st, err)
	}
}

func TestNewSpoolDirUnusable(t *testing.T) {
	file := filepath.Join(t.TempDir(), "f")
	os.WriteFile(file, nil, 0o600)
	if _, err := New(Config{URL: "http://x", Host: "h", Token: "t", SpoolDir: filepath.Join(file, "spool")}); err == nil || !strings.Contains(err.Error(), "spool dir") {
		t.Fatalf("err = %v", err)
	}
}

func TestSleepCtx(t *testing.T) {
	if err := sleepCtx(context.Background(), time.Millisecond); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if err := sleepCtx(ctx, time.Hour); !errors.Is(err, context.Canceled) {
		t.Fatalf("err = %v", err)
	}
}

func TestPushInventoryPermanentRejection(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusUnprocessableEntity)
	c, _ := newClient(t, f.srv.URL)
	err := c.PushInventory(context.Background(), []api.JobSpec{{ID: "j"}})
	if err == nil || errors.Is(err, ErrSpooled) || !errors.Is(err, errPermanent) {
		t.Fatalf("err = %v", err)
	}
	if _, err := os.Stat(filepath.Join(c.cfg.SpoolDir, inventoryFile)); !os.IsNotExist(err) {
		t.Fatal("rejected inventory was spooled")
	}
}

func TestPushInventorySpoolWriteFails(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusServiceUnavailable)
	c, _ := newClient(t, f.srv.URL)
	os.RemoveAll(c.cfg.SpoolDir)
	err := c.PushInventory(context.Background(), []api.JobSpec{{ID: "j"}})
	if err == nil || errors.Is(err, ErrSpooled) {
		t.Fatalf("err = %v (must not claim it was spooled)", err)
	}
}

func TestDrainSpooledInventory(t *testing.T) {
	tests := []struct {
		name     string
		content  string
		code     int32
		wantErr  error // nil: delivered or dropped
		wantKept bool
		wantLog  string
	}{
		{"corrupt is dropped", "{not json", 0, nil, false, "corrupt spooled inventory"},
		{"rejected is dropped", `[{"id":"j"}]`, http.StatusBadRequest, nil, false, "spooled inventory rejected"},
		{"transient keeps it", `[{"id":"j"}]`, http.StatusServiceUnavailable, ErrSpooled, true, ""},
		{"delivered", `[{"id":"j"}]`, 0, nil, false, ""},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			f := newFake(t)
			f.code.Store(tc.code)
			var logs syncBuf
			c, _ := newClient(t, f.srv.URL, withLog(&logs))
			path := filepath.Join(c.cfg.SpoolDir, inventoryFile)
			os.WriteFile(path, []byte(tc.content), 0o600)
			err := c.Flush(context.Background())
			if tc.wantErr == nil && err != nil || tc.wantErr != nil && !errors.Is(err, tc.wantErr) {
				t.Fatalf("Flush = %v, want %v", err, tc.wantErr)
			}
			_, serr := os.Stat(path)
			if kept := serr == nil; kept != tc.wantKept {
				t.Fatalf("inventory kept = %v, want %v", kept, tc.wantKept)
			}
			if tc.wantLog != "" && !strings.Contains(logs.String(), tc.wantLog) {
				t.Fatalf("log %q lacks %q", logs.String(), tc.wantLog)
			}
		})
	}
}

func TestDrainDropsRejectedSpooledBatch(t *testing.T) {
	f := newFake(t)
	var logs syncBuf
	c, _ := newClient(t, f.srv.URL, withLog(&logs))
	if err := c.spoolEvents(events("a", 3)); err != nil {
		t.Fatal(err)
	}
	f.code.Store(http.StatusRequestEntityTooLarge)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatalf("Flush = %v", err)
	}
	if n := spoolCount(t, c); n != 0 || !strings.Contains(logs.String(), "spooled batch rejected") {
		t.Fatalf("pending %d, log %q", n, logs.String())
	}
}

func TestFlushSpoolsNewEventsBehindOldOnes(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL)
	if err := c.spoolEvents(events("old", 2)); err != nil {
		t.Fatal(err)
	}
	c.Enqueue(events("new", 2)...)
	if err := c.Flush(context.Background()); err != nil {
		t.Fatal(err)
	}
	got := strings.Join(f.delivered(), ",")
	if got != "old000,old001,new000,new001" {
		t.Fatalf("order = %s", got)
	}
}

func TestSpoolDirVanished(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL)
	os.RemoveAll(c.cfg.SpoolDir)
	if _, err := c.Pending(); err == nil {
		t.Error("Pending without spool dir succeeded")
	}
	if err := c.Flush(context.Background()); err == nil {
		t.Error("Flush without spool dir succeeded")
	}
	if err := c.spoolEvents(events("a", 1)); err == nil || !strings.Contains(err.Error(), "spool") {
		t.Errorf("spoolEvents = %v", err)
	}
	if err := writeAtomic(filepath.Join(c.cfg.SpoolDir, "x"), []byte("y")); err == nil {
		t.Error("writeAtomic into a missing dir succeeded")
	}
	if err := c.spoolEvents(nil); err != nil {
		t.Errorf("spooling nothing = %v", err)
	}
}

func TestSpoolIgnoresDirectories(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL)
	c.spoolEvents(events("a", 2))
	// A directory with a spool-file name is not a spool file.
	os.Mkdir(filepath.Join(c.cfg.SpoolDir, "runs-0-0.jsonl"), 0o700)
	if n := spoolCount(t, c); n != 2 {
		t.Fatalf("pending = %d", n)
	}
}

func TestRetryStopsWhenContextEnds(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusServiceUnavailable)
	ctx, cancel := context.WithCancel(context.Background())
	c, _ := newClient(t, f.srv.URL, func(cfg *Config) {
		cfg.Sleep = func(context.Context, time.Duration) error { cancel(); return context.Canceled }
	})
	c.Enqueue(events("a", 1)...)
	err := c.Flush(ctx)
	if !errors.Is(err, ErrSpooled) || !strings.Contains(err.Error(), "canceled") {
		t.Fatalf("err = %v", err)
	}
	if len(f.requests()) != 1 || spoolCount(t, c) != 1 {
		t.Fatalf("requests %d pending %d", len(f.requests()), spoolCount(t, c))
	}
}

func TestBadRequestURL(t *testing.T) {
	f := newFake(t)
	c, _ := newClient(t, f.srv.URL)
	if err := c.once(context.Background(), "BAD METHOD", "http://x", nil); err == nil {
		t.Fatal("invalid method accepted")
	}
}

func TestRunLoopTickerFlushLogsFailures(t *testing.T) {
	f := newFake(t)
	f.code.Store(http.StatusServiceUnavailable)
	var logs syncBuf
	c, _ := newClient(t, f.srv.URL, withLog(&logs), func(cfg *Config) { cfg.Attempts = 1 })
	c.Enqueue(events("a", 1)...)
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { c.Run(ctx, time.Millisecond); close(done) }()
	deadline := time.Now().Add(5 * time.Second)
	for !strings.Contains(logs.String(), "uplink: flush") {
		if time.Now().After(deadline) {
			t.Fatal("ticker flush failure not logged")
		}
		time.Sleep(2 * time.Millisecond)
	}
	f.code.Store(0)
	for len(f.delivered()) == 0 {
		if time.Now().After(deadline) {
			t.Fatal("spooled event not delivered after recovery")
		}
		time.Sleep(2 * time.Millisecond)
	}
	cancel()
	<-done
	if n := spoolCount(t, c); n != 0 {
		t.Fatalf("pending = %d", n)
	}
}
