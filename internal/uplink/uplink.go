// Package uplink is the agent-side client for tickd. It batches api.RunEvents, pushes the job
// inventory, retries with exponential backoff and full jitter, and spools to a directory of
// JSONL files when the control plane is unreachable, draining it on reconnect.
//
// It only makes outbound HTTP(S) requests; nothing listens.
package uplink

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"math/rand/v2"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"tick/api"
)

// ErrSpooled reports that data could not be delivered now but is safe in the spool.
var ErrSpooled = errors.New("uplink: control plane unreachable, spooled for later delivery")

// Defaults for Config.
const (
	DefaultBatchSize     = 100
	DefaultMaxBuffer     = 1000
	DefaultMaxSpoolBytes = 64 << 20
	DefaultAttempts      = 4
	DefaultBaseBackoff   = time.Second
	DefaultMaxBackoff    = time.Minute
	inventoryFile        = "inventory.json"
	runsPrefix           = "runs-"
	runsSuffix           = ".jsonl"
)

// Config configures a Client. URL, Host, Token and SpoolDir are required.
type Config struct {
	URL      string // tickd base URL, e.g. "https://tick.example.com"
	Host     string // this host's name, as known to tickd
	Token    string // per-host bearer token
	SpoolDir string // created if missing (0700)

	BatchSize     int   // events per POST /v1/runs
	MaxBuffer     int   // in-memory events before they are spilled to disk
	MaxSpoolBytes int64 // oldest spool files are dropped beyond this

	Attempts    int // per request, including the first
	BaseBackoff time.Duration
	MaxBackoff  time.Duration

	HTTPClient *http.Client
	Logger     *slog.Logger

	// Test hooks.
	Sleep func(ctx context.Context, d time.Duration) error
	Rand  func() float64
	Now   func() time.Time
}

// Client is safe for concurrent use.
type Client struct {
	cfg  Config
	log  *slog.Logger
	base string // URL without trailing slash

	bufMu sync.Mutex
	buf   []api.RunEvent
	kick  chan struct{}

	opMu sync.Mutex // serialises delivery (Flush, PushInventory, drain)

	spoolMu sync.Mutex // guards seq and spool writes; never held across network I/O
	seq     int
}

// New validates cfg, applies defaults and prepares the spool directory.
func New(cfg Config) (*Client, error) {
	if cfg.URL == "" || cfg.Host == "" || cfg.Token == "" || cfg.SpoolDir == "" {
		return nil, errors.New("uplink: URL, Host, Token and SpoolDir are required")
	}
	u, err := url.Parse(strings.TrimRight(cfg.URL, "/"))
	if err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.Host == "" {
		return nil, fmt.Errorf("uplink: invalid URL %q", cfg.URL)
	}
	if cfg.BatchSize <= 0 {
		cfg.BatchSize = DefaultBatchSize
	}
	if cfg.MaxBuffer <= 0 {
		cfg.MaxBuffer = DefaultMaxBuffer
	}
	if cfg.MaxSpoolBytes <= 0 {
		cfg.MaxSpoolBytes = DefaultMaxSpoolBytes
	}
	if cfg.Attempts <= 0 {
		cfg.Attempts = DefaultAttempts
	}
	if cfg.BaseBackoff <= 0 {
		cfg.BaseBackoff = DefaultBaseBackoff
	}
	if cfg.MaxBackoff <= 0 {
		cfg.MaxBackoff = DefaultMaxBackoff
	}
	if cfg.HTTPClient == nil {
		cfg.HTTPClient = &http.Client{Timeout: 30 * time.Second}
	}
	if cfg.Sleep == nil {
		cfg.Sleep = sleepCtx
	}
	if cfg.Rand == nil {
		cfg.Rand = rand.Float64
	}
	if cfg.Now == nil {
		cfg.Now = time.Now
	}
	log := cfg.Logger
	if log == nil {
		log = slog.New(slog.NewTextHandler(io.Discard, nil))
	}
	if err := os.MkdirAll(cfg.SpoolDir, 0o700); err != nil {
		return nil, fmt.Errorf("uplink: spool dir: %w", err)
	}
	return &Client{cfg: cfg, log: log, base: strings.TrimRight(cfg.URL, "/"), kick: make(chan struct{}, 1)}, nil
}

