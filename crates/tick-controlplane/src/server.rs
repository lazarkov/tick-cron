//! The tickd HTTP JSON API.
//!
//! | Method | Path | Auth |
//! |---|---|---|
//! | GET | `/healthz` | none |
//! | GET | `/`, `/ui`, `/ui/app.js`, `/ui/app.css` (the web UI; it reads the admin API) | none |
//! | POST | `/v1/runs` | host or admin |
//! | PUT | `/v1/hosts/{host}/jobs` | that host or admin |
//! | POST | `/v1/hosts/{host}/token[?keep_old=true]` (revokes the host's other tokens unless `keep_old`) | admin |
//! | DELETE | `/v1/hosts/{host}/token` (revokes every token of the host) | admin |
//! | POST | `/v1/ping/{token}[/start\|/fail]` | the ping token |
//! | GET | `/v1/jobs`, `/v1/jobs/{id}/runs`, `/v1/alerts`, `/v1/audit` | admin or read |
//! | GET | `/v1/destinations` (configured alert destinations, no secrets) | admin or read |
//! | GET | `/v1/jobs/{id}/routes` (how the job's alerts are routed) | admin or read |
//!
//! The read token (`read_token`) opens only the GET queries: for dashboards, the `tickd`
//! command-line client and AI assistants (`tickd mcp`). It cannot report runs, push jobs or
//! mint and revoke tokens.
//!
//! An inventory push whose `alert=` annotation names an unknown or unconfigured destination
//! is still accepted: the job's alerts fall back to the default route, the problem is written
//! to the audit log (action `alert-route`) and returned in the response's `warnings`.
//!
//! A host token acts only inside its own namespace: the job IDs it pushes and reports runs
//! for must start with `{host}:` (as the agent's IDs do), and a run ID another host reported
//! cannot be replaced. Runs for job IDs the host never pushed (`tick exec`, jobs since
//! removed) are kept for at most [`ServerConfig::max_unregistered_jobs`] job IDs per host;
//! runs beyond that are ignored and counted in the response. Every job keeps at most
//! [`ServerConfig::max_runs_per_job`] runs, and every host namespace at most
//! [`ServerConfig::max_runs_per_host`]: past it, the host's oldest runs are deleted (down to
//! 99% of the cap, so a host at its cap is not trimmed on every request), never a job's
//! newest run, which the engine needs to tell when the next run is due.
//!
//! Ping tokens (`ping=` annotation) are credentials: at least [`MIN_PING_TOKEN_LEN`]
//! characters from `A-Z a-z 0-9 _ -`, unique across jobs (a taken token is 409). Failed
//! ping lookups are rate limited per client address ([`ServerConfig::ping_fail_limit`]).
//!
//! Errors are `{"error": "..."}`. A known path with the wrong method answers 405 with `Allow`.
use crate::duration::{go_quote, parse_go_atoi};
use crate::engine::{Engine, EngineError};
use crate::notify::Router;
use crate::store::{Store, StoreError, schedule_changed};
use crate::{hash_token, log_safe, new_token};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tick_api::{AlertKind, AuditEntry, HostToken, JobSpec, JobStatus, Run, RunEvent, RunStatus};

/// Maximum request body (default for [`ServerConfig::max_body_bytes`]).
pub const DEFAULT_MAX_BODY_BYTES: usize = 4 << 20;
/// RunEvents per `POST /v1/runs` (default).
pub const DEFAULT_MAX_BATCH: usize = 1000;
/// JobSpecs per inventory push (default).
pub const DEFAULT_MAX_JOBS: usize = 10_000;
/// Stored stdout/stderr tail per run.
pub const MAX_TAIL_BYTES: usize = 64 << 10;
/// Stored body of a heartbeat ping.
pub const MAX_PING_BODY_BYTES: usize = 10 << 10;
/// Default `limit` of `GET /v1/jobs/{id}/runs`.
pub const DEFAULT_RUNS_LIMIT: usize = 50;
/// Maximum `limit` of the list endpoints.
pub const MAX_RUNS_LIMIT: usize = 1000;
/// Default `limit` of `GET /v1/audit`.
pub const DEFAULT_AUDIT_LIMIT: usize = 100;
/// Runs kept per job (default for [`ServerConfig::max_runs_per_job`]).
pub const DEFAULT_MAX_RUNS_PER_JOB: usize = 1000;
/// Runs kept per host namespace (default for [`ServerConfig::max_runs_per_host`]).
pub const DEFAULT_MAX_RUNS_PER_HOST: usize = 100_000;
/// Hosts whose run headroom is remembered; past this the table starts over (each host is
/// then counted again on its next report).
pub const HOST_HEADROOM_MAX_HOSTS: usize = 10_000;
/// Job IDs per host with runs but no inventory entry (default for
/// [`ServerConfig::max_unregistered_jobs`]).
pub const DEFAULT_MAX_UNREGISTERED_JOBS: usize = 100;
/// Failed ping lookups per client address and window (default).
pub const DEFAULT_PING_FAIL_LIMIT: u32 = 20;
/// The window of [`DEFAULT_PING_FAIL_LIMIT`].
pub const DEFAULT_PING_FAIL_WINDOW: Duration = Duration::from_secs(60);
/// Client addresses tracked by the ping limiter; past this, expired entries are dropped and,
/// if the table is still full, it starts over (memory stays bounded; tokens stay unguessable).
pub const PING_LIMITER_MAX_ADDRS: usize = 10_000;
/// The shortest accepted ping token: 22 characters of 64 symbols is 132 bits.
pub const MIN_PING_TOKEN_LEN: usize = 22;
/// The longest accepted ping token.
pub const MAX_PING_TOKEN_LEN: usize = 128;
/// How to make a ping token, for error messages and docs.
pub const PING_TOKEN_HOWTO: &str = "openssl rand -hex 16";

