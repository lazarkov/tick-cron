//! The agent-side client for tickd. It batches [`RunEvent`]s, pushes the job inventory,
//! retries with exponential backoff and full jitter, and spools to a directory of JSONL files
//! when the control plane is unreachable, draining it (oldest first) on reconnect.
//! Port of the Go package `tick/internal/uplink`.
//!
//! It only makes outbound HTTP(S) requests; nothing listens.
//!
//! Async use: [`Client`] (cheap to clone). Sync use: [`BlockingClient`], which owns a small
//! tokio runtime on its own thread.
//!
//! Response handling: 2xx delivered; 400/404/409/413/422 dropped (retrying cannot help);
//! 401/403 spooled without retrying (a token is being fixed); anything else (network, 429,
//! 5xx) retried, then spooled.
#![forbid(unsafe_code)]

use jiff::Timestamp;
use std::fs;
use std::future::Future;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tick_api::{JobSpec, RunEvent};
use tokio::sync::Notify;

mod blocking;
pub mod helper;
pub use blocking::BlockingClient;
pub use tokio_util::sync::CancellationToken;

/// Events per `POST /v1/runs` (default).
pub const DEFAULT_BATCH_SIZE: usize = 100;
/// In-memory events before they are spilled to disk (default).
pub const DEFAULT_MAX_BUFFER: usize = 1000;
/// Spool size beyond which the oldest files are dropped (default, 64 MiB).
pub const DEFAULT_MAX_SPOOL_BYTES: u64 = 64 << 20;
/// Attempts per request, including the first (default).
pub const DEFAULT_ATTEMPTS: usize = 4;
/// First backoff ceiling (default).
pub const DEFAULT_BASE_BACKOFF: Duration = Duration::from_secs(1);
/// Backoff ceiling (default).
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(60);

const INVENTORY_FILE: &str = "inventory.json";
/// The largest spool file (inventory or batch of runs) ever read back.
const MAX_SPOOL_FILE: u64 = 64 << 20;
const RUNS_PREFIX: &str = "runs-";
const RUNS_SUFFIX: &str = ".jsonl";

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Waits `d`, or fails with [`Cancelled`] when the token fires first.
pub type SleepFn = Arc<
    dyn Fn(Duration, CancellationToken) -> BoxFuture<'static, Result<(), Cancelled>> + Send + Sync,
>;
/// Returns a float in `[0, 1)` for jitter.
pub type RandFn = Arc<dyn Fn() -> f64 + Send + Sync>;
/// A time source (names spool files).
pub type NowFn = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// Cancellation reported by a [`SleepFn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("context canceled")]
pub struct Cancelled;

/// An uplink failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The data could not be delivered now but is safe in the spool.
    #[error("uplink: control plane unreachable, spooled for later delivery: {0}")]
    Spooled(String),
    /// The control plane rejected the request for good (400/404/409/413/422); not spooled.
    #[error("uplink: rejected by control plane: {0}")]
    Rejected(String),
    /// Invalid [`Config`].
    #[error("uplink: {0}")]
    Config(String),
    /// The spool directory could not be read or written; the data is not safe.
    #[error("uplink: spool: {0}")]
    Spool(String),
}

impl Error {
    /// Whether the data is safe in the spool.
    pub fn is_spooled(&self) -> bool {
        matches!(self, Error::Spooled(_))
    }
}

fn spool_err(e: impl std::fmt::Display) -> Error {
    Error::Spool(e.to_string())
}