// Enqueue buffers events for the next Flush. If the buffer exceeds MaxBuffer it is spilled
// to the spool so memory stays bounded while offline.
func (c *Client) Enqueue(evs ...api.RunEvent) {
	c.bufMu.Lock()
	c.buf = append(c.buf, evs...)
	n := len(c.buf)
	var spill []api.RunEvent
	if n > c.cfg.MaxBuffer {
		spill, c.buf = c.buf, nil
	}
	c.bufMu.Unlock()
	if spill != nil {
		if err := c.spoolEvents(spill); err != nil {
			c.log.Error("uplink: spill to spool failed; events lost", "events", len(spill), "err", err)
		}
	}
	if n >= c.cfg.BatchSize {
		select {
		case c.kick <- struct{}{}:
		default:
		}
	}
}

func (c *Client) takeBuffer() []api.RunEvent {
	c.bufMu.Lock()
	defer c.bufMu.Unlock()
	b := c.buf
	c.buf = nil
	return b
}

// Flush delivers buffered events and anything spooled. On a delivery failure the undelivered
// events are spooled and the returned error wraps ErrSpooled.
func (c *Client) Flush(ctx context.Context) error {
	c.opMu.Lock()
	defer c.opMu.Unlock()
	evs := c.takeBuffer()
	pending, err := c.spoolFiles()
	if err != nil {
		return err
	}
	_, invErr := os.Stat(filepath.Join(c.cfg.SpoolDir, inventoryFile))
	if len(pending) > 0 || invErr == nil {
		// Keep order: older spooled events go first, so new ones join the queue on disk.
		if len(evs) > 0 {
			if err := c.spoolEvents(evs); err != nil {
				return err
			}
		}
		return c.drain(ctx)
	}
	for start := 0; start < len(evs); start += c.cfg.BatchSize {
		end := min(start+c.cfg.BatchSize, len(evs))
		if err := c.sendRuns(ctx, evs[start:end]); err != nil {
			if errors.Is(err, errPermanent) {
				c.log.Error("uplink: batch rejected by control plane; dropped", "events", end-start, "err", err)
				continue
			}
			if serr := c.spoolEvents(evs[start:]); serr != nil {
				return errors.Join(err, serr)
			}
			return fmt.Errorf("%w: %v", ErrSpooled, err)
		}
	}
	return nil
}

// PushInventory replaces this host's job inventory on tickd. If tickd is unreachable the
// inventory is spooled (latest wins) and the error wraps ErrSpooled.
func (c *Client) PushInventory(ctx context.Context, jobs []api.JobSpec) error {
	c.opMu.Lock()
	defer c.opMu.Unlock()
	if jobs == nil {
		jobs = []api.JobSpec{}
	}
	err := c.sendInventory(ctx, jobs)
	path := filepath.Join(c.cfg.SpoolDir, inventoryFile)
	switch {
	case err == nil:
		if rerr := os.Remove(path); rerr != nil && !errors.Is(rerr, os.ErrNotExist) {
			c.log.Warn("uplink: removing stale spooled inventory", "err", rerr)
		}
		return nil
	case errors.Is(err, errPermanent):
		return err
	}
	b, merr := json.Marshal(jobs)
	if merr != nil {
		return merr
	}
	if werr := writeAtomic(path, b); werr != nil {
		return errors.Join(err, werr)
	}
	return fmt.Errorf("%w: %v", ErrSpooled, err)
}

// Run flushes every interval (and as soon as a full batch is buffered) until ctx ends,
// then spools whatever is still buffered so nothing is lost across restarts.
func (c *Client) Run(ctx context.Context, interval time.Duration) {
	t := time.NewTicker(interval)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			if evs := c.takeBuffer(); len(evs) > 0 {
				if err := c.spoolEvents(evs); err != nil {
					c.log.Error("uplink: final spool failed; events lost", "events", len(evs), "err", err)
				}
			}
			return
		case <-t.C:
		case <-c.kick:
		}
		if err := c.Flush(ctx); err != nil && ctx.Err() == nil {
			c.log.Warn("uplink: flush", "err", err)
		}
	}
}

// Pending returns the number of events waiting in the spool on disk.
func (c *Client) Pending() (int, error) {
	files, err := c.spoolFiles()
	if err != nil {
		return 0, err
	}
	n := 0
	for _, f := range files {
		evs, _, err := readSpool(f)
		if errors.Is(err, os.ErrNotExist) {
			continue // drained or dropped meanwhile
		}
		if err != nil {
			return 0, err
		}
		n += len(evs)
	}
	return n, nil
}

