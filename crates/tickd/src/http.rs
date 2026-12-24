//! tickd's HTTP/1 accept loop. `axum::serve` sets no timeouts, so a client sending headers one
//! byte at a time (slowloris) held its connection, and a task, forever. Here every connection
//! gets a header-read timeout (which also ends idle keep-alive connections), every request a
//! deadline for its body and answer, and the number of open connections is capped: past the
//! cap, new clients wait in the listen backlog until a connection closes. So that one client
//! cannot take every slot, each client address (IPv6: each /64, as the ping limiter groups
//! them) may hold at most `max_connections_per_ip` of them; past that its new connections
//! are closed as soon as they are accepted. The address is the TCP peer: behind a reverse
//! proxy it is the proxy's for every client (`X-Forwarded-For` is not trusted), so there the
//! cap limits the proxy as a whole and should be raised, or set to 0 with limits at the proxy.
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tick_controlplane::log_safe;
use tick_controlplane::server::limiter_key;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// The connection limits (see the `-header-timeout`, `-request-timeout`,
/// `-max-connections` and `-max-connections-per-ip` flags).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub header_timeout: Duration,
    pub request_timeout: Duration,
    pub max_connections: usize,
    /// Open connections per client address (IPv6: per /64); 0 or `usize::MAX`: no limit.
    pub max_connections_per_ip: usize,
}

/// How often a refused address is logged at most.
pub const PER_IP_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Addresses remembered for [`PER_IP_LOG_INTERVAL`]; past this, refusals of new addresses
/// are not logged until old entries expire.
const PER_IP_LOG_MAX_ADDRS: usize = 10_000;

/// Counts open connections per client address. An address's entry exists only while it has
/// open connections, so the table holds at most `max_connections` entries.
#[derive(Debug)]
pub struct PerIp {
    max: usize,
    open: Mutex<HashMap<IpAddr, usize>>,
    logged: Mutex<HashMap<IpAddr, Instant>>,
}

/// One open connection of an address; dropping it frees the slot.
#[derive(Debug)]
pub struct IpSlot {
    owner: Arc<PerIp>,
    key: IpAddr,
}

impl PerIp {
    /// A counter allowing `max` connections per address (0 = no limit).
    pub fn new(max: usize) -> Arc<Self> {
        Arc::new(PerIp {
            max: if max == 0 { usize::MAX } else { max },
            open: Mutex::default(),
            logged: Mutex::default(),
        })
    }

    /// A slot for a connection from `ip`, or `None` if its address group is at the cap.
    pub fn acquire(self: &Arc<Self>, ip: IpAddr) -> Option<IpSlot> {
        let key = limiter_key(Some(ip));
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let n = open.entry(key).or_insert(0);
        if *n >= self.max {
            return None;
        }
        *n += 1;
        Some(IpSlot {
            owner: self.clone(),
            key,
        })
    }

    /// Open connections of `ip`'s address group.
    #[cfg(test)]
    pub fn open(&self, ip: IpAddr) -> usize {
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        open.get(&limiter_key(Some(ip))).copied().unwrap_or(0)
    }

    /// Whether a refusal for `ip` should be logged now (at most once per
    /// [`PER_IP_LOG_INTERVAL`] per address group).
    pub fn should_log(&self, ip: IpAddr, now: Instant) -> bool {
        let key = limiter_key(Some(ip));
        let mut logged = self.logged.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = logged.get(&key)
            && now.saturating_duration_since(*last) < PER_IP_LOG_INTERVAL
        {
            return false;
        }
        if !logged.contains_key(&key) && logged.len() >= PER_IP_LOG_MAX_ADDRS {
            logged.retain(|_, t| now.saturating_duration_since(*t) < PER_IP_LOG_INTERVAL);
            if logged.len() >= PER_IP_LOG_MAX_ADDRS {
                return false;
            }
        }
        logged.insert(key, now);
        true
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut open = self.owner.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = open.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.key);
            }
        }
    }
}

/// The largest `-max-connections` (a semaphore's permits are counted in u32).
pub const MAX_CONNECTIONS: usize = 1 << 20;

fn timed_out() -> Response {
    let mut resp = (
        StatusCode::REQUEST_TIMEOUT,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        "{\"error\":\"request timed out\"}\n",
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    resp
}

/// Serves `app` on `ln` until `stop` fires, then lets open connections finish their current
/// request and returns once all are closed. Each request carries the client's address as
/// [`ConnectInfo`].
pub async fn serve(
    ln: TcpListener,
    app: axum::Router,
    limits: Limits,
    stop: CancellationToken,
) -> std::io::Result<()> {
    let max = limits.max_connections.clamp(1, MAX_CONNECTIONS);
    let permits = Arc::new(Semaphore::new(max));
    let per_ip = PerIp::new(limits.max_connections_per_ip);
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_timeout);
    loop {
        let permit = tokio::select! {
            _ = stop.cancelled() => break,
            p = permits.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break,
            },
        };
        let (sock, peer) = tokio::select! {
            _ = stop.cancelled() => break,
            r = ln.accept() => match r {
                Ok(x) => x,
                Err(e) => {
                    // E.g. out of file descriptors: back off instead of spinning.
                    tracing::error!(err = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let Some(slot) = per_ip.acquire(peer.ip()) else {
            // Closed at once: the client learns nothing but that it has too many open.
            drop(sock);
            if per_ip.should_log(peer.ip(), Instant::now()) {
                let group = limiter_key(Some(peer.ip())).to_string();
                tracing::warn!(
                    addr = %log_safe(&group),
                    limit = limits.max_connections_per_ip,
                    "connection refused: too many open connections from this address (logged once a minute per address)"
                );
            }
            continue;
        };
        let app = app.clone();
        let deadline = limits.request_timeout;
        let svc =
            hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
                req.extensions_mut().insert(ConnectInfo(peer));
                let app = app.clone();
                async move {
                    match tokio::time::timeout(deadline, app.oneshot(req)).await {
                        Ok(Ok(resp)) => Ok::<_, Infallible>(resp),
                        Ok(Err(never)) => match never {},
                        Err(_) => Ok(timed_out()),
                    }
                }
            });
        let conn = builder.serve_connection(TokioIo::new(sock), svc);
        let stop = stop.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _slot = slot;
            let mut conn = std::pin::pin!(conn);
            tokio::select! {
                r = conn.as_mut() => {
                    if let Err(e) = r {
                        tracing::debug!(%peer, err = %e, "connection closed");
                    }
                }
                _ = stop.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }
    // Every connection task holds a permit until it ends.
    let _ = permits.acquire_many(max as u32).await;
    Ok(())
}
