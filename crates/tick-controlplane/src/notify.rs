//! Alert delivery: webhook and Slack payloads, retry with backoff and full jitter, routing by
//! the `alert=` annotation, and a bounded asynchronous queue.
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tick_api::{Alert, JobSpec};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// A boxed, sendable future.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Whether a notification opens or resolves an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Event {
    Opened,
    Resolved,
}

/// One alert state change to deliver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub event: Event,
    pub alert: Alert,
    pub job: JobSpec,
}

impl Notification {
    /// A one-line human summary.
    pub fn text(&self) -> String {
        let name = if self.job.name.is_empty() {
            &self.job.id
        } else {
            &self.job.name
        };
        let place = if self.job.host.is_empty() {
            String::new()
        } else {
            format!(" on {}", self.job.host)
        };
        let kind = crate::kind_str(self.alert.kind);
        match self.event {
            Event::Resolved => format!("RESOLVED [{kind}] {name}{place}"),
            Event::Opened => format!("ALERT [{kind}] {name}{place}: {}", self.alert.message),
        }
    }
}

/// A delivery failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NotifyError(pub String);

/// Delivers alert notifications.
pub trait Notifier: Send + Sync {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>>;
}

/// Drops notifications.
#[derive(Debug, Clone, Copy, Default)]
pub struct NopNotifier;

impl Notifier for NopNotifier {
    fn notify<'a>(&'a self, _n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(async { Ok(()) })
    }
}

/// The outcome of one failed attempt inside [`Retry::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    /// Must not be retried (e.g. HTTP 4xx other than 429).
    Permanent(String),
    /// May succeed later (network error, 429, 5xx).
    Transient(String),
}

/// Cancellation reported by a [`SleepFn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("context canceled")]
pub struct Cancelled;

/// Waits `d` or until the token is cancelled.
pub type SleepFn = Arc<
    dyn Fn(Duration, CancellationToken) -> BoxFuture<'static, Result<(), Cancelled>> + Send + Sync,
>;
/// Returns a float in `[0, 1)` for jitter.
pub type RandFn = Arc<dyn Fn() -> f64 + Send + Sync>;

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

/// Exponential backoff with full jitter.
#[derive(Clone, Default)]
pub struct Retry {
    /// Total attempts (0 = 5).
    pub attempts: usize,
    /// First backoff ceiling (zero = 500ms).
    pub base: Duration,
    /// Backoff ceiling (zero = 30s).
    pub max: Duration,
    /// Test hook (None = timer).
    pub sleep: Option<SleepFn>,
    /// Test hook (None = thread RNG).
    pub rand: Option<RandFn>,
}

impl std::fmt::Debug for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Retry")
            .field("attempts", &self.attempts)
            .field("base", &self.base)
            .field("max", &self.max)
            .finish_non_exhaustive()
    }
}

/// Jittered backoff: uniform in `[0, min(max, base·2ⁿ))`.
pub(crate) fn jitter_backoff(base: Duration, max: Duration, n: usize, rnd: f64) -> Duration {
    let mut ceil = base;
    let mut i = 0;
    while i < n && ceil < max {
        ceil = ceil.saturating_mul(2);
        i += 1;
    }
    ceil.min(max).mul_f64(rnd.clamp(0.0, 1.0))
}

impl Retry {
    /// The jittered wait before retry number `n` (0-based).
    pub fn backoff(&self, n: usize) -> Duration {
        let base = if self.base.is_zero() {
            Duration::from_millis(500)
        } else {
            self.base
        };
        let max = if self.max.is_zero() {
            Duration::from_secs(30)
        } else {
            self.max
        };
        let rnd = self.rand.as_ref().map_or_else(rand::random::<f64>, |r| r());
        jitter_backoff(base, max, n, rnd)
    }

    /// Calls `f` until it succeeds, fails permanently, attempts run out, or `cancel` fires.
    pub async fn run<F, Fut>(&self, cancel: &CancellationToken, mut f: F) -> Result<(), NotifyError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<(), Attempt>>,
    {
        let attempts = if self.attempts == 0 { 5 } else { self.attempts };
        let mut last = String::new();
        for i in 0..attempts {
            match f().await {
                Ok(()) => return Ok(()),
                Err(Attempt::Permanent(e)) => return Err(NotifyError(e)),
                Err(Attempt::Transient(e)) => last = e,
            }
            if i == attempts - 1 {
                break;
            }
            let wait = self.backoff(i);
            let slept = match &self.sleep {
                Some(s) => s(wait, cancel.clone()).await,
                None => sleep_cancellable(wait, cancel.clone()).await,
            };
            if let Err(e) = slept {
                return Err(NotifyError(format!("{last}\n{e}")));
            }
        }
        Err(NotifyError(format!("after {attempts} attempts: {last}")))
    }
}

