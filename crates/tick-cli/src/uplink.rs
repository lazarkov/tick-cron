//! Reporting to tickd: flags/env for the control-plane connection and a thin wrapper around the
//! uplink client that maps local job names to control-plane job IDs. With no server configured
//! nothing here runs and the agent behaves exactly as without a control plane.
use crate::App;
use crate::flags::FlagSet;
use crossbeam_channel::{Receiver, Sender, select};
use jiff::tz::TimeZone;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tick_api::{JobSpec, Run, RunEvent};
use tick_executor::Context;
use tick_scheduler::LogFn;

pub const ENV_SERVER: &str = "TICK_SERVER";
pub const ENV_TOKEN: &str = "TICK_TOKEN";
pub const ENV_TOKEN_FILE: &str = "TICK_TOKEN_FILE";
pub const ENV_HOST: &str = "TICK_HOST";
pub const ENV_SPOOL: &str = "TICK_SPOOL";

/// What went wrong talking to tickd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UplinkError {
    /// Not delivered now, but kept in the spool for a later attempt.
    Spooled(String),
    /// Rejected or failed for good.
    Other(String),
}

impl fmt::Display for UplinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UplinkError::Spooled(m) | UplinkError::Other(m) => f.write_str(m),
        }
    }
}

/// The control-plane client, as `tick-cli` uses it (implemented over `tick_uplink::Client`).
pub trait Uplink: Send + Sync {
    /// Queues a run event for delivery. Never blocks on the network.
    fn enqueue(&self, ev: RunEvent);
    /// Replaces this host's job inventory on tickd.
    fn push_inventory(&self, ctx: &Context, jobs: &[JobSpec]) -> Result<(), UplinkError>;
    /// Delivers queued and spooled events every `every` until `ctx` ends.
    fn run(&self, ctx: &Context, every: Duration);
    /// Delivers queued and spooled events now.
    fn flush(&self, ctx: &Context) -> Result<(), UplinkError>;
    /// Events waiting in the buffer and the spool.
    fn pending(&self) -> Result<usize, String>;
}

/// An uplink that drops everything (for embedding `tick-cli` without a control plane).
pub struct NoopUplink;

impl Uplink for NoopUplink {
    fn enqueue(&self, _: RunEvent) {}
    fn push_inventory(&self, _: &Context, _: &[JobSpec]) -> Result<(), UplinkError> {
        Ok(())
    }
    fn run(&self, ctx: &Context, _: Duration) {
        let _ = ctx.done().recv();
    }
    fn flush(&self, _: &Context) -> Result<(), UplinkError> {
        Ok(())
    }
    fn pending(&self) -> Result<usize, String> {
        Ok(0)
    }
}

/// The control-plane connection settings (`tick_uplink::Config` plus retry hints).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UplinkConfig {
    pub url: String,
    pub host: String,
    pub token: String,
    pub spool_dir: PathBuf,
    /// Delivery attempts per flush (0 = the client's default).
    pub attempts: u32,
    /// First retry backoff (zero = the client's default).
    pub base_backoff: Duration,
    pub max_backoff: Duration,
}

/// Creates uplink clients.
pub type UplinkFactory =
    Arc<dyn Fn(&UplinkConfig) -> Result<Arc<dyn Uplink>, String> + Send + Sync>;

/// Defines the control-plane flags shared by run, exec and shadow, defaulting to the env vars.
pub fn add_uplink_flags(fs: &mut FlagSet, app: &App) {
    let env = |k: &str| app.getenv(k).unwrap_or_default();
    fs.string(
        "server",
        &env(ENV_SERVER),
        &format!("tickd URL to report runs to; empty: local only (env {ENV_SERVER})"),
    );
    fs.string(
        "token",
        &env(ENV_TOKEN),
        &format!("per-host bearer token for --server (env {ENV_TOKEN}; prefer --token-file)"),
    );
    fs.string(
        "token-file",
        &env(ENV_TOKEN_FILE),
        &format!("file containing the bearer token (env {ENV_TOKEN_FILE})"),
    );
    fs.string(
        "host",
        &env(ENV_HOST),
        &format!("host name reported to tickd (env {ENV_HOST}; default: hostname)"),
    );
    fs.string(
        "spool",
        &env(ENV_SPOOL),
        &format!("spool directory for undelivered reports (env {ENV_SPOOL}; default: next to the journal)"),
    );
}

