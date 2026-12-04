//! `tickd` is the Tick control plane: it ingests runs and heartbeats from agents, knows every
//! job's expected schedule, alerts on failed, missed and too-long runs, and keeps history and
//! an audit log. Port of the Go `cmd/tickd`.
//!
//! Every flag can also be set through the environment variable shown in its usage text.
//! Prefer `TICKD_ADMIN_TOKEN` over `-admin-token` so the token does not show up in `ps`.
#![forbid(unsafe_code)]

mod config;

use config::{Config, ConfigError, parse_config};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tick_controlplane::{
    AsyncNotifier, CronNextFire, Engine, EngineConfig, Router, ServerConfig, SlackNotifier,
    SqliteStore, Store, WebhookNotifier,
};
use tokio_util::sync::CancellationToken;

/// How long shutdown waits for in-flight requests and queued alert notifications.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);
/// Alert notifications buffered for delivery.
const NOTIFY_QUEUE: usize = 1024;

/// Why tickd stopped.
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("-default-tz: {0}")]
    Timezone(String),
    #[error("{0}")]
    Store(#[from] tick_controlplane::StoreError),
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

/// Starts tickd and runs until `shutdown` completes, then shuts down gracefully.
/// `on_listen`, if set, receives the bound address (used by tests).
async fn run(
    args: &[String],
    getenv: &(dyn Fn(&str) -> Option<String> + Sync),
    shutdown: impl Future<Output = ()>,
    on_listen: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
) -> Result<(), Error> {
    let cfg = parse_config(args, getenv)?;
    let tz =
        jiff::tz::TimeZone::get(&cfg.default_tz).map_err(|e| Error::Timezone(e.to_string()))?;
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
    let router = Router {
        webhook: (!cfg.webhook_url.is_empty()).then(|| {
            Arc::new(WebhookNotifier::new(&cfg.webhook_url)) as Arc<dyn tick_controlplane::Notifier>
        }),
        slack: (!cfg.slack_url.is_empty())
            .then(|| SlackNotifier::new(&cfg.slack_url, &cfg.slack_channel)),
        default: cfg.alert_default.clone(),
    };
    let notifier = Arc::new(AsyncNotifier::new(Arc::new(router), NOTIFY_QUEUE));
    let mut ec = EngineConfig::new(store.clone(), Arc::new(CronNextFire::new(tz)));
    ec.notifier = Some(notifier.clone());
    ec.grace = cfg.grace;
    let engine = Arc::new(Engine::new(ec));
    if cfg.admin_token.is_empty() {
        tracing::warn!(
            "no admin token configured: admin endpoints (queries, host tokens) are disabled"
        );
    }
    let mut sc = ServerConfig::new(store, engine.clone());
    sc.admin_token = cfg.admin_token.clone();
    sc.max_body_bytes = cfg.max_body_bytes;
    let app = tick_controlplane::router(sc);

    let addr = listen_addr(&cfg.listen);
    let ln = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| Error::Listen(addr.clone(), e))?;
    let bound = ln.local_addr().map_err(|e| Error::Listen(addr, e))?;
    tracing::info!(addr = %bound, db = %cfg.db, alert_default = %cfg.alert_default, "tickd listening");
    if let Some(f) = on_listen {
        f(bound);
    }

    let stop_http = CancellationToken::new();
    let stop = stop_http.clone();
    let mut server = tokio::spawn(async move {
        axum::serve(ln, app)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await
    });
    let stop_eval = CancellationToken::new();
    let eval = tokio::spawn(eval_loop(engine, cfg.eval_interval, stop_eval.clone()));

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
                    tracing::error!(err = %err, "evaluate");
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
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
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
mod tests;
