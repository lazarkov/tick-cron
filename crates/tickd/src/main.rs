//! `tickd` is the tick control plane: it ingests runs and heartbeats from agents, knows every
//! job's expected schedule, alerts on failed, missed and too-long runs, and keeps history and
//! an audit log. Port of the Go `cmd/tickd`.
//!
//! Every flag can also be set through the environment variable shown in its usage text.
//! Prefer `TICKD_ADMIN_TOKEN` over `-admin-token` so the token does not show up in `ps`.
#![forbid(unsafe_code)]

mod client;
mod config;
mod http;
mod mcp;

use config::{Config, ConfigError, parse_config};
use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tick_controlplane::destinations::url_origin;
use tick_controlplane::{
    AsyncNotifier, CronNextFire, EmailConfig, EmailNotifier, Engine, EngineConfig,
    NamedDestination, Notifier, PagerDutyNotifier, Router, ServerConfig, SlackNotifier,
    SqliteStore, Store, WebhookNotifier,
};
use tokio_util::sync::CancellationToken;

/// How long shutdown waits for in-flight requests and queued alert notifications.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);
/// Alert notifications buffered for delivery.
const NOTIFY_QUEUE: usize = 1024;
/// How often runs older than `-run-retention` are deleted.
const RETENTION_INTERVAL: Duration = Duration::from_secs(3600);

/// Why tickd stopped.
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("-default-tz: {0}")]
    Timezone(String),
    #[error("{0}")]
    Store(#[from] tick_controlplane::StoreError),
    #[error("alerting: {0}")]
    Alerting(String),
    #[error("listen {0}: {1}")]
    Listen(String, std::io::Error),
    #[error("serve: {0}")]
    Serve(std::io::Error),
}

/// Go accepts `:8080` for "all interfaces"; Rust's resolver needs a host.
fn listen_addr(listen: &str) -> String {
    if listen.starts_with(':') {
        format!("0.0.0.0{listen}")
    } else {
        listen.to_string()
    }
}

/// Where the web UI is served.
fn ui_url(cfg: &Config, bound: SocketAddr) -> String {
    if cfg.public_url.is_empty() {
        format!("http://{bound}/")
    } else {
        format!("{}/", cfg.public_url)
    }
}

/// Starts tickd and runs until `shutdown` completes, then shuts down gracefully.
/// `on_listen`, if set, receives the bound address (used by tests).
async fn run(
    args: &[String],
    getenv: &(dyn Fn(&str) -> Option<String> + Sync),
    shutdown: impl Future<Output = ()>,
    on_listen: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
) -> Result<(), Error> {
    let cfg = parse_config(args, getenv)?;
    // UTC needs no time zone database (Alpine and minimal containers ship none).
    let tz = match cfg.default_tz.as_str() {
        "UTC" | "Etc/UTC" => jiff::tz::TimeZone::UTC,
        name => jiff::tz::TimeZone::get(name).map_err(|e| Error::Timezone(e.to_string()))?,
    };
    let store = Arc::new(SqliteStore::open(&cfg.db, None)?);
    let res = serve(&cfg, tz, store.clone(), shutdown, on_listen).await;
    if let Err(e) = store.close() {
        tracing::error!(err = %e, "closing the database");
    }
    res
}