/// Configures the HTTP API. Zero limits take the defaults.
#[derive(Clone)]
pub struct ServerConfig {
    pub store: Arc<dyn Store>,
    pub engine: Arc<Engine>,
    /// "" disables admin access.
    pub admin_token: String,
    /// Read-only access to the GET queries; "" disables it.
    pub read_token: String,
    pub max_body_bytes: usize,
    pub max_batch: usize,
    pub max_jobs: usize,
    /// The alert router, to validate `alert=` annotations at inventory time and to show
    /// destinations (None: annotations are not checked and no destinations are listed).
    pub alert_router: Option<Arc<Router>>,
    /// Runs kept per job; older ones are deleted as new ones arrive (`usize::MAX`: all).
    pub max_runs_per_job: usize,
    /// Runs kept per host namespace (job IDs `{host}:...`); the oldest are deleted, never a
    /// job's newest (`usize::MAX`: all).
    pub max_runs_per_host: usize,
    /// Job IDs per host that may have runs without being in its inventory (unlike the other
    /// limits, 0 means 0: such runs are all ignored; [`ServerConfig::new`] sets the default).
    pub max_unregistered_jobs: usize,
    /// Failed ping lookups allowed per client address in `ping_fail_window`; then 429.
    pub ping_fail_limit: u32,
    pub ping_fail_window: Duration,
    ping_limiter: Arc<PingLimiter>,
    host_headroom: Arc<HostHeadroom>,
}

impl ServerConfig {
    /// A config with admin access disabled and default limits.
    pub fn new(store: Arc<dyn Store>, engine: Arc<Engine>) -> Self {
        ServerConfig {
            store,
            engine,
            admin_token: String::new(),
            read_token: String::new(),
            max_body_bytes: 0,
            max_batch: 0,
            max_jobs: 0,
            alert_router: None,
            max_runs_per_job: 0,
            max_runs_per_host: 0,
            max_unregistered_jobs: DEFAULT_MAX_UNREGISTERED_JOBS,
            ping_fail_limit: 0,
            ping_fail_window: Duration::ZERO,
            ping_limiter: Arc::default(),
            host_headroom: Arc::default(),
        }
    }
}

/// Builds the API router. Serve it with `axum::serve` or drive it with `tower::ServiceExt::oneshot`.
pub fn router(mut cfg: ServerConfig) -> axum::Router {
    let def = |v: usize, d| if v == 0 { d } else { v };
    cfg.max_body_bytes = def(cfg.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
    cfg.max_batch = def(cfg.max_batch, DEFAULT_MAX_BATCH);
    cfg.max_jobs = def(cfg.max_jobs, DEFAULT_MAX_JOBS);
    cfg.max_runs_per_job = def(cfg.max_runs_per_job, DEFAULT_MAX_RUNS_PER_JOB);
    cfg.max_runs_per_host = def(cfg.max_runs_per_host, DEFAULT_MAX_RUNS_PER_HOST);
    if cfg.ping_fail_limit == 0 {
        cfg.ping_fail_limit = DEFAULT_PING_FAIL_LIMIT;
    }
    if cfg.ping_fail_window.is_zero() {
        cfg.ping_fail_window = DEFAULT_PING_FAIL_WINDOW;
    }
    axum::Router::new()
        .fallback(dispatch)
        .with_state(Arc::new(cfg))
}

/// The response to `POST /v1/runs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IngestResult {
    pub accepted: usize,
    /// Runs not stored because their host already has
    /// [`ServerConfig::max_unregistered_jobs`] job IDs with runs but no inventory entry.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ignored: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The response to `DELETE /v1/hosts/{host}/token`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RevokeResult {
    pub host: String,
    pub revoked: usize,
}

/// The response to `PUT /v1/hosts/{host}/jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InventoryResult {
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
    /// Problems that did not reject the push, e.g. unknown alert destinations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// The response to `POST /v1/ping/{token}[/start|/fail]`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PingResult {
    pub ok: bool,
    pub run_id: String,
}

/// The error body of every 4xx/5xx response.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

// ---- routing ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteId {
    Healthz,
    Ui(crate::ui::Asset),
    PostRuns,
    PutJobs,
    HostToken,
    RevokeTokens,
    Ping(RunStatus),
    Jobs,
    Runs,
    Alerts,
    Audit,
    Destinations,
    Routes,
}

const ROUTES: &[(Method, &str, RouteId)] = &[
    (Method::GET, "/healthz", RouteId::Healthz),
    (Method::GET, "/", RouteId::Ui(crate::ui::Asset::Index)),
    (Method::GET, "/ui", RouteId::Ui(crate::ui::Asset::Index)),
    (Method::GET, "/ui/", RouteId::Ui(crate::ui::Asset::Index)),
    (
        Method::GET,
        "/ui/app.js",
        RouteId::Ui(crate::ui::Asset::Script),
    ),
    (
        Method::GET,
        "/ui/app.css",
        RouteId::Ui(crate::ui::Asset::Style),
    ),
    (Method::POST, "/v1/runs", RouteId::PostRuns),
    (Method::PUT, "/v1/hosts/{host}/jobs", RouteId::PutJobs),
    (Method::POST, "/v1/hosts/{host}/token", RouteId::HostToken),
    (
        Method::DELETE,
        "/v1/hosts/{host}/token",
        RouteId::RevokeTokens,
    ),
    (
        Method::POST,
        "/v1/ping/{token}",
        RouteId::Ping(RunStatus::Succeeded),
    ),
    (
        Method::POST,
        "/v1/ping/{token}/start",
        RouteId::Ping(RunStatus::Started),
    ),
    (
        Method::POST,
        "/v1/ping/{token}/fail",
        RouteId::Ping(RunStatus::Failed),
    ),
    (Method::GET, "/v1/jobs", RouteId::Jobs),
    (Method::GET, "/v1/jobs/{id}/runs", RouteId::Runs),
    (Method::GET, "/v1/alerts", RouteId::Alerts),
    (Method::GET, "/v1/audit", RouteId::Audit),
    (Method::GET, "/v1/destinations", RouteId::Destinations),
    (Method::GET, "/v1/jobs/{id}/routes", RouteId::Routes),
];

