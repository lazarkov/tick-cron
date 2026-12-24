//! A capped output buffer that keeps the end of a stream.
use std::sync::Mutex;

#[derive(Default)]
struct Ring {
    buf: Vec<u8>, // ring storage, len <= max
    start: usize, // index of the oldest byte once full
    total: u64,
    dropped: u64,
}

/// Keeps only the last `max` bytes written (a ring buffer), counting what it dropped.
/// It is safe for concurrent use.
pub struct Tail {
    max: usize,
    ring: Mutex<Ring>,
}

impl Tail {
    /// A tail keeping at most `max` bytes (`0` means [`crate::DEFAULT_MAX_OUTPUT`]).
    pub fn new(max: usize) -> Tail {
        let max = if max == 0 {
            crate::DEFAULT_MAX_OUTPUT
        } else {
            max
        };
        Tail {
            max,
            ring: Mutex::new(Ring::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Appends `p`; it never fails.
    pub fn write(&self, p: &[u8]) {
        let mut t = self.lock();
        t.total += p.len() as u64;
        if p.len() > self.max {
            // Only the end of p can survive.
            t.dropped += (t.buf.len() + p.len() - self.max) as u64;
            t.buf.clear();
            t.buf.extend_from_slice(&p[p.len() - self.max..]);
            t.start = 0;
            return;
        }
        let mut p = p;
        if t.buf.len() < self.max {
            let n = (self.max - t.buf.len()).min(p.len());
            t.buf.extend_from_slice(&p[..n]);
            p = &p[n..];
        }
        // Full: overwrite the oldest bytes, in at most two copies.
        while !p.is_empty() {
            let s = t.start;
            let n = (self.max - s).min(p.len());
            t.buf[s..s + n].copy_from_slice(&p[..n]);
            t.start = (s + n) % self.max;
            t.dropped += n as u64;
            p = &p[n..];
        }
    }

    /// The retained tail, in order.
    pub fn bytes(&self) -> Vec<u8> {
        let t = self.lock();
        let mut out = Vec::with_capacity(t.buf.len());
        out.extend_from_slice(&t.buf[t.start..]);
        out.extend_from_slice(&t.buf[..t.start]);
        out
    }

    /// The number of bytes ever written.
    pub fn total(&self) -> u64 {
        self.lock().total
    }

    /// The number of bytes discarded from the head.
    pub fn dropped(&self) -> u64 {
        self.lock().dropped
    }
}

impl std::fmt::Display for Tail {
    /// The tail (lossy UTF-8), prefixed with a marker line if anything was dropped.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let b = self.bytes();
        let d = self.dropped();
        if d > 0 {
            writeln!(f, "[tick: {d} earlier bytes truncated]")?;
        }
        f.write_str(&String::from_utf8_lossy(&b))
    }
}
