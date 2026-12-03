package executor

import (
	"fmt"
	"sync"
)

// Tail is an io.Writer that keeps only the last Max bytes written (a ring buffer),
// counting what it dropped. It is safe for concurrent use.
type Tail struct {
	mu      sync.Mutex
	max     int
	buf     []byte // ring storage, len <= max
	start   int    // index of the oldest byte once full
	total   int64
	dropped int64
}

// NewTail returns a Tail keeping at most max bytes (max <= 0 means DefaultMaxOutput).
func NewTail(max int) *Tail {
	if max <= 0 {
		max = DefaultMaxOutput
	}
	return &Tail{max: max}
}

// Write implements io.Writer; it never fails.
func (t *Tail) Write(p []byte) (int, error) {
	t.mu.Lock()
	defer t.mu.Unlock()
	n := len(p)
	t.total += int64(n)
	if len(p) > t.max { // only the end of p can survive
		t.dropped += int64(len(t.buf)) + int64(len(p)-t.max)
		p = p[len(p)-t.max:]
		t.buf = append(t.buf[:0], p...)
		t.start = 0
		return n, nil
	}
	for _, b := range p {
		if len(t.buf) < t.max {
			t.buf = append(t.buf, b)
			continue
		}
		t.buf[t.start] = b
		t.start = (t.start + 1) % t.max
		t.dropped++
	}
	return n, nil
}

// Bytes returns the retained tail in order.
func (t *Tail) Bytes() []byte {
	t.mu.Lock()
	defer t.mu.Unlock()
	out := make([]byte, 0, len(t.buf))
	out = append(out, t.buf[t.start:]...)
	return append(out, t.buf[:t.start]...)
}

// Total is the number of bytes ever written.
func (t *Tail) Total() int64 { t.mu.Lock(); defer t.mu.Unlock(); return t.total }

// Dropped is the number of bytes discarded from the head.
func (t *Tail) Dropped() int64 { t.mu.Lock(); defer t.mu.Unlock(); return t.dropped }

// String returns the tail, prefixed with a marker line if anything was dropped.
func (t *Tail) String() string {
	b := t.Bytes()
	if d := t.Dropped(); d > 0 {
		return fmt.Sprintf("[tick: %d earlier bytes truncated]\n", d) + string(b)
	}
	return string(b)
}