/// Methods tried when deciding between 404 and 405 (the order of the `Allow` header).
const PROBE_METHODS: &[Method] = &[
    Method::GET,
    Method::HEAD,
    Method::POST,
    Method::PUT,
    Method::PATCH,
    Method::DELETE,
];

fn percent_decode(s: &str, plus_is_space: bool) -> String {
    let hex = |c: &u8| (*c as char).to_digit(16);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (b.get(i + 1).and_then(hex), b.get(i + 2).and_then(hex))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' && plus_is_space {
            b' '
        } else {
            b[i]
        });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn segments(path: &str) -> Vec<String> {
    path.strip_prefix('/')
        .unwrap_or(path)
        .split('/')
        .map(|s| percent_decode(s, false))
        .collect()
}

/// Matches one pattern; returns the wildcard values.
fn match_pattern(pattern: &str, segs: &[String]) -> Option<Vec<String>> {
    let pat: Vec<&str> = pattern[1..].split('/').collect();
    if pat.len() != segs.len() {
        return None;
    }
    let mut caps = Vec::new();
    for (p, s) in pat.iter().zip(segs) {
        if p.starts_with('{') {
            if s.is_empty() {
                return None;
            }
            caps.push(s.clone());
        } else if p != s {
            return None;
        }
    }
    Some(caps)
}

/// The route for method+path. GET routes also answer HEAD.
fn find_route(method: &Method, segs: &[String]) -> Option<(RouteId, Vec<String>)> {
    ROUTES.iter().find_map(|(m, pat, id)| {
        let method_ok = m == method || (*m == Method::GET && *method == Method::HEAD);
        if !method_ok {
            return None;
        }
        match_pattern(pat, segs).map(|caps| (*id, caps))
    })
}

type Srv = Arc<ServerConfig>;

async fn dispatch(State(s): State<Srv>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let segs = segments(parts.uri.path());
    let Some((route, mut caps)) = find_route(&parts.method, &segs) else {
        return not_found(&parts.method, parts.uri.path(), &segs);
    };
    let query = parts.uri.query().unwrap_or("");
    let cap = |caps: &mut Vec<String>| caps.pop().unwrap_or_default();
    let r = Req {
        s: &s,
        query,
        path: parts.uri.path(),
        body,
    };
    match route {
        RouteId::Healthz => json(StatusCode::OK, &serde_json::json!({"status": "ok"})),
        RouteId::Ui(a) => crate::ui::response(a),
        RouteId::Ping(status) => {
            let client = parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.ip());
            ping(r, &cap(&mut caps), status, client).await
        }
        _ => {
            let p = match authenticate(&s, &parts.headers) {
                Err(e) => return internal(&parts.method, parts.uri.path(), &e.to_string()),
                Ok(None) => {
                    let mut resp = err(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
                    resp.headers_mut().insert(
                        header::WWW_AUTHENTICATE,
                        HeaderValue::from_static("Bearer realm=\"tickd\""),
                    );
                    return resp;
                }
                Ok(Some(p)) => p,
            };
            let host_route = matches!(route, RouteId::PostRuns | RouteId::PutJobs);
            let read_route = matches!(
                route,
                RouteId::Jobs
                    | RouteId::Runs
                    | RouteId::Alerts
                    | RouteId::Audit
                    | RouteId::Destinations
                    | RouteId::Routes
            );
            if p.reader && !read_route {
                return err(
                    StatusCode::FORBIDDEN,
                    "read-only token: this needs the admin token",
                );
            }
            if !host_route && !p.admin && !p.reader {
                return err(StatusCode::FORBIDDEN, "admin token required");
            }
            let res = match route {
                RouteId::PostRuns => post_runs(r, &p).await,
                RouteId::PutJobs => put_jobs(r, &p, &cap(&mut caps)).await,
                RouteId::HostToken => post_host_token(r, &cap(&mut caps)),
                RouteId::RevokeTokens => delete_host_tokens(r, &cap(&mut caps)),
                RouteId::Jobs => get_jobs(r),
                RouteId::Runs => get_runs(r, &cap(&mut caps)),
                RouteId::Alerts => get_alerts(r),
                RouteId::Destinations => Ok(json(StatusCode::OK, &alert_router(&s).destinations())),
                RouteId::Routes => get_routes(r, &cap(&mut caps)),
                _ => get_audit(r),
            };
            res.unwrap_or_else(|e| internal(&parts.method, parts.uri.path(), &e.to_string()))
        }
    }
}

/// The catch-all: 405 with `Allow` for a path another method would route, else 404.
fn not_found(method: &Method, path: &str, segs: &[String]) -> Response {
    let allow: Vec<&str> = PROBE_METHODS
        .iter()
        .filter(|m| *m != method && find_route(m, segs).is_some())
        .map(Method::as_str)
        .collect();
    if allow.is_empty() {
        return err(StatusCode::NOT_FOUND, "no such endpoint");
    }
    let mut resp = err(
        StatusCode::METHOD_NOT_ALLOWED,
        &format!("method {method} not allowed on {path}"),
    );
    if let Ok(v) = HeaderValue::from_str(&allow.join(", ")) {
        resp.headers_mut().insert(header::ALLOW, v);
    }
    resp
}

// ---- helpers ----

struct Req<'a> {
    s: &'a ServerConfig,
    query: &'a str,
    path: &'a str,
    body: Body,
}

impl Req<'_> {
    /// The first value of a query parameter ("" if absent).
    fn param(&self, name: &str) -> String {
        self.query
            .split('&')
            .filter_map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (percent_decode(k, true) == name).then(|| percent_decode(v, true))
            })
            .next()
            .unwrap_or_default()
    }
}