// ---- spool ----

func (c *Client) spoolFiles() ([]string, error) {
	ents, err := os.ReadDir(c.cfg.SpoolDir)
	if err != nil {
		return nil, err
	}
	var out []string
	for _, e := range ents {
		n := e.Name()
		if !e.IsDir() && strings.HasPrefix(n, runsPrefix) && strings.HasSuffix(n, runsSuffix) {
			out = append(out, filepath.Join(c.cfg.SpoolDir, n))
		}
	}
	sort.Strings(out) // names embed a zero-padded timestamp + sequence
	return out, nil
}

// spoolEvents writes evs as one new JSONL file (atomically), then enforces MaxSpoolBytes.
func (c *Client) spoolEvents(evs []api.RunEvent) error {
	if len(evs) == 0 {
		return nil
	}
	c.spoolMu.Lock()
	defer c.spoolMu.Unlock()
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	for _, ev := range evs {
		if err := enc.Encode(ev); err != nil {
			return err
		}
	}
	c.seq++
	name := fmt.Sprintf("%s%020d-%06d%s", runsPrefix, c.cfg.Now().UnixNano(), c.seq%1_000_000, runsSuffix)
	if err := writeAtomic(filepath.Join(c.cfg.SpoolDir, name), buf.Bytes()); err != nil {
		return fmt.Errorf("uplink: spool: %w", err)
	}
	return c.enforceCap()
}

func (c *Client) enforceCap() error {
	files, err := c.spoolFiles()
	if err != nil {
		return err
	}
	sizes := make([]int64, len(files))
	var total int64
	for i, f := range files {
		if st, err := os.Stat(f); err == nil {
			sizes[i] = st.Size()
			total += sizes[i]
		}
	}
	for i := 0; total > c.cfg.MaxSpoolBytes && i < len(files)-1; i++ { // never drop the newest file
		if err := os.Remove(files[i]); err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
		total -= sizes[i]
		c.log.Error("uplink: spool over capacity; dropped oldest file", "file", filepath.Base(files[i]), "bytes", sizes[i])
	}
	return nil
}

// readSpool parses a JSONL spool file, skipping corrupt lines.
func readSpool(path string) ([]api.RunEvent, int, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, 0, err
	}
	defer f.Close()
	var out []api.RunEvent
	bad := 0
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 0, 64<<10), 16<<20)
	for sc.Scan() {
		line := bytes.TrimSpace(sc.Bytes())
		if len(line) == 0 {
			continue
		}
		var ev api.RunEvent
		if err := json.Unmarshal(line, &ev); err != nil {
			bad++
			continue
		}
		out = append(out, ev)
	}
	return out, bad, sc.Err()
}

// drain delivers the spooled inventory, then spool files oldest first. Caller holds opMu.
func (c *Client) drain(ctx context.Context) error {
	invPath := filepath.Join(c.cfg.SpoolDir, inventoryFile)
	if b, err := os.ReadFile(invPath); err == nil {
		var jobs []api.JobSpec
		if err := json.Unmarshal(b, &jobs); err != nil {
			c.log.Error("uplink: corrupt spooled inventory; dropped", "err", err)
			os.Remove(invPath)
		} else if err := c.sendInventory(ctx, jobs); err != nil && !errors.Is(err, errPermanent) {
			return fmt.Errorf("%w: %v", ErrSpooled, err)
		} else {
			if err != nil {
				c.log.Error("uplink: spooled inventory rejected; dropped", "err", err)
			}
			os.Remove(invPath)
		}
	}
	files, err := c.spoolFiles()
	if err != nil {
		return err
	}
	for _, path := range files {
		evs, bad, err := readSpool(path)
		if errors.Is(err, os.ErrNotExist) {
			continue // dropped by the capacity limit meanwhile
		}
		if err != nil {
			return err
		}
		if bad > 0 {
			c.log.Error("uplink: skipped corrupt spool lines", "file", filepath.Base(path), "lines", bad)
		}
		for start := 0; start < len(evs); start += c.cfg.BatchSize {
			end := min(start+c.cfg.BatchSize, len(evs))
			err := c.sendRuns(ctx, evs[start:end])
			if errors.Is(err, errPermanent) {
				c.log.Error("uplink: spooled batch rejected; dropped", "events", end-start, "err", err)
				continue
			}
			if err != nil {
				// Keep only what is still undelivered, so a reconnect does not resend delivered events.
				if start > 0 {
					if rerr := rewriteSpool(path, evs[start:]); rerr != nil {
						return errors.Join(err, rerr)
					}
				}
				return fmt.Errorf("%w: %v", ErrSpooled, err)
			}
		}
		if err := os.Remove(path); err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
	}
	return nil
}