/// The uplink configuration from parsed flags, or `None` when no server is configured.
pub fn uplink_config(fs: &FlagSet, journal_path: &Path) -> Result<Option<UplinkConfig>, String> {
    let server = fs.get_str("server");
    if server.trim().is_empty() {
        return Ok(None);
    }
    if !plaintext_ok(&server) {
        return Err(format!(
            "--server {server}: plain http:// would send the host token unencrypted; use https:// (http:// is allowed only to this machine, spelled http://localhost or http://127.0.0.1)"
        ));
    }
    let mut tok = fs.get_str("token").trim().to_string();
    let tf = fs.get_str("token-file");
    if !tf.is_empty() {
        let b = std::fs::read_to_string(&tf).map_err(|e| {
            format!(
                "--token-file: open {tf}: {}",
                tick_executor::proc::io_error(&e)
            )
        })?;
        tok = b.trim().to_string();
    }
    if tok.is_empty() {
        return Err(format!(
            "--server needs a token: set --token-file, --token or {ENV_TOKEN}"
        ));
    }
    let mut host = fs.get_str("host");
    if host.is_empty() {
        host = tick_executor::hostname();
    }
    let spool = fs.get_str("spool");
    let spool_dir = if spool.is_empty() {
        journal_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("spool")
    } else {
        PathBuf::from(spool)
    };
    Ok(Some(UplinkConfig {
        url: server,
        host,
        token: tok,
        spool_dir,
        ..UplinkConfig::default()
    }))
}

/// Whether `url` is safe for a bearer token: https, or http to this machine only. An
/// allow-list on the spelling, stricter than the client's URL parser (which accepts
/// `HTTP://`, `http:host`, backslashes, embedded tabs): anything else is refused. The helper
/// checks the parsed URL again before it sends anything.
pub fn plaintext_ok(url: &str) -> bool {
    let url = url.trim();
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return true;
    }
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let name = if let Some(v6) = host.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    name == "localhost"
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The control-plane job ID for a local job name: unique across hosts.
pub fn wire_id(host: &str, job: &str) -> String {
    format!("{host}:{job}")
}

/// Sends runs and inventory to tickd through an [`Uplink`].
pub struct Reporter {
    pub(crate) c: Arc<dyn Uplink>,
    pub host: String,
    /// Flush interval of the background loop.
    pub every: Duration,
    logf: LogFn,
    inv_tx: Sender<Vec<JobSpec>>,
    inv_rx: Receiver<Vec<JobSpec>>,
    running: Mutex<Option<(Context, Vec<JoinHandle<()>>)>>,
}

impl Reporter {
    /// A reporter for `cfg`, using `factory` to create the client. `every` zero = 10s.
    pub fn new(
        factory: &UplinkFactory,
        cfg: &UplinkConfig,
        every: Duration,
        logf: LogFn,
    ) -> Result<Arc<Reporter>, String> {
        let c = factory(cfg)?;
        let every = if every.is_zero() {
            Duration::from_secs(10)
        } else {
            every
        };
        let (inv_tx, inv_rx) = crossbeam_channel::bounded(1);
        Ok(Arc::new(Reporter {
            c,
            host: cfg.host.clone(),
            every,
            logf,
            inv_tx,
            inv_rx,
            running: Mutex::new(None),
        }))
    }

    fn event(&self, mut run: Run) -> RunEvent {
        run.job_id = wire_id(&self.host, &run.job_id);
        run.host = self.host.clone();
        RunEvent { run }
    }

    /// Queues a run for delivery. Safe for concurrent use.
    pub fn record(&self, run: &Run) {
        self.c.enqueue(self.event(run.clone()));
    }

    /// Queues an inventory push; a newer inventory replaces one not yet sent.
    pub fn set_inventory(&self, jobs: Vec<JobSpec>) {
        let mut jobs = jobs;
        loop {
            match self.inv_tx.try_send(jobs) {
                Ok(()) => return,
                Err(e) => jobs = e.into_inner(),
            }
            let _ = self.inv_rx.try_recv(); // drop the stale one
        }
    }