fn default_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent("tickd")
        .build()
        .unwrap_or_default()
}

/// POSTs `body` as JSON: 2xx ok, 429/5xx/network transient, other statuses permanent.
async fn post_json<T: Serialize + ?Sized>(
    c: &reqwest::Client,
    url: &str,
    body: &T,
) -> Result<(), Attempt> {
    let b = serde_json::to_vec(body).map_err(|e| Attempt::Permanent(e.to_string()))?;
    let resp = c
        .post(url)
        .header("Content-Type", "application/json")
        .header("User-Agent", "tickd")
        .body(b)
        .send()
        .await
        .map_err(|e| {
            if e.is_builder() {
                Attempt::Permanent(e.to_string())
            } else {
                Attempt::Transient(e.to_string())
            }
        })?;
    let status = resp.status();
    let snippet = read_snippet(resp, 512).await;
    if status.is_success() {
        return Ok(());
    }
    let msg = format!("webhook: HTTP {}: {}", status.as_u16(), snippet.trim());
    if status.as_u16() == 429 || status.is_server_error() {
        return Err(Attempt::Transient(msg));
    }
    Err(Attempt::Permanent(msg))
}

/// Reads at most `n` bytes of a response body, lossily as UTF-8.
pub(crate) async fn read_snippet(mut resp: reqwest::Response, n: usize) -> String {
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

/// The generic webhook body: the notification plus a `text` summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookPayload {
    #[serde(flatten)]
    pub notification: Notification,
    pub text: String,
}

/// POSTs [`WebhookPayload`] JSON to a URL.
#[derive(Debug, Clone)]
pub struct WebhookNotifier {
    pub url: String,
    pub client: reqwest::Client,
    pub retry: Retry,
}

impl WebhookNotifier {
    /// A notifier for `url` with default client and retry policy.
    pub fn new(url: impl Into<String>) -> Self {
        WebhookNotifier {
            url: url.into(),
            client: default_client(),
            retry: Retry::default(),
        }
    }
}

impl Notifier for WebhookNotifier {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(async move {
            let p = WebhookPayload {
                notification: n.clone(),
                text: n.text(),
            };
            let never = CancellationToken::new();
            self.retry
                .run(&never, || post_json(&self.client, &self.url, &p))
                .await
        })
    }
}

/// A Slack-compatible incoming-webhook body.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SlackPayload {
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub channel: String,
}

/// Posts Slack incoming-webhook payloads (`{"text", "channel"}`) to a URL.
#[derive(Debug, Clone)]
pub struct SlackNotifier {
    pub url: String,
    /// Default channel; "" lets the webhook's own channel apply.
    pub channel: String,
    pub client: reqwest::Client,
    pub retry: Retry,
}

impl SlackNotifier {
    /// A notifier for `url` posting to `channel` by default.
    pub fn new(url: impl Into<String>, channel: impl Into<String>) -> Self {
        SlackNotifier {
            url: url.into(),
            channel: channel.into(),
            client: default_client(),
            retry: Retry::default(),
        }
    }

    /// Posts `n` to `channel` ("" = webhook default).
    pub async fn notify_channel(&self, n: &Notification, channel: &str) -> Result<(), NotifyError> {
        let prefix = match n.event {
            Event::Resolved => ":white_check_mark: ",
            Event::Opened => ":rotating_light: ",
        };
        let p = SlackPayload {
            text: format!("{prefix}{}", n.text()),
            channel: channel.into(),
        };
        let never = CancellationToken::new();
        self.retry
            .run(&never, || post_json(&self.client, &self.url, &p))
            .await
    }
}

impl Notifier for SlackNotifier {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(self.notify_channel(n, &self.channel))
    }
}