/// Configures a [`Client`]. `url`, `host`, `token` and `spool_dir` are required; zero values
/// take the defaults.
#[derive(Clone, Default)]
pub struct Config {
    /// tickd base URL, e.g. `https://tick.example.com`.
    pub url: String,
    /// This host's name, as known to tickd.
    pub host: String,
    /// Per-host bearer token.
    pub token: String,
    /// Created if missing (0700).
    pub spool_dir: PathBuf,
    /// Events per `POST /v1/runs`.
    pub batch_size: usize,
    /// In-memory events before they are spilled to disk.
    pub max_buffer: usize,
    /// Oldest spool files are dropped beyond this.
    pub max_spool_bytes: u64,
    /// Per request, including the first.
    pub attempts: usize,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    /// None: rustls client with a 30s timeout.
    pub http_client: Option<reqwest::Client>,
    /// Test hooks.
    pub sleep: Option<SleepFn>,
    pub rand: Option<RandFn>,
    pub now: Option<NowFn>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("url", &self.url)
            .field("host", &self.host)
            .field("spool_dir", &self.spool_dir)
            .field("batch_size", &self.batch_size)
            .field("max_buffer", &self.max_buffer)
            .field("max_spool_bytes", &self.max_spool_bytes)
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

struct Inner {
    url: String,
    host: String,
    token: String,
    spool_dir: PathBuf,
    batch_size: usize,
    max_buffer: usize,
    max_spool_bytes: u64,
    attempts: usize,
    base_backoff: Duration,
    max_backoff: Duration,
    http: reqwest::Client,
    sleep: SleepFn,
    rand: RandFn,
    now: NowFn,

    buf: Mutex<Vec<RunEvent>>,
    kick: Notify,
    op: tokio::sync::Mutex<()>, // serialises delivery (flush, push_inventory, drain)
    seq: Mutex<u64>,            // guards spool writes; never held across network I/O
}

/// The tickd client. Cheap to clone; clones share the buffer and spool.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

/// The default [`SleepFn`]: a timer raced against the token.
pub fn sleep_cancellable(
    d: Duration,
    cancel: CancellationToken,
) -> BoxFuture<'static, Result<(), Cancelled>> {
    Box::pin(async move {
        tokio::select! {
            _ = cancel.cancelled() => Err(Cancelled),
            _ = tokio::time::sleep(d) => Ok(()),
        }
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Go's `url.PathEscape`: escapes everything but unreserved characters and `$&+,;=:@`.
fn path_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~$&+,;=:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Why one request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SendErr {
    /// Rejected for good: retrying cannot help.
    Permanent(String),
    /// Network, 5xx, 429, or 401/403 while a token is being fixed.
    Transient(String),
}

impl std::fmt::Display for SendErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendErr::Permanent(e) | SendErr::Transient(e) => f.write_str(e),
        }
    }
}