fn json<T: Serialize + ?Sized>(code: StatusCode, v: &T) -> Response {
    let mut b =
        serde_json::to_vec(v).unwrap_or_else(|_| b"{\"error\":\"encoding failed\"}".to_vec());
    b.push(b'\n');
    (
        code,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        b,
    )
        .into_response()
}

fn err(code: StatusCode, msg: &str) -> Response {
    json(code, &ErrorBody { error: msg.into() })
}

fn internal(method: &Method, path: &str, e: &str) -> Response {
    tracing::error!(%method, path, err = e, "request failed");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

type HandlerResult = Result<Response, StoreError>;

/// Reads the body under the size limit; `Err` is the response to send.
async fn read_body(body: Body, limit: usize) -> Result<Vec<u8>, Response> {
    match Limited::new(body, limit).collect().await {
        Ok(c) => Ok(c.to_bytes().to_vec()),
        Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => Err(err(
            StatusCode::PAYLOAD_TOO_LARGE,
            &format!("request body exceeds {limit} bytes"),
        )),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, &format!("reading body: {e}"))),
    }
}

/// Reads one JSON value from the body (oversize: 413; malformed or trailing data: 400).
/// A JSON `null` decodes as the default value, like Go's decoder into a nil slice.
async fn decode<T: serde::de::DeserializeOwned + Default>(r: Req<'_>) -> Result<T, Response> {
    let b = read_body(r.body, r.s.max_body_bytes).await?;
    serde_json::from_slice::<Option<T>>(&b)
        .map(Option::unwrap_or_default)
        .map_err(|e| err(StatusCode::BAD_REQUEST, &format!("invalid JSON: {e}")))
}

/// The authenticated caller.
struct Principal {
    admin: bool,
    /// The read token: GET queries only.
    reader: bool,
    host: String,
}

impl Principal {
    fn actor(&self) -> String {
        if self.admin {
            "admin".into()
        } else if self.reader {
            "read".into()
        } else {
            format!("host:{}", self.host)
        }
    }
}

fn bearer(h: &HeaderMap) -> String {
    let Some(v) = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return String::new();
    };
    if v.len() > 7 && v.is_char_boundary(7) && v[..7].eq_ignore_ascii_case("bearer ") {
        return v[7..].trim().to_string();
    }
    String::new()
}

/// Constant-time comparison (length is not secret, as with Go's `subtle.ConstantTimeCompare`).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn authenticate(s: &ServerConfig, h: &HeaderMap) -> Result<Option<Principal>, StoreError> {
    let tok = bearer(h);
    if tok.is_empty() {
        return Ok(None);
    }
    if !s.admin_token.is_empty() && ct_eq(tok.as_bytes(), s.admin_token.as_bytes()) {
        return Ok(Some(Principal {
            admin: true,
            reader: false,
            host: String::new(),
        }));
    }
    if !s.read_token.is_empty() && ct_eq(tok.as_bytes(), s.read_token.as_bytes()) {
        return Ok(Some(Principal {
            admin: false,
            reader: true,
            host: String::new(),
        }));
    }
    Ok(s.store
        .host_by_token_hash(&hash_token(&tok))?
        .map(|host| Principal {
            admin: false,
            reader: false,
            host,
        }))
}

/// Keeps the last `n` bytes (cut at a character boundary): the end of the output explains a failure.
fn truncate_tail(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.into();
    }
    let mut i = s.len() - n;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    s[i..].into()
}

/// Go agents send the zero `time.Time` (year 1) for unset times; treat it as unset.
fn go_zero_to_none(t: &mut Option<Timestamp>) {
    if t.is_some_and(|t| t.as_second() == -62_135_596_800) {
        *t = None;
    }
}

// ---- handlers ----