    /// Runs the delivery loop and the inventory pusher until [`Reporter::stop`].
    pub fn start(self: &Arc<Self>) {
        let ctx = Context::new();
        let (r1, c1) = (self.clone(), ctx.clone());
        let deliver = std::thread::spawn(move || r1.c.run(&c1, r1.every));
        let (r2, c2) = (self.clone(), ctx.clone());
        let pusher = std::thread::spawn(move || {
            loop {
                select! {
                    recv(c2.done()) -> _ => return,
                    recv(r2.inv_rx) -> jobs => if let Ok(jobs) = jobs { r2.push_inventory(&c2, &jobs) },
                }
            }
        });
        *self.running.lock().unwrap_or_else(|p| p.into_inner()) =
            Some((ctx, vec![deliver, pusher]));
    }

    /// Pushes an inventory now, logging the outcome.
    pub fn push_inventory(&self, ctx: &Context, jobs: &[JobSpec]) {
        match self.c.push_inventory(ctx, jobs) {
            Ok(()) => (self.logf)(&format!(
                "uplink: pushed inventory of {} job(s)",
                jobs.len()
            )),
            Err(UplinkError::Spooled(e)) => {
                if !ctx.is_done() {
                    (self.logf)(&format!(
                        "uplink: control plane unreachable; inventory spooled: {e}"
                    ));
                }
            }
            Err(UplinkError::Other(e)) => (self.logf)(&format!("uplink: inventory rejected: {e}")),
        }
    }

    /// Ends the background loops, then pushes a still-queued inventory and flushes buffered runs
    /// within `timeout`. Whatever cannot be delivered stays in the spool for the next start.
    pub fn stop(&self, timeout: Duration) {
        if let Some((ctx, handles)) = self
            .running
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            ctx.cancel();
            for h in handles {
                let _ = h.join();
            }
        }
        let ctx = Context::new().with_timeout(timeout);
        if let Ok(jobs) = self.inv_rx.try_recv() {
            self.push_inventory(&ctx, &jobs);
        }
        self.flush(&ctx);
    }

    /// Delivers buffered and spooled runs now, logging (never failing) on problems.
    pub fn flush(&self, ctx: &Context) {
        if let Err(e) = self.c.flush(ctx) {
            match self.c.pending() {
                Ok(n) if n > 0 => (self.logf)(&format!(
                    "uplink: {n} run event(s) spooled for later delivery: {e}"
                )),
                _ => (self.logf)(&format!("uplink: {e}")),
            }
        }
    }
}

// ---- time zones ----

/// The host's IANA zone name, sent with every job that sets no CRON_TZ, so the control plane
/// evaluates schedules in the zone the agent runs them in.
pub fn local_zone_name(app: &App) -> String {
    detect_zone(
        &|k| app.getenv(k).unwrap_or_default(),
        &|p| {
            std::fs::read_link(p)
                .map(|t| t.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())
        },
        &|p| std::fs::read(p).map_err(|e| e.to_string()),
        Some(&tick_cronexpr::local()),
    )
}

/// Finds the IANA name of the local zone: `$TZ`, the `/etc/localtime` symlink, `/etc/timezone`,
/// or "UTC" when the local zone is UTC. It returns "" if none is known.
pub fn detect_zone(
    getenv: &dyn Fn(&str) -> String,
    readlink: &dyn Fn(&str) -> Result<String, String>,
    read_file: &dyn Fn(&str) -> Result<Vec<u8>, String>,
    local: Option<&TimeZone>,
) -> String {
    let valid = |name: &str| -> String {
        let name = name.strip_prefix(':').unwrap_or(name).trim();
        if name.is_empty() || name == "Local" || name.starts_with('/') {
            return String::new();
        }
        if jiff::tz::db().get(name).is_err() {
            return String::new();
        }
        name.to_string()
    };
    let n = valid(&getenv("TZ"));
    if !n.is_empty() {
        return n;
    }
    if let Ok(target) = readlink("/etc/localtime")
        && let Some(i) = target.rfind("zoneinfo/")
    {
        let n = valid(&target[i + "zoneinfo/".len()..]);
        if !n.is_empty() {
            return n;
        }
    }
    if let Ok(b) = read_file("/etc/timezone") {
        let n = valid(&String::from_utf8_lossy(&b));
        if !n.is_empty() {
            return n;
        }
    }
    if let Some(tz) = local {
        let info = tz.to_offset_info(jiff::Timestamp::now());
        if info.offset().seconds() == 0
            && (info.abbreviation() == "UTC" || tz.iana_name() == Some("UTC"))
        {
            return "UTC".to_string();
        }
    }
    String::new()
}