/// Whether `u` names this machine: `localhost` or a loopback address, as parsed.
fn is_loopback(u: &reqwest::Url) -> bool {
    let Some(h) = u.host_str() else { return false };
    h.eq_ignore_ascii_case("localhost")
        || h.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Client {
    /// Validates `cfg`, applies defaults and prepares the spool directory.
    pub fn new(cfg: Config) -> Result<Client, Error> {
        if cfg.url.is_empty()
            || cfg.host.is_empty()
            || cfg.token.is_empty()
            || cfg.spool_dir.as_os_str().is_empty()
        {
            return Err(Error::Config(
                "URL, Host, Token and SpoolDir are required".into(),
            ));
        }
        let base = cfg.url.trim_end_matches('/').to_string();
        match reqwest::Url::parse(&base) {
            Ok(u)
                if matches!(u.scheme(), "http" | "https")
                    && u.host_str().is_some_and(|h| !h.is_empty()) =>
            {
                // Decided on the URL as the client will use it, not on its spelling: the
                // token must never cross the network unencrypted.
                if u.scheme() == "http" && !is_loopback(&u) {
                    return Err(Error::Config(format!(
                        "refusing plain http to {:?}: the host token would travel unencrypted; \
                         use https (http only to this machine)",
                        u.host_str().unwrap_or("")
                    )));
                }
            }
            _ => return Err(Error::Config(format!("invalid URL {:?}", cfg.url))),
        }
        let nz = |v: usize, d: usize| if v == 0 { d } else { v };
        let nzd = |v: Duration, d: Duration| if v.is_zero() { d } else { v };
        let http = match cfg.http_client {
            Some(c) => c,
            // No redirects: one could move the token to another host or to plain http.
            None => reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .user_agent("tick-agent")
                .build()
                .map_err(|e| Error::Config(e.to_string()))?,
        };
        create_spool_dir(&cfg.spool_dir).map_err(|e| spool_err(format!("spool dir: {e}")))?;
        Ok(Client {
            inner: Arc::new(Inner {
                url: base,
                host: cfg.host,
                token: cfg.token,
                spool_dir: cfg.spool_dir,
                batch_size: nz(cfg.batch_size, DEFAULT_BATCH_SIZE),
                max_buffer: nz(cfg.max_buffer, DEFAULT_MAX_BUFFER),
                max_spool_bytes: if cfg.max_spool_bytes == 0 {
                    DEFAULT_MAX_SPOOL_BYTES
                } else {
                    cfg.max_spool_bytes
                },
                attempts: nz(cfg.attempts, DEFAULT_ATTEMPTS),
                base_backoff: nzd(cfg.base_backoff, DEFAULT_BASE_BACKOFF),
                max_backoff: nzd(cfg.max_backoff, DEFAULT_MAX_BACKOFF),
                http,
                sleep: cfg.sleep.unwrap_or_else(|| Arc::new(sleep_cancellable)),
                rand: cfg.rand.unwrap_or_else(|| Arc::new(rand::random::<f64>)),
                now: cfg.now.unwrap_or_else(|| Arc::new(Timestamp::now)),
                buf: Mutex::new(Vec::new()),
                kick: Notify::new(),
                op: tokio::sync::Mutex::new(()),
                seq: Mutex::new(0),
            }),
        })
    }

    /// Buffers one event for the next flush. See [`Client::enqueue_all`].
    pub fn enqueue(&self, ev: RunEvent) {
        self.enqueue_all(vec![ev]);
    }

    /// Buffers events for the next flush. Past `max_buffer` the buffer is spilled to the spool
    /// so memory stays bounded while offline; a full batch wakes [`Client::run`].
    /// Never makes a network request.
    pub fn enqueue_all(&self, evs: Vec<RunEvent>) {
        let c = &self.inner;
        let (n, spill) = {
            let mut buf = lock(&c.buf);
            buf.extend(evs);
            let n = buf.len();
            (n, (n > c.max_buffer).then(|| std::mem::take(&mut *buf)))
        };
        if let Some(spill) = spill
            && let Err(e) = self.spool_events(&spill)
        {
            tracing::error!(events = spill.len(), err = %e, "uplink: spill to spool failed; events lost");
        }
        if n >= c.batch_size {
            c.kick.notify_one();
        }
    }

    fn take_buffer(&self) -> Vec<RunEvent> {
        std::mem::take(&mut *lock(&self.inner.buf))
    }

    /// Delivers buffered events and anything spooled. On a delivery failure the undelivered
    /// events are spooled and the error is [`Error::Spooled`].
    pub async fn flush(&self) -> Result<(), Error> {
        self.flush_cancellable(&CancellationToken::new()).await
    }

    /// [`Client::flush`] that gives up (spooling) when `cancel` fires.
    pub async fn flush_cancellable(&self, cancel: &CancellationToken) -> Result<(), Error> {
        let c = &self.inner;
        let _op = c.op.lock().await;
        let evs = self.take_buffer();
        let pending = self.spool_files()?;
        if !pending.is_empty() || c.spool_dir.join(INVENTORY_FILE).exists() {
            // Keep order: older spooled events go first, so new ones join the queue on disk.
            self.spool_events(&evs)?;
            return self.drain(cancel).await;
        }
        for start in (0..evs.len()).step_by(c.batch_size) {
            let end = (start + c.batch_size).min(evs.len());
            match self.send_runs(&evs[start..end], cancel).await {
                Ok(()) => {}
                Err(SendErr::Permanent(e)) => {
                    tracing::error!(events = end - start, err = %e, "uplink: batch rejected by control plane; dropped");
                }
                Err(SendErr::Transient(e)) => {
                    self.spool_events(&evs[start..])
                        .map_err(|se| spool_err(format!("{e}; {se}")))?;
                    return Err(Error::Spooled(e));
                }
            }
        }
        Ok(())
    }

    /// Replaces this host's job inventory on tickd. If tickd is unreachable the inventory is
    /// spooled (latest wins) and the error is [`Error::Spooled`].
    pub async fn push_inventory(&self, jobs: Vec<JobSpec>) -> Result<(), Error> {
        self.push_inventory_cancellable(jobs, &CancellationToken::new())
            .await
    }

    /// [`Client::push_inventory`] that gives up (spooling the inventory) when `cancel` fires.
    pub async fn push_inventory_cancellable(
        &self,
        jobs: Vec<JobSpec>,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let c = &self.inner;
        let _op = c.op.lock().await;
        let path = c.spool_dir.join(INVENTORY_FILE);
        match self.send_inventory(&jobs, cancel).await {
            Ok(()) => {
                if let Err(e) = fs::remove_file(&path)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    tracing::warn!(err = %e, "uplink: removing stale spooled inventory");
                }
                Ok(())
            }
            Err(SendErr::Permanent(e)) => Err(Error::Rejected(e)),
            Err(SendErr::Transient(e)) => {
                let b = serde_json::to_vec(&jobs).map_err(spool_err)?;
                write_atomic(&path, &b).map_err(|we| spool_err(format!("{e}; {we}")))?;
                Err(Error::Spooled(e))
            }
        }
    }

    /// Flushes every `interval` (and as soon as a full batch is buffered) until `cancel`
    /// fires, then spools whatever is still buffered so nothing is lost across restarts.
    pub async fn run(&self, interval: Duration, cancel: CancellationToken) {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let evs = self.take_buffer();
                    if let Err(e) = self.spool_events(&evs) {
                        tracing::error!(events = evs.len(), err = %e, "uplink: final spool failed; events lost");
                    }
                    return;
                }
                _ = tick.tick() => {}
                _ = self.inner.kick.notified() => {}
            }
            if let Err(e) = self.flush_cancellable(&cancel).await
                && !cancel.is_cancelled()
            {
                tracing::warn!(err = %e, "uplink: flush");
            }
        }
    }

    /// The number of events waiting in the spool on disk.
    pub fn pending(&self) -> Result<usize, Error> {
        let mut n = 0;
        for f in self.spool_files()? {
            match read_spool(&f) {
                Ok((evs, _)) => n += evs.len(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {} // drained or dropped meanwhile
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {} // dropped by the next drain
                Err(e) => return Err(spool_err(e)),
            }
        }
        Ok(n)
    }

    // ---- spool ----

    fn spool_files(&self) -> Result<Vec<PathBuf>, Error> {
        let mut out = Vec::new();
        for e in fs::read_dir(&self.inner.spool_dir).map_err(spool_err)? {
            let e = e.map_err(spool_err)?;
            let name = e.file_name().to_string_lossy().into_owned();
            let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
            if is_file && name.starts_with(RUNS_PREFIX) && name.ends_with(RUNS_SUFFIX) {
                out.push(e.path());
            }
        }
        out.sort(); // names embed a zero-padded timestamp + sequence
        Ok(out)
    }

    /// Writes `evs` as one new JSONL file (atomically), then enforces `max_spool_bytes`.
    fn spool_events(&self, evs: &[RunEvent]) -> Result<(), Error> {
        if evs.is_empty() {
            return Ok(());
        }
        let c = &self.inner;
        let mut seq = lock(&c.seq);
        let b = encode_jsonl(evs)?;
        *seq += 1;
        let nanos = (c.now)().as_nanosecond().max(0);
        let name = format!(
            "{RUNS_PREFIX}{nanos:020}-{:06}{RUNS_SUFFIX}",
            *seq % 1_000_000
        );
        write_atomic(&c.spool_dir.join(name), &b).map_err(spool_err)?;
        self.enforce_cap()
    }

    fn enforce_cap(&self) -> Result<(), Error> {
        let files = self.spool_files()?;
        let sizes: Vec<u64> = files
            .iter()
            .map(|f| fs::symlink_metadata(f).map(|m| m.len()).unwrap_or(0))
            .collect();
        let mut total: u64 = sizes.iter().sum();
        // Never drop the newest file.
        for (f, size) in files.iter().zip(&sizes).take(files.len().saturating_sub(1)) {
            if total <= self.inner.max_spool_bytes {
                break;
            }
            if let Err(e) = fs::remove_file(f)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(spool_err(e));
            }
            total -= size;
            let file = f
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            tracing::error!(
                file,
                bytes = size,
                "uplink: spool over capacity; dropped oldest file"
            );
        }
        Ok(())
    }

    /// Delivers the spooled inventory, then spool files oldest first. Caller holds `op`.
    async fn drain(&self, cancel: &CancellationToken) -> Result<(), Error> {
        let c = &self.inner;
        let inv = c.spool_dir.join(INVENTORY_FILE);
        let spooled = read_spool_file(&inv);
        if let Err(e) = &spooled
            && e.kind() == io::ErrorKind::InvalidData
        {
            tracing::error!(err = %e, "uplink: unusable spooled inventory; dropped");
            let _ = fs::remove_file(&inv);
        }
        if let Ok(b) = spooled {
            match serde_json::from_slice::<Vec<JobSpec>>(&b) {
                Err(e) => {
                    tracing::error!(err = %e, "uplink: corrupt spooled inventory; dropped");
                    let _ = fs::remove_file(&inv);
                }
                Ok(jobs) => match self.send_inventory(&jobs, cancel).await {
                    Err(SendErr::Transient(e)) => return Err(Error::Spooled(e)),
                    res => {
                        if let Err(e) = res {
                            tracing::error!(err = %e, "uplink: spooled inventory rejected; dropped");
                        }
                        let _ = fs::remove_file(&inv);
                    }
                },
            }
        }
        for path in self.spool_files()? {
            let (evs, bad) = match read_spool(&path) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue, // dropped by the cap meanwhile
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    let file = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    tracing::error!(file, err = %e, "uplink: unusable spool file; dropped");
                    let _ = fs::remove_file(&path);
                    continue;
                }
                Err(e) => return Err(spool_err(e)),
            };
            if bad > 0 {
                let file = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                tracing::error!(file, lines = bad, "uplink: skipped corrupt spool lines");
            }
            for start in (0..evs.len()).step_by(c.batch_size) {
                let end = (start + c.batch_size).min(evs.len());
                match self.send_runs(&evs[start..end], cancel).await {
                    Ok(()) => {}
                    Err(SendErr::Permanent(e)) => {
                        tracing::error!(events = end - start, err = %e, "uplink: spooled batch rejected; dropped");
                    }
                    Err(SendErr::Transient(e)) => {
                        // Keep only what is still undelivered, so a reconnect does not resend delivered events.
                        if start > 0 {
                            let b = encode_jsonl(&evs[start..])?;
                            write_atomic(&path, &b)
                                .map_err(|re| spool_err(format!("{e}; {re}")))?;
                        }
                        return Err(Error::Spooled(e));
                    }
                }
            }
            if let Err(e) = fs::remove_file(&path)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(spool_err(e));
            }
        }
        Ok(())
    }

    // ---- HTTP ----

    async fn send_runs(&self, evs: &[RunEvent], cancel: &CancellationToken) -> Result<(), SendErr> {
        self.send(
            reqwest::Method::POST,
            "/v1/runs".into(),
            serde_json::to_vec(evs),
            cancel,
        )
        .await
    }

    async fn send_inventory(
        &self,
        jobs: &[JobSpec],
        cancel: &CancellationToken,
    ) -> Result<(), SendErr> {
        let path = format!("/v1/hosts/{}/jobs", path_escape(&self.inner.host));
        self.send(reqwest::Method::PUT, path, serde_json::to_vec(jobs), cancel)
            .await
    }

    /// Sends one JSON request with retries (see the crate docs for the status handling).
    async fn send(
        &self,
        method: reqwest::Method,
        path: String,
        body: serde_json::Result<Vec<u8>>,
        cancel: &CancellationToken,
    ) -> Result<(), SendErr> {
        let c = &self.inner;
        let body = body.map_err(|e| SendErr::Permanent(e.to_string()))?;
        let url = format!("{}{path}", c.url); // path segments are already escaped
        let mut last = String::new();
        for i in 0..c.attempts {
            if i > 0
                && let Err(e) = (c.sleep)(self.backoff(i - 1), cancel.clone()).await
            {
                return Err(SendErr::Transient(format!("{last}\n{e}")));
            }
            match self.once(method.clone(), &url, body.clone(), cancel).await {
                Ok(()) => return Ok(()),
                Err(Attempt::Status(code, msg)) => match code {
                    400 | 404 | 409 | 413 | 422 => return Err(SendErr::Permanent(msg)),
                    401 | 403 => return Err(SendErr::Transient(msg)), // no point hammering
                    _ => last = msg,
                },
                Err(Attempt::Other(msg)) => last = msg,
            }
            if cancel.is_cancelled() {
                return Err(SendErr::Transient(format!("{last}\n{Cancelled}")));
            }
        }
        Err(SendErr::Transient(last))
    }

    async fn once(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<(), Attempt> {
        let c = &self.inner;
        let req = c
            .http
            .request(method, url)
            .bearer_auth(&c.token)
            .header("Content-Type", "application/json")
            .header("User-Agent", "tick-agent")
            .body(body);
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(Attempt::Other(Cancelled.to_string())),
            r = req.send() => r.map_err(|e| Attempt::Other(e.to_string()))?,
        };
        let status = resp.status();
        let snippet = read_snippet(resp, 512).await;
        if status.is_success() {
            return Ok(());
        }
        Err(Attempt::Status(
            status.as_u16(),
            format!("tickd: HTTP {}: {}", status.as_u16(), snippet.trim()),
        ))
    }

    /// Full-jitter wait for retry `n` (0-based): uniform in `[0, min(max, base·2ⁿ))`.
    fn backoff(&self, n: usize) -> Duration {
        let c = &self.inner;
        let mut ceil = c.base_backoff;
        let mut i = 0;
        while i < n && ceil < c.max_backoff {
            ceil = ceil.saturating_mul(2);
            i += 1;
        }
        ceil.min(c.max_backoff).mul_f64((c.rand)().clamp(0.0, 1.0))
    }
}