async fn post_runs(r: Req<'_>, p: &Principal) -> HandlerResult {
    let s = r.s;
    let events: Vec<RunEvent> = match decode(r).await {
        Ok(v) => v,
        Err(resp) => return Ok(resp),
    };
    if events.len() > s.max_batch {
        let msg = format!("batch of {} events exceeds {}", events.len(), s.max_batch);
        return Ok(err(StatusCode::PAYLOAD_TOO_LARGE, &msg));
    }
    // Validate the whole batch first so a bad event cannot half-apply it.
    let mut runs: Vec<Run> = Vec::with_capacity(events.len());
    // Job IDs of this batch that are not in the inventory and have no runs yet.
    let mut new_unregistered: Vec<String> = Vec::new();
    for (i, ev) in events.into_iter().enumerate() {
        let mut run = ev.run;
        if run.id.is_empty() || run.job_id.is_empty() {
            return Ok(err(
                StatusCode::BAD_REQUEST,
                &format!("event {i}: run.id and run.job_id are required"),
            ));
        }
        if run.host.is_empty() {
            run.host = p.host.clone();
        }
        if !p.admin {
            if run.host != p.host {
                let msg = format!(
                    "event {i}: host {} does not match token host {}",
                    go_quote(&run.host),
                    go_quote(&p.host)
                );
                return Ok(err(StatusCode::FORBIDDEN, &msg));
            }
            if !in_namespace(&run.job_id, &p.host) {
                let msg = format!(
                    "event {i}: job {} is outside the namespace of host {} (job IDs must start with {})",
                    go_quote(&run.job_id),
                    go_quote(&p.host),
                    go_quote(&format!("{}:", p.host))
                );
                return Ok(err(StatusCode::FORBIDDEN, &msg));
            }
            match s.store.job(&run.job_id)? {
                Some(rec) if rec.spec.host != p.host => {
                    let msg = format!(
                        "event {i}: job {} belongs to another host",
                        go_quote(&run.job_id)
                    );
                    return Ok(err(StatusCode::FORBIDDEN, &msg));
                }
                Some(_) => {}
                None => {
                    if !new_unregistered.contains(&run.job_id)
                        && s.store.last_run(&run.job_id)?.is_none()
                    {
                        new_unregistered.push(run.job_id.clone());
                    }
                }
            }
        }
        go_zero_to_none(&mut run.scheduled);
        go_zero_to_none(&mut run.finished);
        run.stdout_tail = truncate_tail(&run.stdout_tail, MAX_TAIL_BYTES);
        run.stderr_tail = truncate_tail(&run.stderr_tail, MAX_TAIL_BYTES);
        runs.push(run);
    }
    // Runs for job IDs the host never pushed (tick exec, removed jobs) are kept for a bounded
    // number of job IDs, so one token cannot fill the database with made-up jobs.
    let mut refused: BTreeSet<String> = BTreeSet::new();
    if !new_unregistered.is_empty() {
        let have = s.store.unregistered_run_jobs(&p.host)?;
        let room = s.max_unregistered_jobs.saturating_sub(have);
        refused.extend(new_unregistered.into_iter().skip(room));
    }
    let before = runs.len();
    runs.retain(|r| !refused.contains(&r.job_id));
    let ignored = before - runs.len();
    if ignored > 0 {
        tracing::warn!(
            host = %log_safe(&p.host),
            ignored,
            jobs = %log_safe(&refused.iter().cloned().collect::<Vec<_>>().join(",")),
            limit = s.max_unregistered_jobs,
            "runs for job IDs not in the host's inventory ignored: too many such job IDs"
        );
    }
    let mut touched: BTreeSet<&str> = BTreeSet::new();
    for (i, run) in runs.iter().enumerate() {
        match s.store.put_run(run) {
            Err(StoreError::Duplicate(e)) => {
                // Earlier events of the batch are stored; this one and the rest are not.
                return Ok(err(StatusCode::CONFLICT, &format!("event {i}: {e}")));
            }
            other => other?,
        }
        touched.insert(&run.job_id);
        if let Err(e) = s.engine.observe_run(run).await {
            tracing::error!(run = %log_safe(&run.id), job = %log_safe(&run.job_id), err = %e, "observe run");
        }
    }
    let mut hosts: BTreeSet<&str> = BTreeSet::new();
    for job in touched {
        s.store.trim_runs(job, s.max_runs_per_job)?;
        if let Some((host, _)) = job.split_once(':') {
            hosts.insert(host);
        }
    }
    for host in hosts {
        let added = runs
            .iter()
            .filter(|r| in_namespace(&r.job_id, host))
            .count();
        enforce_host_cap(s, host, added)?;
    }
    Ok(json(
        StatusCode::OK,
        &IngestResult {
            accepted: runs.len(),
            ignored,
        },
    ))
}

/// How many more runs each host may store before it must be counted again. Runs are only
/// added by the handlers that call [`enforce_host_cap`], and deletions (per-job trimming,
/// retention) only add room, so this never overstates the room (but for reports racing each
/// other, which can overshoot the cap by the runs they carry until the next count). A host
/// is thus counted (one index range count) about once per `max_runs_per_host / 100` runs,
/// not on every request.
#[derive(Default)]
struct HostHeadroom {
    by_host: Mutex<HashMap<String, usize>>,
}

/// Applies [`ServerConfig::max_runs_per_host`] to `host` after `added` of its runs were
/// stored: once its remembered headroom is used up, counts its runs and, if they exceed the
/// cap, deletes the oldest down to 99% of it (never a job's newest run).
fn enforce_host_cap(s: &ServerConfig, host: &str, added: usize) -> Result<(), StoreError> {
    if s.max_runs_per_host == usize::MAX {
        return Ok(());
    }
    {
        let mut m = s
            .host_headroom
            .by_host
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(room) = m.get_mut(host)
            && *room >= added
        {
            *room -= added;
            return Ok(());
        }
    }
    let max = s.max_runs_per_host;
    let mut have = s.store.host_run_count(host)?;
    if have > max {
        let keep = max - max / 100;
        let deleted = s.store.trim_host_runs(host, keep)?;
        have -= deleted.min(have);
        tracing::info!(
            host = %log_safe(host),
            deleted,
            limit = max,
            "host run cap reached: oldest runs deleted"
        );
    }
    let mut m = s
        .host_headroom
        .by_host
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !m.contains_key(host) && m.len() >= HOST_HEADROOM_MAX_HOSTS {
        m.clear();
    }
    m.insert(host.to_string(), max.saturating_sub(have));
    Ok(())
}

