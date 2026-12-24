//! Alert delivery: webhook and Slack payloads (email and PagerDuty live in [`crate::email`] and
//! [`crate::pagerduty`]), retry with backoff and full jitter, routing by
//! the `alert=` annotation, and a bounded asynchronous queue.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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

pub(crate) fn default_client() -> reqwest::Client {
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
    post_json_as(c, url, body, "webhook").await
}

/// [`post_json`] with `what` naming the destination in error messages.
pub(crate) async fn post_json_as<T: Serialize + ?Sized>(
    c: &reqwest::Client,
    url: &str,
    body: &T,
    what: &str,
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
    let msg = format!("{what}: HTTP {}: {}", status.as_u16(), snippet.trim());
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

/// The generic webhook body: the notification (`event`, `alert`, `job`) plus a `text` summary
/// and, when tickd runs with `-public-url`, `url`: the job's page in the web UI. Consumers
/// should ignore fields they do not know; new ones are only ever added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookPayload {
    #[serde(flatten)]
    pub notification: Notification,
    pub text: String,
    /// `{public_url}/#job=<id>`; absent without `-public-url`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
}

/// POSTs [`WebhookPayload`] JSON to a URL.
#[derive(Debug, Clone)]
pub struct WebhookNotifier {
    pub url: String,
    /// Base URL of the tickd web UI for the payload's `url` ("" = none).
    pub public_url: String,
    pub client: reqwest::Client,
    pub retry: Retry,
}

impl WebhookNotifier {
    /// A notifier for `url` with default client and retry policy.
    pub fn new(url: impl Into<String>) -> Self {
        WebhookNotifier {
            url: url.into(),
            public_url: String::new(),
            client: default_client(),
            retry: Retry::default(),
        }
    }

    /// Adds job links under `public_url` (the tickd web UI) to payloads.
    pub fn with_public_url(mut self, public_url: &str) -> Self {
        self.public_url = public_url.trim_end_matches('/').into();
        self
    }

    /// The body posted for `n`.
    pub fn payload(&self, n: &Notification) -> WebhookPayload {
        WebhookPayload {
            notification: n.clone(),
            text: n.text(),
            url: crate::email::job_link(&self.public_url, &n.job.id),
        }
    }
}