async fn serve(
    cfg: &Config,
    tz: jiff::tz::TimeZone,
    store: Arc<SqliteStore>,
    shutdown: impl Future<Output = ()>,
    on_listen: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
) -> Result<(), Error> {
    let router = Arc::new(alert_router(cfg)?);
    warn_unroutable(&router, &*store);
    let notifier = Arc::new(AsyncNotifier::new(router.clone(), NOTIFY_QUEUE));
    let mut ec = EngineConfig::new(store.clone(), Arc::new(CronNextFire::new(tz)));
    ec.notifier = Some(notifier.clone());
    ec.grace = cfg.grace;
    let engine = Arc::new(Engine::new(ec));
    if cfg.admin_token.is_empty() {
        tracing::warn!(
            "no admin token configured: admin endpoints (queries, host tokens) are disabled"
        );
    }
    let store_for_retention: Arc<dyn Store> = store.clone();
    let mut sc = ServerConfig::new(store, engine.clone());
    sc.admin_token = cfg.admin_token.clone();
    sc.read_token = cfg.read_token.clone();
    sc.max_body_bytes = cfg.max_body_bytes;
    sc.alert_router = Some(router.clone());
    sc.max_runs_per_job = cfg.max_runs_per_job;
    sc.max_runs_per_host = cfg.max_runs_per_host;
    sc.max_unregistered_jobs = cfg.max_unregistered_jobs;
    let app = tick_controlplane::router(sc);

    let addr = listen_addr(&cfg.listen);
    let ln = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| Error::Listen(addr.clone(), e))?;
    let bound = ln.local_addr().map_err(|e| Error::Listen(addr, e))?;
    let named: Vec<&String> = router.named.keys().collect();
    tracing::info!(addr = %bound, db = %cfg.db, alert_default = %cfg.alert_default, destinations = ?named, ui = %ui_url(cfg, bound), "tickd listening");
    if let Some(f) = on_listen {
        f(bound);
    }

    let stop_http = CancellationToken::new();
    let stop = stop_http.clone();
    let limits = http::Limits {
        header_timeout: cfg.header_timeout,
        request_timeout: cfg.request_timeout,
        max_connections: cfg.max_connections,
        max_connections_per_ip: cfg.max_connections_per_ip,
    };
    let mut server = tokio::spawn(http::serve(ln, app, limits, stop));
    let stop_eval = CancellationToken::new();
    let eval = tokio::spawn(eval_loop(engine, cfg.eval_interval, stop_eval.clone()));
    let retention = tokio::spawn(retention_loop(
        store_for_retention,
        cfg.run_retention,
        RETENTION_INTERVAL,
        stop_eval.clone(),
    ));

    let mut result = Ok(());
    tokio::select! {
        _ = shutdown => {}
        r = &mut server => {
            result = match r {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(Error::Serve(e)),
                Err(e) => Err(Error::Serve(std::io::Error::other(e))),
            };
        }
    }
    tracing::info!("tickd shutting down");
    stop_eval.cancel();
    let _ = eval.await;
    let _ = retention.await;
    stop_http.cancel();
    let deadline = tokio::time::Instant::now() + SHUTDOWN_TIMEOUT;
    if !server.is_finished()
        && tokio::time::timeout_at(deadline, &mut server)
            .await
            .is_err()
    {
        tracing::error!("http shutdown: timed out waiting for connections");
        server.abort();
    }
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    if let Err(e) = notifier.close(left).await {
        tracing::error!(err = %e, "pending alert notifications dropped");
    }
    result
}

/// The alert destinations configured in `cfg`: the flags' unnamed ones plus the named ones of
/// `-destinations`. The default route must resolve.
fn alert_router(cfg: &Config) -> Result<Router, Error> {
    let m = &cfg.smtp;
    let email_cfg = |to: &[String], from: &str| EmailConfig {
        host: m.host.clone(),
        port: m.port,
        security: m.security,
        username: m.username.clone(),
        password: m.password.0.clone(),
        from: if from.is_empty() {
            m.from.clone()
        } else {
            from.into()
        },
        to: to.to_vec(),
        public_url: cfg.public_url.clone(),
        timeout: Duration::ZERO,
        ca_pem: m.ca_pem.clone(),
    };
    let email_notifier = |to: &[String], from: &str| -> Result<Arc<dyn Notifier>, String> {
        let n = EmailNotifier::new(&email_cfg(to, from)).map_err(|e| e.0)?;
        Ok(Arc::new(n))
    };
    let email = if m.host.is_empty() || m.to.is_empty() {
        None
    } else {
        Some(email_notifier(&m.to, "").map_err(Error::Alerting)?)
    };
    let pd_url = |url: &str| {
        if url.is_empty() {
            cfg.pagerduty.url.clone()
        } else {
            url.to_string()
        }
    };
    let pagerduty = (!cfg.pagerduty.routing_key.is_empty()).then(|| {
        Arc::new(PagerDutyNotifier::new(
            cfg.pagerduty.routing_key.0.clone(),
            &cfg.pagerduty.url,
            &cfg.public_url,
        )) as Arc<dyn Notifier>
    });
    let mut named = BTreeMap::new();
    let d = &cfg.destinations;
    for (name, e) in &d.email {
        let desc = format!(
            "{} recipient{}: {}",
            e.to.len(),
            if e.to.len() == 1 { "" } else { "s" },
            e.to.join(", ")
        );
        let n = email_notifier(&e.to, &e.from)
            .map_err(|err| Error::Alerting(format!("[email.{name}]: {err}")))?;
        named.insert(
            format!("email:{name}"),
            NamedDestination {
                notifier: n,
                description: desc,
            },
        );
    }
    for (name, p) in &d.pagerduty {
        let n = PagerDutyNotifier::new(p.routing_key.clone(), &pd_url(&p.url), &cfg.public_url);
        named.insert(
            format!("pagerduty:{name}"),
            NamedDestination {
                notifier: Arc::new(n),
                description: format!("PagerDuty service (routing key from {})", p.key_source),
            },
        );
    }
    for (name, w) in &d.webhook {
        let n = WebhookNotifier::new(&w.url).with_public_url(&cfg.public_url);
        named.insert(
            format!("webhook:{name}"),
            NamedDestination {
                notifier: Arc::new(n),
                description: format!("webhook at {}", url_origin(&w.url)),
            },
        );
    }
    for (name, sd) in &d.slack {
        let (url, via) = if sd.webhook_url.is_empty() {
            (cfg.slack_url.as_str(), "the -slack-webhook-url webhook")
        } else {
            (sd.webhook_url.as_str(), "its own webhook")
        };
        let n = SlackNotifier::new(url, &sd.channel).with_public_url(&cfg.public_url);
        let ch = if sd.channel.is_empty() {
            "the webhook's channel".to_string()
        } else {
            sd.channel.clone()
        };
        named.insert(
            format!("slack:{name}"),
            NamedDestination {
                notifier: Arc::new(n),
                description: format!("Slack, {ch} via {via}"),
            },
        );
    }
    let router = Router {
        webhook: (!cfg.webhook_url.is_empty()).then(|| {
            Arc::new(WebhookNotifier::new(&cfg.webhook_url).with_public_url(&cfg.public_url))
                as Arc<dyn Notifier>
        }),
        slack: (!cfg.slack_url.is_empty()).then(|| {
            SlackNotifier::new(&cfg.slack_url, &cfg.slack_channel).with_public_url(&cfg.public_url)
        }),
        email,
        pagerduty,
        named,
        default: cfg.alert_default.clone(),
    };
    let bad = router.check(&router.default);
    if !bad.is_empty() {
        return Err(Error::Alerting(format!(
            "-alert-default {:?}: {}",
            router.default,
            bad.join("; ")
        )));
    }
    Ok(router)
}