/// Whether `job_id` is in the namespace of `host`: `{host}:...`.
fn in_namespace(job_id: &str, host: &str) -> bool {
    job_id
        .strip_prefix(host)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// Why `host` cannot get a token, if it cannot. Host names end at the first `:` of a job
/// ID, so they cannot contain one.
fn host_name_problem(host: &str) -> Option<String> {
    if host.len() > 255 {
        return Some("host name longer than 255 bytes".into());
    }
    host.chars()
        .find(|c| *c == ':' || *c == '/' || c.is_whitespace() || c.is_control())
        .map(|c| format!("host name {} must not contain {c:?}", go_quote(host)))
}

/// Why `tok` is not an acceptable ping token, if it is not.
pub fn ping_token_problem(tok: &str) -> Option<String> {
    let ok_chars = tok
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if tok.len() < MIN_PING_TOKEN_LEN || tok.len() > MAX_PING_TOKEN_LEN || !ok_chars {
        return Some(format!(
            "ping token must be {MIN_PING_TOKEN_LEN} to {MAX_PING_TOKEN_LEN} characters from A-Z a-z 0-9 _ - (it is a credential; generate one with `{PING_TOKEN_HOWTO}`)"
        ));
    }
    None
}

async fn put_jobs(r: Req<'_>, p: &Principal, host: &str) -> HandlerResult {
    let s = r.s;
    if !p.admin && p.host != host {
        let msg = format!(
            "token for host {} cannot push inventory for {}",
            go_quote(&p.host),
            go_quote(host)
        );
        return Ok(err(StatusCode::FORBIDDEN, &msg));
    }
    let mut jobs: Vec<JobSpec> = match decode(r).await {
        Ok(v) => v,
        Err(resp) => return Ok(resp),
    };
    if jobs.len() > s.max_jobs {
        let msg = format!("inventory of {} jobs exceeds {}", jobs.len(), s.max_jobs);
        return Ok(err(StatusCode::PAYLOAD_TOO_LARGE, &msg));
    }
    let mut seen = std::collections::HashSet::new();
    for (i, j) in jobs.iter_mut().enumerate() {
        if j.id.is_empty() {
            return Ok(err(
                StatusCode::BAD_REQUEST,
                &format!("job {i}: id is required"),
            ));
        }
        if !seen.insert(j.id.clone()) {
            return Ok(err(
                StatusCode::BAD_REQUEST,
                &format!("job {i}: duplicate id {}", go_quote(&j.id)),
            ));
        }
        if j.host.is_empty() {
            j.host = host.into();
        }
        if j.host != host {
            let msg = format!(
                "job {}: host {} does not match path host {}",
                go_quote(&j.id),
                go_quote(&j.host),
                go_quote(host)
            );
            return Ok(err(StatusCode::BAD_REQUEST, &msg));
        }
        if !p.admin && !in_namespace(&j.id, host) {
            let msg = format!(
                "job {}: id must start with {} (the token's host)",
                go_quote(&j.id),
                go_quote(&format!("{host}:"))
            );
            return Ok(err(StatusCode::FORBIDDEN, &msg));
        }
        if let Some(tok) = j.annotations.get(tick_api::annotations::PING)
            && let Some(why) = ping_token_problem(tok)
        {
            let msg = format!("job {}: {why}", go_quote(&j.id));
            return Ok(err(StatusCode::BAD_REQUEST, &msg));
        }
    }
    let now = s.engine.now();
    let d = match s.store.upsert_jobs_diff(host, &jobs, now) {
        Err(e @ (StoreError::Conflict(_) | StoreError::Duplicate(_))) => {
            return Ok(err(StatusCode::CONFLICT, &e.to_string()));
        }
        other => other?,
    };
    let actor = p.actor();
    // Names, commands and annotations come from the agent: escape control characters so an
    // audit message is one line of plain text wherever it is shown.
    let audit = |job_id: &str, action: &str, msg: String| {
        let e = AuditEntry {
            id: 0,
            host: host.into(),
            at: now,
            actor: actor.clone(),
            job_id: job_id.into(),
            action: action.into(),
            message: log_safe(&msg).into_owned(),
        };
        if let Err(e) = s.store.add_audit(&e) {
            tracing::error!(host = %log_safe(host), job = %log_safe(job_id), err = %e, "audit write failed");
        }
    };
    for j in &d.added {
        let msg = format!(
            "added job {}: schedule {}{}, command {}",
            j.name,
            go_quote(&j.schedule),
            tz_suffix(&j.timezone),
            go_quote(&j.command)
        );
        audit(&j.id, "added", msg);
    }
    for j in &d.removed {
        audit(
            &j.id,
            "removed",
            format!(
                "removed job {}: schedule {}{}",
                j.name,
                go_quote(&j.schedule),
                tz_suffix(&j.timezone)
            ),
        );
        if let Err(e) = s.engine.job_removed(j, now).await {
            tracing::error!(job = %log_safe(&j.id), err = %e, "resolve alerts of removed job");
        }
    }
    for c in &d.changed {
        audit(
            &c.new.id,
            "changed",
            format!(
                "changed job {}: {}",
                c.new.name,
                describe_change(&c.old, &c.new)
            ),
        );
        if schedule_changed(&c.old, &c.new)
            && let Err(e) = s.engine.schedule_changed(&c.new, now).await
        {
            tracing::error!(job = %log_safe(&c.new.id), err = %e, "resolve missed alert after schedule change");
        }
    }
    let mut warnings = Vec::new();
    let router = s.alert_router.clone();
    let alert = |j: &JobSpec| j.annotations.get(tick_api::annotations::ALERT).cloned();
    let touched = d.added.iter().chain(
        d.changed
            .iter()
            .filter(|c| alert(&c.old) != alert(&c.new))
            .map(|c| &c.new),
    );
    for j in touched {
        let Some(msg) = router.as_ref().and_then(|r| route_warning(r, j)) else {
            continue;
        };
        tracing::warn!(host = %log_safe(host), job = %log_safe(&j.id), "{msg}");
        audit(&j.id, "alert-route", msg.clone());
        warnings.push(msg);
    }
    let res = InventoryResult {
        added: d.added.len(),
        removed: d.removed.len(),
        changed: d.changed.len(),
        warnings,
    };
    Ok(json(StatusCode::OK, &res))
}

/// The configured router, or an empty one.
fn alert_router(s: &ServerConfig) -> Arc<Router> {
    s.alert_router.clone().unwrap_or_default()
}

/// Why some of `j`'s alert routes are rejected, or None if they all resolve.
pub fn route_warning(router: &Router, j: &JobSpec) -> Option<String> {
    let plan = router.plan(j);
    if plan.rejected.is_empty() {
        return None;
    }
    let name = if j.name.is_empty() { &j.id } else { &j.name };
    let msg = format!(
        "job {name}: alert={}: {}; alerts also go to the default route {}",
        go_quote(plan.annotation.as_deref().unwrap_or_default()),
        plan.rejected.join("; "),
        go_quote(&plan.default)
    );
    // The job name and the routes come from the agent; this goes to logs and the audit log.
    Some(log_safe(&msg).into_owned())
}

fn tz_suffix(tz: &str) -> String {
    if tz.is_empty() {
        String::new()
    } else {
        format!(" ({tz})")
    }
}

/// Lists the fields that differ, e.g. `schedule "0 2 * * *" -> "0 3 * * *"`.
pub fn describe_change(a: &JobSpec, b: &JobSpec) -> String {
    let mut parts = Vec::new();
    for (name, x, y) in [
        ("schedule", &a.schedule, &b.schedule),
        ("timezone", &a.timezone, &b.timezone),
        ("command", &a.command, &b.command),
        ("user", &a.user, &b.user),
        ("name", &a.name, &b.name),
        ("source", &a.source, &b.source),
    ] {
        if x != y {
            parts.push(format!("{name} {} -> {}", go_quote(x), go_quote(y)));
        }
    }
    let keys: std::collections::BTreeSet<&String> =
        a.annotations.keys().chain(b.annotations.keys()).collect();
    for k in keys {
        match (a.annotations.get(k), b.annotations.get(k)) {
            (Some(x), None) => parts.push(format!("annotation {k} removed (was {})", go_quote(x))),
            (None, Some(y)) => parts.push(format!("annotation {k}={} added", go_quote(y))),
            (Some(x), Some(y)) if x != y => {
                parts.push(format!("annotation {k} {} -> {}", go_quote(x), go_quote(y)))
            }
            _ => {}
        }
    }
    parts.join(", ")
}

fn post_host_token(r: Req<'_>, host: &str) -> HandlerResult {
    let s = r.s;
    if let Some(why) = host_name_problem(host) {
        return Ok(err(StatusCode::BAD_REQUEST, &why));
    }
    let keep_old = match r.param("keep_old") {
        v if v.is_empty() => false,
        v => match parse_go_bool(&v) {
            Some(b) => b,
            None => return Ok(err(StatusCode::BAD_REQUEST, "keep_old must be a boolean")),
        },
    };
    // A new token replaces the old ones (so minting is also how a leaked token is rotated
    // out); keep_old=true keeps them valid for a staged rollout, until DELETE revokes all.
    let revoked = if keep_old {
        0
    } else {
        s.store.revoke_host_tokens(host)?
    };
    let tok = new_token("tkh_");
    s.store
        .put_host_token(host, &hash_token(&tok), s.engine.now())?;
    let message = match (keep_old, revoked) {
        (true, _) => "minted host token (previous tokens kept)".to_string(),
        (false, 0) => "minted host token".to_string(),
        (false, n) => format!("minted host token; revoked {n} previous"),
    };
    token_audit(s, host, message);
    Ok(json(
        StatusCode::CREATED,
        &HostToken {
            host: host.into(),
            token: tok,
        },
    ))
}

fn delete_host_tokens(r: Req<'_>, host: &str) -> HandlerResult {
    let s = r.s;
    let revoked = s.store.revoke_host_tokens(host)?;
    token_audit(s, host, format!("revoked {revoked} host token(s)"));
    Ok(json(
        StatusCode::OK,
        &RevokeResult {
            host: host.into(),
            revoked,
        },
    ))
}

fn token_audit(s: &ServerConfig, host: &str, message: String) {
    let entry = AuditEntry {
        id: 0,
        host: host.into(),
        at: s.engine.now(),
        actor: "admin".into(),
        job_id: String::new(),
        action: "token".into(),
        message,
    };
    let _ = s.store.add_audit(&entry);
}

/// Counts failed ping lookups per client address in fixed windows. Bounded memory.
#[derive(Default)]
struct PingLimiter {
    by_addr: Mutex<HashMap<IpAddr, (Instant, u32)>>,
}

/// One limiter key per client: IPv4 addresses (also IPv4-mapped IPv6) as is, IPv6 by /64
/// (one end site), `None` as 0.0.0.0. tickd's per-address connection cap uses it too.
pub fn limiter_key(ip: Option<IpAddr>) -> IpAddr {
    match ip {
        None => IpAddr::from([0u8; 4]),
        Some(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let mut seg = v6.segments();
                seg[4..].fill(0);
                IpAddr::from(seg)
            }
        },
        Some(v4) => v4,
    }
}