enum Attempt {
    Status(u16, String),
    Other(String),
}

async fn read_snippet(mut resp: reqwest::Response, n: usize) -> String {
    let mut buf = Vec::new();
    while buf.len() < n {
        match resp.chunk().await {
            Ok(Some(c)) => buf.extend_from_slice(&c),
            _ => break,
        }
    }
    buf.truncate(n);
    String::from_utf8_lossy(&buf).into_owned()
}

fn create_spool_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

fn encode_jsonl(evs: &[RunEvent]) -> Result<Vec<u8>, Error> {
    let mut b = Vec::new();
    for ev in evs {
        serde_json::to_writer(&mut b, ev).map_err(spool_err)?;
        b.push(b'\n');
    }
    Ok(b)
}

/// Reads a spool file the way a process that may run as root must read a directory another
/// account may have written to: never through a symlink, only a regular file with one link (a
/// FIFO would block, a device or a hard link to some other file could feed anything), and at
/// most [`MAX_SPOOL_FILE`] bytes. Those refusals are `InvalidData` (the file is dropped).
fn read_spool_file(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read as _;
    let invalid = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {why}", path.display()),
        )
    };
    let mut o = fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut o,
        libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    );
    let f = match o.open(path) {
        Ok(f) => f,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(invalid("a symbolic link")),
        Err(e) => return Err(e),
    };
    let md = f.metadata()?;
    if !md.is_file() {
        return Err(invalid("not a regular file"));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&md) != 1 {
        return Err(invalid("has other links"));
    }
    if md.len() > MAX_SPOOL_FILE {
        return Err(invalid("too large"));
    }
    let mut b = Vec::new();
    f.take(MAX_SPOOL_FILE + 1).read_to_end(&mut b)?;
    if b.len() as u64 > MAX_SPOOL_FILE {
        return Err(invalid("too large"));
    }
    Ok(b)
}

/// Parses a JSONL spool file, skipping (and counting) corrupt lines.
fn read_spool(path: &Path) -> io::Result<(Vec<RunEvent>, usize)> {
    let data = read_spool_file(path)?;
    let (mut out, mut bad) = (Vec::new(), 0);
    for line in data.split(|b| *b == b'\n') {
        let line = line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<RunEvent>(line) {
            Ok(ev) => out.push(ev),
            Err(_) => bad += 1,
        }
    }
    Ok((out, bad))
}

/// Writes via a temp file + fsync + rename so readers never see a partial file.
fn write_atomic(path: &Path, b: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(".tmp-{:016x}", rand::random::<u64>()));
    let res = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(b)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests;