/// Logs stored jobs whose `alert=` routes no longer resolve (e.g. a destination was removed
/// from the file since their inventory was pushed).
fn warn_unroutable(router: &Router, store: &dyn Store) {
    match store.jobs() {
        Err(e) => tracing::error!(err = %e, "checking alert routes"),
        Ok(jobs) => {
            for j in &jobs {
                if let Some(msg) = tick_controlplane::server::route_warning(router, j) {
                    tracing::warn!(host = %tick_controlplane::log_safe(&j.host), job = %tick_controlplane::log_safe(&j.id), "{msg}");
                }
            }
        }
    }
}

/// Drives the engine; it is the only place tickd uses a ticker.
async fn eval_loop(e: Arc<Engine>, every: Duration, cancel: CancellationToken) {
    let mut t = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = t.tick() => {
                if let Err(err) = e.evaluate(e.now(), &cancel).await
                    && !cancel.is_cancelled()
                {
                    tracing::error!(err = %tick_controlplane::log_safe(&err.to_string()), "evaluate");
                }
            }
        }
    }
}

/// Deletes runs older than `keep` (each job's newest run stays) now and every `every`.
/// `keep == 0` keeps runs forever.
async fn retention_loop(
    store: Arc<dyn Store>,
    keep: Duration,
    every: Duration,
    cancel: CancellationToken,
) {
    if keep.is_zero() {
        return;
    }
    let mut t = tokio::time::interval(every);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = t.tick() => {
                let Ok(keep) = jiff::SignedDuration::try_from(keep) else { return };
                let before = jiff::Timestamp::now()
                    .checked_sub(keep)
                    .unwrap_or(jiff::Timestamp::MIN);
                let s = store.clone();
                match tokio::task::spawn_blocking(move || s.delete_runs_before(before)).await {
                    Ok(Ok(0)) => {}
                    Ok(Ok(n)) => tracing::info!(deleted = n, before = %before, "run retention"),
                    Ok(Err(e)) => tracing::error!(err = %e, "run retention"),
                    Err(e) => tracing::error!(err = %e, "run retention"),
                }
            }
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `tickd jobs|runs|alerts|audit|mcp`: a client of a running tickd. Server flags all start
    // with '-', so a bare word is always a command.
    if let Some(cmd) = args
        .first()
        .filter(|a| client::COMMANDS.contains(&a.as_str()))
    {
        std::process::exit(client::main(cmd, &args[1..]));
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("tickd: runtime: {e}");
            std::process::exit(1);
        }
    };
    let getenv = |k: &str| std::env::var(k).ok();
    match rt.block_on(run(&args, &getenv, shutdown_signal(), None)) {
        Ok(()) => {}
        Err(Error::Config(ConfigError::Help(usage))) => {
            eprint!("{usage}");
        }
        Err(e @ Error::Config(_)) => {
            eprintln!("tickd: {e}\n\n{}", config::usage());
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("tickd: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod client_tests;
#[cfg(test)]
mod tests;