impl PingLimiter {
    /// How long `ip` must wait, if it has used up its failures.
    fn blocked(&self, ip: IpAddr, limit: u32, window: Duration) -> Option<Duration> {
        let m = self.by_addr.lock().unwrap_or_else(|e| e.into_inner());
        let (start, n) = *m.get(&ip)?;
        let age = start.elapsed();
        (age < window && n >= limit).then(|| window - age)
    }

    fn failed(&self, ip: IpAddr, window: Duration) {
        let mut m = self.by_addr.lock().unwrap_or_else(|e| e.into_inner());
        if !m.contains_key(&ip) && m.len() >= PING_LIMITER_MAX_ADDRS {
            m.retain(|_, (start, _)| start.elapsed() < window);
            if m.len() >= PING_LIMITER_MAX_ADDRS {
                m.clear();
            }
        }
        let e = m.entry(ip).or_insert((Instant::now(), 0));
        if e.0.elapsed() >= window {
            *e = (Instant::now(), 0);
        }
        e.1 = e.1.saturating_add(1);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_addr.lock().unwrap().len()
    }
}

/// Records a heartbeat for the job whose `ping` annotation is the URL token. The URL token is
/// the credential (as with Healthchecks-style pings), so no bearer token is required.
async fn ping(r: Req<'_>, token: &str, status: RunStatus, client: Option<IpAddr>) -> Response {
    let (s, path) = (r.s, r.path);
    let key = limiter_key(client);
    if let Some(wait) = s
        .ping_limiter
        .blocked(key, s.ping_fail_limit, s.ping_fail_window)
    {
        let mut resp = err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many unknown ping tokens from this address; try again later",
        );
        if let Ok(v) = HeaderValue::from_str(&wait.as_secs().max(1).to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }
    // A token that could not be registered today (too short, odd characters) is refused
    // without a lookup, so weak tokens stored by older versions stop working.
    let found = if ping_token_problem(token).is_some() {
        Ok(None)
    } else {
        s.store.job_by_ping_token(token)
    };
    let job = match found {
        Err(StoreError::Duplicate(e)) => return err(StatusCode::CONFLICT, &e),
        Err(e) => return internal(&Method::POST, path, &e.to_string()),
        Ok(None) => {
            s.ping_limiter.failed(key, s.ping_fail_window);
            return err(StatusCode::NOT_FOUND, "unknown ping token");
        }
        Ok(Some(j)) => j,
    };
    let body = match read_body(r.body, s.max_body_bytes).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let res: Result<Response, EngineError> = async {
        let now = s.engine.now();
        let mut run = Run {
            id: new_token("hb_"),
            job_id: job.id.clone(),
            host: job.host.clone(),
            scheduled: None,
            started: now,
            finished: None,
            status,
            exit_code: 0,
            attempt: 1,
            reason: String::new(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            assertions: vec![],
        };
        if status != RunStatus::Started {
            // Close the run opened by /start, if it is the job's latest run.
            if let Some(last) = s.store.last_run(&job.id)?
                && last.status == RunStatus::Started
            {
                (run.id, run.started, run.scheduled) = (last.id, last.started, last.scheduled);
            }
            run.finished = Some(now);
            if status == RunStatus::Failed {
                run.exit_code = 1;
                run.reason = "heartbeat /fail".into();
            }
        }
        run.stdout_tail = truncate_tail(&String::from_utf8_lossy(&body), MAX_PING_BODY_BYTES);
        s.store.put_run(&run)?;
        if let Err(e) = s.engine.observe_run(&run).await {
            tracing::error!(job = %log_safe(&job.id), err = %e, "observe heartbeat");
        }
        s.store.trim_runs(&job.id, s.max_runs_per_job)?;
        if let Some((host, _)) = job.id.split_once(':') {
            enforce_host_cap(s, host, 1)?;
        }
        Ok(json(
            StatusCode::OK,
            &PingResult {
                ok: true,
                run_id: run.id,
            },
        ))
    }
    .await;
    res.unwrap_or_else(|e| internal(&Method::POST, path, &e.to_string()))
}

fn get_jobs(r: Req<'_>) -> HandlerResult {
    let s = r.s;
    let host = r.param("host");
    let mut out = Vec::new();
    for rec in s.store.job_records()? {
        if !host.is_empty() && rec.spec.host != host {
            continue;
        }
        let mut js = JobStatus {
            spec: rec.spec.clone(),
            first_seen: rec.first_seen,
            last_run: s.store.last_run(&rec.spec.id)?,
            next_expected: None,
            schedule_error: String::new(),
            open_alerts: vec![],
        };
        if !rec.spec.schedule.is_empty() {
            match s.engine.next_expected(&rec) {
                Ok(next) => js.next_expected = next,
                Err(e) => js.schedule_error = e.to_string(),
            }
        }
        js.open_alerts = s
            .store
            .job_alerts(&rec.spec.id, true)?
            .into_iter()
            .map(|a| a.kind)
            .collect::<Vec<AlertKind>>();
        out.push(js);
    }
    Ok(json(StatusCode::OK, &out))
}

/// A positive integer query parameter clamped to `max` (absent: `def`).
fn int_param(r: &Req<'_>, name: &str, def: usize, max: usize) -> Result<usize, String> {
    let v = r.param(name);
    if v.is_empty() {
        return Ok(def);
    }
    match parse_go_atoi(&v) {
        Some(n) if n > 0 => Ok((n as u64).min(max as u64) as usize),
        _ => Err(format!("{name} must be a positive integer")),
    }
}

fn get_runs(r: Req<'_>, id: &str) -> HandlerResult {
    let s = r.s;
    let limit = match int_param(&r, "limit", DEFAULT_RUNS_LIMIT, MAX_RUNS_LIMIT) {
        Ok(n) => n,
        Err(e) => return Ok(err(StatusCode::BAD_REQUEST, &e)),
    };
    let since = match r.param("since") {
        v if v.is_empty() => None,
        v => match v.parse::<Timestamp>() {
            Ok(t) => Some(t),
            Err(e) => {
                return Ok(err(
                    StatusCode::BAD_REQUEST,
                    &format!("since must be RFC 3339: {e}"),
                ));
            }
        },
    };
    let runs = s.store.runs(id, since, limit)?;
    if runs.is_empty() && s.store.job(id)?.is_none() {
        return Ok(err(
            StatusCode::NOT_FOUND,
            &format!("unknown job {}", go_quote(id)),
        ));
    }
    Ok(json(StatusCode::OK, &runs))
}

/// Go's `strconv.ParseBool`.
fn parse_go_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn get_alerts(r: Req<'_>) -> HandlerResult {
    let s = r.s;
    let open = r.param("open");
    let open_only = if open.is_empty() {
        false
    } else {
        match parse_go_bool(&open) {
            Some(b) => b,
            None => return Ok(err(StatusCode::BAD_REQUEST, "open must be a boolean")),
        }
    };
    let job = r.param("job");
    let alerts = if job.is_empty() {
        s.store.alerts(open_only)?
    } else {
        s.store.job_alerts(&job, open_only)?
    };
    Ok(json(StatusCode::OK, &alerts))
}

fn get_routes(r: Req<'_>, id: &str) -> HandlerResult {
    let s = r.s;
    let Some(rec) = s.store.job(id)? else {
        return Ok(err(
            StatusCode::NOT_FOUND,
            &format!("unknown job {}", go_quote(id)),
        ));
    };
    Ok(json(StatusCode::OK, &alert_router(s).plan(&rec.spec)))
}

fn get_audit(r: Req<'_>) -> HandlerResult {
    let s = r.s;
    let limit = match int_param(&r, "limit", DEFAULT_AUDIT_LIMIT, MAX_RUNS_LIMIT) {
        Ok(n) => n,
        Err(e) => return Ok(err(StatusCode::BAD_REQUEST, &e)),
    };
    Ok(json(
        StatusCode::OK,
        &s.store.audit_log(&r.param("host"), limit)?,
    ))
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