impl Notifier for WebhookNotifier {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(async move {
            let p = self.payload(n);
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

/// Escapes Slack mrkdwn control characters so job output cannot inject links or mentions
/// such as `<!channel>`.
pub fn slack_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Posts Slack incoming-webhook payloads (`{"text", "channel"}`) to a URL.
#[derive(Debug, Clone)]
pub struct SlackNotifier {
    pub url: String,
    /// Default channel; "" lets the webhook's own channel apply.
    pub channel: String,
    /// Base URL of the tickd web UI for a "View in tickd" link ("" = none).
    pub public_url: String,
    pub client: reqwest::Client,
    pub retry: Retry,
}

impl SlackNotifier {
    /// A notifier for `url` posting to `channel` by default.
    pub fn new(url: impl Into<String>, channel: impl Into<String>) -> Self {
        SlackNotifier {
            url: url.into(),
            channel: channel.into(),
            public_url: String::new(),
            client: default_client(),
            retry: Retry::default(),
        }
    }

    /// Adds a link to the job's page under `public_url` (the tickd web UI) to messages.
    pub fn with_public_url(mut self, public_url: &str) -> Self {
        self.public_url = public_url.trim_end_matches('/').into();
        self
    }

    /// The body posted for `n` to `channel` ("" = webhook default).
    pub fn payload(&self, n: &Notification, channel: &str) -> SlackPayload {
        let prefix = match n.event {
            Event::Resolved => ":white_check_mark: ",
            Event::Opened => ":rotating_light: ",
        };
        let mut text = format!("{prefix}{}", slack_escape(&n.text()));
        let link = crate::email::job_link(&self.public_url, &n.job.id);
        if !link.is_empty() {
            text += &format!(" <{link}|View in tickd>");
        }
        SlackPayload {
            text,
            channel: channel.into(),
        }
    }

    /// Posts `n` to `channel` ("" = webhook default).
    pub async fn notify_channel(&self, n: &Notification, channel: &str) -> Result<(), NotifyError> {
        let p = self.payload(n, channel);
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

/// A destination defined in the `-destinations` file, routed as `kind:name`.
#[derive(Clone)]
pub struct NamedDestination {
    pub notifier: Arc<dyn Notifier>,
    /// What it reaches, without secrets (e.g. `2 recipients: a@x, b@y`), for the UI.
    pub description: String,
}

/// One route as the API and UI show it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RouteInfo {
    /// As written in `alert=`, e.g. `email:ops` or `slack:#ops`.
    pub route: String,
    pub kind: String,
    /// The destination name or Slack channel ("" for the kind's default destination).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub description: String,
}

/// How one job's alerts are routed: the `alert=` annotation resolved against the
/// configured destinations.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoutePlan {
    /// The job's `alert=` annotation; absent: the default route applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
    /// The server's default route.
    pub default: String,
    /// Where alerts are delivered (`none` included when it was asked for).
    pub routes: Vec<RouteInfo>,
    /// Routes that were rejected, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected: Vec<String>,
    /// Whether the default route was added because of rejected routes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
}

/// The configured destinations, for `GET /v1/destinations`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DestinationList {
    pub default: String,
    pub destinations: Vec<RouteInfo>,
}

/// What a resolved route delivers to.
enum Target<'a> {
    Skip,
    To(&'a dyn Notifier),
    Slack(&'a SlackNotifier, String),
}

/// Picks destinations per job from the `alert` annotation, else `default`.
///
/// Route syntax (comma-separated): `webhook`, `slack` (default channel), `slack:#chan` (or
/// `slack:@user`, default route only, see below), `email`, `pagerduty`, `none`, and `email:NAME`, `pagerduty:NAME`,
/// `webhook:NAME`, `slack:NAME` for destinations named in the `-destinations` file. URLs,
/// recipients and routing keys are configured server-side only, so agents cannot point tickd
/// at arbitrary URLs or addresses. A route that names an unknown or unconfigured destination
/// is rejected (and audited when the inventory is pushed); the job's other routes still
/// apply and the default route is added, so the alert is not lost.
///
/// Literal Slack targets (`slack:#chan`, `slack:@user`, and `slack:X` for X not a named
/// destination) are accepted only from the operator, i.e. in the server's default route
/// (`-alert-default`). In a job's `alert=` annotation, which the host's agent supplies, they
/// are rejected (and the default route applies), so a host token cannot post alerts with
/// its own text to channels or people of its choosing: name a `[slack.NAME]` destination
/// in the `-destinations` file instead.
#[derive(Clone, Default)]
pub struct Router {
    /// None: `webhook` routes fail.
    pub webhook: Option<Arc<dyn Notifier>>,
    /// None: `slack` routes fail.
    pub slack: Option<SlackNotifier>,
    /// None: `email` routes fail.
    pub email: Option<Arc<dyn Notifier>>,
    /// None: `pagerduty` routes fail.
    pub pagerduty: Option<Arc<dyn Notifier>>,
    /// Named destinations keyed by route, e.g. `email:ops`.
    pub named: BTreeMap<String, NamedDestination>,
    /// Routes for jobs without an `alert=` annotation, e.g. `webhook,slack`.
    pub default: String,
}

fn split_routes(spec: &str) -> Vec<String> {
    spec.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect()
}

impl Router {
    /// The parsed routes for a job, as written (see [`Router::plan`] for the resolved ones).
    pub fn routes(&self, j: &JobSpec) -> Vec<String> {
        split_routes(
            j.annotations
                .get(tick_api::annotations::ALERT)
                .unwrap_or(&self.default),
        )
    }

    fn names_of(&self, kind: &str) -> String {
        let prefix = format!("{kind}:");
        let names: Vec<&str> = self
            .named
            .keys()
            .filter_map(|k| k.strip_prefix(&prefix))
            .collect();
        if names.is_empty() {
            "none are configured".into()
        } else {
            format!("configured: {}", names.join(", "))
        }
    }

    /// Resolves one route. `operator` is false for routes from a job's `alert=` annotation,
    /// which may only name configured destinations, never a literal Slack channel or user.
    fn target(&self, route: &str, operator: bool) -> Result<(Target<'_>, RouteInfo), String> {
        let (kind, arg) = route.split_once(':').unwrap_or((route, ""));
        let info = |name: &str, description: String| RouteInfo {
            route: route.into(),
            kind: kind.into(),
            name: name.into(),
            description,
        };
        if let Some(d) = self.named.get(route) {
            return Ok((Target::To(&*d.notifier), info(arg, d.description.clone())));
        }
        let unset = |what: &str| Err(format!("no {what} configured"));
        match (kind, arg) {
            ("none", "") => Ok((Target::Skip, info("", "no alerts".into()))),
            ("webhook", "") => match &self.webhook {
                None => unset("webhook"),
                Some(w) => Ok((
                    Target::To(&**w),
                    info("", "the -webhook-url webhook".into()),
                )),
            },
            ("email", "") => match &self.email {
                None => unset("smtp server or -smtp-to recipients"),
                Some(e) => Ok((Target::To(&**e), info("", "the -smtp-to recipients".into()))),
            },
            ("pagerduty", "") => match &self.pagerduty {
                None => unset("pagerduty routing key"),
                Some(p) => Ok((
                    Target::To(&**p),
                    info("", "the default PagerDuty service".into()),
                )),
            },
            ("slack", ch)
                if !operator
                    && !ch.is_empty()
                    && (ch.starts_with(['#', '@'])
                        || !self.named.keys().any(|k| k.starts_with("slack:"))) =>
            {
                Err(format!(
                    "slack channel or user {} is not allowed in alert= (only the server's -alert-default may name one; define it as [slack.NAME] in -destinations and use slack:NAME; {})",
                    crate::duration::go_quote(ch),
                    self.names_of("slack")
                ))
            }
            ("slack", ch) => {
                let named_slack = self.named.keys().any(|k| k.starts_with("slack:"));
                let literal = ch.is_empty() || ch.starts_with(['#', '@']) || !named_slack;
                match &self.slack {
                    _ if !literal => Err(format!(
                        "unknown slack destination {} ({}; channels start with # or @)",
                        crate::duration::go_quote(ch),
                        self.names_of("slack")
                    )),
                    None => unset("slack webhook"),
                    Some(s) => {
                        let ch = if ch.is_empty() {
                            s.channel.as_str()
                        } else {
                            ch
                        };
                        let d = if ch.is_empty() {
                            "Slack, the webhook's channel".into()
                        } else {
                            format!("Slack channel {ch}")
                        };
                        Ok((Target::Slack(s, ch.to_string()), info(ch, d)))
                    }
                }
            }
            (k, name) if crate::destinations::KINDS.contains(&k) => Err(format!(
                "unknown {k} destination {} ({})",
                crate::duration::go_quote(name),
                self.names_of(k)
            )),
            _ => Err(format!(
                "unknown alert route {}",
                crate::duration::go_quote(route)
            )),
        }
    }

    /// Resolves `spec`, appending new routes to `out` and failures to `rejected`.
    fn resolve_into<'a>(
        &'a self,
        spec: &str,
        operator: bool,
        out: &mut Vec<(Target<'a>, RouteInfo)>,
        rejected: &mut Vec<String>,
    ) {
        for route in split_routes(spec) {
            if out.iter().any(|(_, i)| i.route == route) {
                continue;
            }
            match self.target(&route, operator) {
                Ok(t) => out.push(t),
                Err(e) => rejected.push(format!("route {route}: {e}")),
            }
        }
    }

    /// The job's routes: its `alert=` annotation (else the default), with rejected routes
    /// replaced by the default route.
    fn resolve(&self, j: &JobSpec) -> (Vec<(Target<'_>, RouteInfo)>, RoutePlan) {
        let annotation = j.annotations.get(tick_api::annotations::ALERT).cloned();
        let mut out = Vec::new();
        let mut plan = RoutePlan {
            default: self.default.clone(),
            ..Default::default()
        };
        match &annotation {
            Some(a) => self.resolve_into(a, false, &mut out, &mut plan.rejected),
            None => self.resolve_into(&self.default, true, &mut out, &mut plan.rejected),
        }
        if annotation.is_some() && !plan.rejected.is_empty() {
            plan.fallback = true;
            let mut ignored = Vec::new();
            self.resolve_into(&self.default, true, &mut out, &mut ignored);
        }
        plan.annotation = annotation;
        plan.routes = out.iter().map(|(_, i)| i.clone()).collect();
        (out, plan)
    }

    /// How alerts of `j` are routed.
    pub fn plan(&self, j: &JobSpec) -> RoutePlan {
        self.resolve(j).1
    }

    /// The problems with a route spec such as the default route ("" problems = valid).
    pub fn check(&self, spec: &str) -> Vec<String> {
        let mut rejected = Vec::new();
        self.resolve_into(spec, true, &mut Vec::new(), &mut rejected);
        rejected
    }

    /// Every configured destination: the unnamed defaults, then the named ones.
    pub fn destinations(&self) -> DestinationList {
        let mut list = DestinationList {
            default: self.default.clone(),
            destinations: vec![],
        };
        let unnamed = ["webhook", "slack", "email", "pagerduty"];
        for route in unnamed
            .into_iter()
            .map(String::from)
            .chain(self.named.keys().cloned())
        {
            if let Ok((_, info)) = self.target(&route, true) {
                list.destinations.push(info);
            }
        }
        list
    }

    async fn deliver(&self, n: &Notification) -> Result<(), NotifyError> {
        let (targets, plan) = self.resolve(&n.job);
        if !plan.rejected.is_empty() {
            tracing::warn!(job = %crate::log_safe(&n.job.id), rejected = %crate::log_safe(&plan.rejected.join("; ")), default = %self.default, "alert routes rejected; using the default route");
        }
        let mut errs = Vec::new();
        if targets.is_empty() {
            errs.clone_from(&plan.rejected);
        }
        for (t, info) in targets {
            let res = match t {
                Target::Skip => continue,
                Target::To(x) => x.notify(n).await,
                Target::Slack(s, ch) => s.notify_channel(n, &ch).await,
            };
            if let Err(e) = res {
                errs.push(format!("route {}: {e}", info.route));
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
                    tracing::error!(job = %crate::log_safe(&n.job.id), kind = crate::kind_str(n.alert.kind), event = ?n.event, err = %crate::log_safe(&e.to_string()), "alert delivery failed");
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