/// Picks destinations per job from the `alert` annotation, else `default`.
///
/// Route syntax (comma-separated): `webhook`, `slack` (default channel), `slack:#chan`, `none`.
/// Destinations are configured server-side only, so agents cannot point tickd at arbitrary URLs.
#[derive(Clone, Default)]
pub struct Router {
    /// None: `webhook` routes fail.
    pub webhook: Option<Arc<dyn Notifier>>,
    /// None: `slack` routes fail.
    pub slack: Option<SlackNotifier>,
    /// Routes for jobs without an `alert=` annotation, e.g. `webhook,slack`.
    pub default: String,
}

impl Router {
    /// The parsed routes for a job.
    pub fn routes(&self, j: &JobSpec) -> Vec<String> {
        let spec = j
            .annotations
            .get(tick_api::annotations::ALERT)
            .unwrap_or(&self.default);
        spec.split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect()
    }

    async fn deliver(&self, n: &Notification) -> Result<(), NotifyError> {
        let mut errs = Vec::new();
        for route in self.routes(&n.job) {
            let (kind, arg) = route.split_once(':').unwrap_or((&route, ""));
            let res = match kind {
                "none" => continue,
                "webhook" => match &self.webhook {
                    None => Err(NotifyError("no webhook configured".into())),
                    Some(w) => w.notify(n).await,
                },
                "slack" => match &self.slack {
                    None => Err(NotifyError("no slack webhook configured".into())),
                    Some(s) => {
                        let ch = if arg.is_empty() {
                            s.channel.as_str()
                        } else {
                            arg
                        };
                        s.notify_channel(n, ch).await
                    }
                },
                _ => Err(NotifyError(format!(
                    "unknown alert route {}",
                    crate::duration::go_quote(&route)
                ))),
            };
            if let Err(e) = res {
                errs.push(format!("route {route}: {e}"));
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(NotifyError(errs.join("\n")))
        }
    }
}

impl Notifier for Router {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(self.deliver(n))
    }
}

/// [`AsyncNotifier::close`] gave up waiting; in-flight and queued deliveries were cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("notifier close: deadline exceeded; pending notifications dropped")]
pub struct CloseTimeout;

/// Queues notifications on a bounded channel and delivers them on a background task, so
/// retries never block ingest or evaluation. [`AsyncNotifier::close`] drains the queue.
pub struct AsyncNotifier {
    tx: Mutex<Option<mpsc::Sender<Notification>>>,
    worker: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    cancel: CancellationToken,
}

impl AsyncNotifier {
    /// Starts a worker delivering to `next` with a queue of `buf` (at least 1) notifications.
    /// Must be called inside a tokio runtime.
    pub fn new(next: Arc<dyn Notifier>, buf: usize) -> Self {
        let (tx, mut rx) = mpsc::channel::<Notification>(buf.max(1));
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let worker = tokio::spawn(async move {
            while let Some(n) = rx.recv().await {
                let res = tokio::select! {
                    _ = token.cancelled() => Err(NotifyError("context canceled".into())),
                    r = next.notify(&n) => r,
                };
                if let Err(e) = res {
                    tracing::error!(job = %n.job.id, kind = crate::kind_str(n.alert.kind), event = ?n.event, err = %e, "alert delivery failed");
                }
            }
        });
        AsyncNotifier {
            tx: Mutex::new(Some(tx)),
            worker: tokio::sync::Mutex::new(Some(worker)),
            cancel,
        }
    }

    /// Stops accepting notifications and waits up to `timeout` for queued ones, after which
    /// in-flight retries are cancelled and the rest of the queue is dropped.
    pub async fn close(&self, timeout: Duration) -> Result<(), CloseTimeout> {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut worker = self.worker.lock().await;
        let Some(mut handle) = worker.take() else {
            return Ok(());
        };
        let res = match tokio::time::timeout(timeout, &mut handle).await {
            Ok(_) => Ok(()),
            Err(_) => {
                self.cancel.cancel();
                let _ = handle.await;
                Err(CloseTimeout)
            }
        };
        self.cancel.cancel();
        res
    }
}

impl Notifier for AsyncNotifier {
    /// Enqueues `n`; fails if the queue is full or closed (the alert stays in the store).
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        let res = match self.tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            None => Err(NotifyError("notifier closed".into())),
            Some(tx) => tx.try_send(n.clone()).map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => NotifyError("notification queue full".into()),
                mpsc::error::TrySendError::Closed(_) => NotifyError("notifier closed".into()),
            }),
        };
        Box::pin(async move { res })
    }
}

#[cfg(test)]
#[path = "notify_tests.rs"]
mod tests;