func rewriteSpool(path string, evs []api.RunEvent) error {
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	for _, ev := range evs {
		if err := enc.Encode(ev); err != nil {
			return err
		}
	}
	return writeAtomic(path, buf.Bytes())
}

// writeAtomic writes via a temp file + rename so readers never see a partial file.
func writeAtomic(path string, b []byte) error {
	tmp, err := os.CreateTemp(filepath.Dir(path), ".tmp-*")
	if err != nil {
		return err
	}
	if _, err := tmp.Write(b); err != nil {
		tmp.Close()
		os.Remove(tmp.Name())
		return err
	}
	if err := tmp.Sync(); err != nil {
		tmp.Close()
		os.Remove(tmp.Name())
		return err
	}
	if err := tmp.Close(); err != nil {
		os.Remove(tmp.Name())
		return err
	}
	return os.Rename(tmp.Name(), path)
}

// ---- HTTP ----

// errPermanent marks a request the server rejected for good (malformed): retrying cannot help.
var errPermanent = errors.New("permanent")

type statusError struct {
	code int
	body string
}

func (e *statusError) Error() string { return fmt.Sprintf("tickd: HTTP %d: %s", e.code, e.body) }

func (c *Client) sendRuns(ctx context.Context, evs []api.RunEvent) error {
	return c.do(ctx, http.MethodPost, "/v1/runs", evs)
}

func (c *Client) sendInventory(ctx context.Context, jobs []api.JobSpec) error {
	return c.do(ctx, http.MethodPut, "/v1/hosts/"+url.PathEscape(c.cfg.Host)+"/jobs", jobs)
}

// do sends one JSON request with retries. 2xx is success; 400/404/413/422 are permanent
// (wrapped in errPermanent); everything else (network, 5xx, 429, 401/403 while a token is
// being fixed) is retried, then reported as transient so the caller spools.
func (c *Client) do(ctx context.Context, method, path string, body any) error {
	b, err := json.Marshal(body)
	if err != nil {
		return fmt.Errorf("%w: %v", errPermanent, err)
	}
	u := c.base + path // path segments are already escaped by the caller
	var last error
	for i := 0; i < c.cfg.Attempts; i++ {
		if i > 0 {
			if err := c.cfg.Sleep(ctx, c.backoff(i-1)); err != nil {
				return errors.Join(last, err)
			}
		}
		last = c.once(ctx, method, u, b)
		if last == nil {
			return nil
		}
		var se *statusError
		if errors.As(last, &se) {
			switch se.code {
			case http.StatusBadRequest, http.StatusNotFound, http.StatusRequestEntityTooLarge, http.StatusUnprocessableEntity, http.StatusConflict:
				return fmt.Errorf("%w: %v", errPermanent, last)
			case http.StatusUnauthorized, http.StatusForbidden:
				return last // no point hammering; spool and try at the next flush
			}
		}
		if ctx.Err() != nil {
			return errors.Join(last, ctx.Err())
		}
	}
	return last
}

func (c *Client) once(ctx context.Context, method, u string, body []byte) error {
	req, err := http.NewRequestWithContext(ctx, method, u, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Authorization", "Bearer "+c.cfg.Token)
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("User-Agent", "tick-agent")
	resp, err := c.cfg.HTTPClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	snippet, _ := io.ReadAll(io.LimitReader(resp.Body, 512))
	if resp.StatusCode/100 == 2 {
		return nil
	}
	return &statusError{code: resp.StatusCode, body: strings.TrimSpace(string(snippet))}
}

// backoff returns a full-jitter wait for retry n (0-based): uniform in [0, min(max, base·2ⁿ)).
func (c *Client) backoff(n int) time.Duration {
	ceil := c.cfg.BaseBackoff
	for i := 0; i < n && ceil < c.cfg.MaxBackoff; i++ {
		ceil *= 2
	}
	if ceil > c.cfg.MaxBackoff {
		ceil = c.cfg.MaxBackoff
	}
	return time.Duration(c.cfg.Rand() * float64(ceil))
}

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
