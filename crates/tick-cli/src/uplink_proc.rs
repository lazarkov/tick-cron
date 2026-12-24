//! [`Uplink`] over the `tick-uplink` helper process (protocol: [`tick_api::helper`]). The agent
//! links no HTTP or TLS code: that lives in the helper, which runs only with `--server`.
//!
//! A helper that dies is started again on the next request; events it had buffered but not yet
//! spooled are lost (it spools them itself on any orderly end, including the agent's exit).
//!
//! As root on Linux, when the system user [`HELPER_USER`] exists (the packages create it), the
//! helper runs as that user with a minimal environment: the one process that talks to the
//! network holds no root rights. Its spool directory is created and handed to that user at each
//! start (see [`prepare_spool`]) and passed to it as an open descriptor (the helper is told to
//! use `/proc/self/fd/3`), so it needs no access to the directories above it: next to the
//! journal, that is `/var/lib/tick`, which stays 0700 root. Without the user the helper runs as
//! root, as before, and the agent logs once that creating it is recommended. Only a user that
//! is truly absent means that: when looking it up fails (an NSS outage), the helper is not
//! started (and is tried again later), and before a root helper uses a spool directory an
//! earlier `tick-uplink` helper owned, it is taken back by root (see [`prepare_root_spool`];
//! the helper itself never follows or blocks on what was left in it).
use crate::uplink::{Uplink, UplinkConfig, UplinkError};
use crossbeam_channel::{Sender, select};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tick_api::helper::{HelperConfig, Reply, Request};
use tick_api::{JobSpec, RunEvent};
use tick_executor::Context;
use tick_executor::supervise::Managed;

/// The helper's name, looked up next to the `tick` executable, then on `PATH`.
pub const HELPER: &str = "tick-uplink";
/// Overrides the helper's path.
pub const ENV_HELPER: &str = "TICK_UPLINK_BIN";

/// The system user the helper runs as when root starts it (if it exists).
pub const HELPER_USER: &str = "tick-uplink";

/// A connection to a helper: its input, its output, and the process (if it is one).
pub struct Conn {
    pub tx: Box<dyn Write + Send>,
    pub rx: Box<dyn BufRead + Send>,
    /// Managed, so the orphan reaper leaves it to us (see `tick_executor::supervise`).
    pub child: Option<Managed>,
    /// The spool path the helper must be told, if not the configured one (a passed descriptor).
    pub spool_dir: Option<String>,
}

/// Starts helpers, given the configured spool directory.
pub type SpawnFn = Arc<dyn Fn(&Path) -> std::io::Result<Conn> + Send + Sync>;

/// The helper executable: `$TICK_UPLINK_BIN`, else `tick-uplink` beside the running `tick`,
/// else `tick-uplink` on `PATH`. As root it is never looked up on `PATH` (a directory there
/// could be writable by someone else): an absolute `$TICK_UPLINK_BIN`, beside `tick`, or the
/// packaged `/usr/lib/tick/tick-uplink`.
pub fn helper_path(getenv: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    helper_path_for(getenv, tick_executor::is_root())
}

/// [`helper_path`] for a given privilege (tests).
pub fn helper_path_for(getenv: &dyn Fn(&str) -> Option<String>, root: bool) -> PathBuf {
    if let Some(p) = getenv(ENV_HELPER).filter(|p| !p.is_empty())
        && (!root || p.starts_with('/'))
    {
        return PathBuf::from(p);
    }
    let beside = std::env::current_exe()
        .ok()
        .map(|e| e.with_file_name(HELPER));
    if let Some(p) = beside.as_ref().filter(|p| p.is_file()) {
        return p.clone();
    }
    if root {
        return [PACKAGED_HELPER, "/usr/libexec/tick/tick-uplink"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from(PACKAGED_HELPER));
    }
    PathBuf::from(HELPER)
}

/// Where packages install the helper.
pub const PACKAGED_HELPER: &str = "/usr/lib/tick/tick-uplink";

/// Runs `bin` as the helper; its stderr is the agent's. As root, as [`HELPER_USER`] if it
/// exists (Linux; see the module docs).
pub fn command_spawner(bin: PathBuf) -> SpawnFn {
    Arc::new(move |spool: &Path| {
        let mut cmd = Command::new(&bin);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut spool_dir = None;
        // Kept open until spawn returns: the child gets it as descriptor 3.
        let mut _dir_fd = None;
        match helper_account()? {
            Account::Helper(cred) => {
                let dir = prepare_spool(spool, &cred).map_err(|e| {
                    std::io::Error::new(
                        e.kind(),
                        format!("spool {} for {HELPER_USER}: {e}", spool.display()),
                    )
                })?;
                tick_executor::proc::pass_fd(&mut cmd, std::os::fd::AsFd::as_fd(&dir), 3);
                cmd.env_clear().envs(helper_env(&|k| std::env::var(k).ok()));
                tick_executor::proc::apply_credential_in(&mut cmd, &cred, Path::new("/"));
                spool_dir = Some("/proc/self/fd/3".to_string());
                _dir_fd = Some(dir);
            }
            Account::Root => {
                prepare_root_spool(spool).map_err(|e| {
                    std::io::Error::new(e.kind(), format!("spool {}: {e}", spool.display()))
                })?;
            }
            Account::Same => {}
        }
        let mut child = tick_executor::supervise::spawn(&mut cmd)
            .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", bin.display())))?;
        let tx = Box::new(child.child().stdin.take().expect("piped stdin"));
        let rx = Box::new(std::io::BufReader::new(
            child.child().stdout.take().expect("piped stdout"),
        ));
        Ok(Conn {
            tx,
            rx,
            child: Some(child),
            spool_dir,
        })
    })
}

/// Who the helper runs as.
enum Account {
    /// [`HELPER_USER`] (this process is root on Linux and the user exists).
    Helper(tick_executor::proc::Credential),
    /// Root itself: this process is root on Linux and [`HELPER_USER`] does not exist.
    Root,
    /// Whoever this process is (not root, or not Linux).
    Same,
}

/// The account to run the helper as (see [`Account`]). Logs once when root has to run it
/// itself. A failed lookup is an error, not "no such user": running a root helper in a spool
/// directory the helper user owns, because NSS had a bad moment, is what must not happen.
fn helper_account() -> std::io::Result<Account> {
    if !cfg!(target_os = "linux") || !tick_executor::is_root() {
        return Ok(Account::Same);
    }
    let lookup = nix::unistd::User::from_name(HELPER_USER)
        .map_err(|e| e.desc().to_string())
        .and_then(|u| match u {
            Some(u) if !u.uid.is_root() => {
                tick_executor::proc::credential_for(HELPER_USER).map(|c| c.map(Account::Helper))
            }
            _ => Ok(None),
        });
    match lookup {
        Ok(Some(a)) => Ok(a),
        Ok(None) => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                eprintln!(
                    "tick: uplink: no system user {HELPER_USER}: the helper runs as root; creating it is recommended (useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin {HELPER_USER})"
                );
            });
            Ok(Account::Root)
        }
        Err(e) => {
            let msg = format!(
                "looking up the system user {HELPER_USER} failed ({e}); not starting the helper (as root or otherwise) until it can be looked up"
            );
            log_limited(&msg);
            Err(std::io::Error::other(msg))
        }
    }
}

/// Logs `msg` to stderr, at most once a minute (a helper is restarted every second).
fn log_limited(msg: &str) {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
        *last = Some(std::time::Instant::now());
        eprintln!("tick: uplink: {msg}");
    }
}

/// Before a root helper uses `dir`: creates it (0700) if needed and, if it is not root's (an
/// earlier helper ran as [`HELPER_USER`], which was since removed), takes it back: owner root,
/// mode 0700, so that account can no longer add to it. What it left in it stays, but the helper
/// reads spool files only as regular, single-link files of bounded size, never through a link.
#[cfg(target_os = "linux")]
pub fn prepare_root_spool(dir: &Path) -> std::io::Result<()> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::{Mode, fchmod, fstat};
    use nix::unistd::{Gid, Uid, fchown};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let errno = |e: nix::errno::Errno| std::io::Error::from_raw_os_error(e as i32);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let d = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(dir)?;
    let st = fstat(&d).map_err(errno)?;
    if st.st_uid != 0 || st.st_gid != 0 || st.st_mode & 0o077 != 0 {
        fchown(&d, Some(Uid::from_raw(0)), Some(Gid::from_raw(0))).map_err(errno)?;
        fchmod(&d, Mode::from_bits_truncate(0o700)).map_err(errno)?;
        eprintln!(
            "tick: uplink: took back the spool directory {} for root (it was uid {})",
            dir.display(),
            st.st_uid
        );
    }
    Ok(())
}

/// Not Linux: the helper never runs as another user there.
#[cfg(not(target_os = "linux"))]
pub fn prepare_root_spool(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The helper's environment when it runs as [`HELPER_USER`]: a fixed `PATH`, `HOME`, and the
/// proxy and time-zone settings it may need, nothing else of root's.
pub fn helper_env(getenv: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let mut env = vec![
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
        ("HOME".to_string(), "/nonexistent".to_string()),
    ];
    for k in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "TZ",
    ] {
        if let Some(v) = getenv(k) {
            env.push((k.to_string(), v));
        }
    }
    env
}

/// Creates `dir` (0700) if needed and gives it, and the root-owned spool files already in it,
/// to `cred`'s user, so the helper can read, write and delete them. Returns the directory, open
/// (never through a symlink), to pass to the helper. Files are re-owned through descriptors
/// opened without following links, and only single-link regular files owned by root: the
/// directory is the helper user's, so a link it planted must not make root re-own another file.
#[cfg(target_os = "linux")]
pub fn prepare_spool(
    dir: &Path,
    cred: &tick_executor::proc::Credential,
) -> std::io::Result<std::fs::File> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::{Mode, SFlag, fchmod, fstat};
    use nix::unistd::{Gid, Uid, fchown};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let errno = |e: nix::errno::Errno| std::io::Error::from_raw_os_error(e as i32);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let d = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(dir)?;
    let (uid, gid) = (Uid::from_raw(cred.uid), Gid::from_raw(cred.gid));
    fchown(&d, Some(uid), Some(gid)).map_err(errno)?;
    fchmod(&d, Mode::from_bits_truncate(0o700)).map_err(errno)?;
    for e in std::fs::read_dir(dir)? {
        let name = e?.file_name();
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let Ok(f) = openat(&d, name.as_os_str(), flags, Mode::empty()) else {
            continue; // a symlink, or gone
        };
        let Ok(st) = fstat(&f) else { continue };
        let regular = SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG;
        if regular && st.st_nlink == 1 && st.st_uid == 0 {
            fchown(&f, Some(uid), Some(gid)).map_err(errno)?;
        }
    }
    Ok(d)
}

/// Not Linux: the helper never switches users there.
#[cfg(not(target_os = "linux"))]
pub fn prepare_spool(
    _dir: &Path,
    _cred: &tick_executor::proc::Credential,
) -> std::io::Result<std::fs::File> {
    Err(std::io::Error::other("not supported on this system"))
}

type Waiters = Arc<Mutex<HashMap<u64, Sender<Reply>>>>;

struct Live {
    tx: Box<dyn Write + Send>,
    waiters: Waiters,
    dead: Arc<AtomicBool>,
    child: Option<Managed>,
}

impl Live {
    fn stop(mut self) {
        drop(self.tx); // end of input: the helper spools what it holds and exits
        if let Some(c) = &mut self.child {
            let _ = c.wait();
        }
    }
}

/// [`Uplink`] over a helper process.
pub struct ProcessUplink {
    cfg: HelperConfig,
    spawn: SpawnFn,
    live: Mutex<Option<Live>>,
    next: AtomicU64,
}

impl ProcessUplink {
    /// Starts a helper for `cfg` and waits for it to accept the settings, so a bad URL or
    /// spool directory fails here, as with an in-process client.
    pub fn start(cfg: &UplinkConfig, spawn: SpawnFn) -> Result<ProcessUplink, String> {
        let u = ProcessUplink {
            cfg: HelperConfig {
                url: cfg.url.clone(),
                host: cfg.host.clone(),
                token: cfg.token.clone(),
                spool_dir: cfg.spool_dir.to_string_lossy().into_owned(),
                attempts: cfg.attempts,
                base_backoff_ms: cfg.base_backoff.as_millis() as u64,
                max_backoff_ms: cfg.max_backoff.as_millis() as u64,
            },
            spawn,
            live: Mutex::new(None),
            next: AtomicU64::new(1),
        };
        let live = u.connect()?;
        *u.lock() = Some(live);
        Ok(u)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Live>> {
        self.live.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Starts a helper, sends the settings and starts the reply reader.
    fn connect(&self) -> Result<Live, String> {
        let spool = PathBuf::from(&self.cfg.spool_dir);
        let mut c = (self.spawn)(&spool).map_err(|e| format!("uplink: start helper: {e}"))?;
        let line = match c.spool_dir.take() {
            Some(d) => serde_json::to_vec(&HelperConfig {
                spool_dir: d,
                ..self.cfg.clone()
            }),
            None => serde_json::to_vec(&self.cfg),
        };
        let mut line = line.map_err(|e| e.to_string())?;
        line.push(b'\n');
        let mut first = String::new();
        let ok = c.tx.write_all(&line).and_then(|()| c.tx.flush()).is_ok()
            && c.rx.read_line(&mut first).is_ok_and(|n| n > 0);
        let reply: Option<Reply> = serde_json::from_str(&first).ok();
        match reply {
            Some(r) if ok && r.err.is_empty() => {}
            Some(r) => {
                Live::stop(Live {
                    tx: c.tx,
                    waiters: Waiters::default(),
                    dead: Arc::default(),
                    child: c.child,
                });
                return Err(r.err);
            }
            None => {
                if let Some(ch) = &mut c.child {
                    let _ = ch.kill();
                    let _ = ch.wait();
                }
                return Err("uplink: the helper exited during start".to_string());
            }
        }
        let waiters = Waiters::default();
        let dead = Arc::new(AtomicBool::new(false));
        let (w, d, mut rx) = (waiters.clone(), dead.clone(), c.rx);
        std::thread::spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match rx.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let Ok(r) = serde_json::from_str::<Reply>(&line) else {
                    continue;
                };
                let waiter = w.lock().unwrap_or_else(|p| p.into_inner()).remove(&r.id);
                if let Some(tx) = waiter {
                    let _ = tx.send(r);
                }
            }
            d.store(true, Ordering::SeqCst);
            // Waiting callers see the helper is gone.
            w.lock().unwrap_or_else(|p| p.into_inner()).clear();
        });
        Ok(Live {
            tx: c.tx,
            waiters,
            dead,
            child: c.child,
        })
    }

    /// Writes `req`, starting a helper first if there is none (or it died). `waiter` is
    /// registered before the write so the reply cannot be missed.
    fn send(&self, req: &Request, waiter: Option<(u64, Sender<Reply>)>) -> Result<(), UplinkError> {
        let mut line = serde_json::to_vec(req).map_err(|e| UplinkError::Other(e.to_string()))?;
        line.push(b'\n');
        let mut guard = self.lock();
        if guard.as_ref().is_none_or(|l| l.dead.load(Ordering::SeqCst)) {
            if let Some(old) = guard.take() {
                old.stop();
            }
            *guard = Some(self.connect().map_err(UplinkError::Other)?);
        }
        let live = guard.as_mut().expect("connected");
        let id = waiter.as_ref().map(|(id, _)| *id);
        if let Some((id, tx)) = waiter {
            live.waiters
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(id, tx);
        }
        if let Err(e) = live.tx.write_all(&line).and_then(|()| live.tx.flush()) {
            live.dead.store(true, Ordering::SeqCst);
            if let Some(id) = id {
                live.waiters
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&id);
            }
            return Err(UplinkError::Other(format!("uplink: helper: {e}")));
        }
        Ok(())
    }

    /// Sends a request and waits for its reply; when `ctx` ends first, the request is canceled
    /// and its (prompt) reply awaited. If the helper dies meanwhile, the request is sent once more
    /// to a new helper (every request is safe to repeat).
    fn call(&self, ctx: &Context, req: impl Fn(u64) -> Request) -> Result<Reply, UplinkError> {
        let mut retried = false;
        loop {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = crossbeam_channel::bounded(1);
            self.send(&req(id), Some((id, tx)))?;
            let r = select! {
                recv(rx) -> r => r.ok(),
                recv(ctx.done()) -> _ => {
                    let _ = self.send(&Request::Cancel { id }, None);
                    rx.recv_timeout(Duration::from_secs(30)).ok()
                }
            };
            let Some(r) = r else {
                if !retried && !ctx.is_done() {
                    retried = true;
                    continue;
                }
                return Err(UplinkError::Other("uplink: the helper exited".to_string()));
            };
            return match (r.err.is_empty(), r.spooled) {
                (true, _) => Ok(r),
                (false, true) => Err(UplinkError::Spooled(r.err)),
                (false, false) => Err(UplinkError::Other(r.err)),
            };
        }
    }
}

impl Drop for ProcessUplink {
    fn drop(&mut self) {
        if let Some(l) = self.lock().take() {
            l.stop();
        }
    }
}

impl Uplink for ProcessUplink {
    fn enqueue(&self, ev: RunEvent) {
        let _ = self.send(&Request::Enqueue(Box::new(ev)), None);
    }

    fn push_inventory(&self, ctx: &Context, jobs: &[JobSpec]) -> Result<(), UplinkError> {
        self.call(ctx, |id| Request::Inventory {
            id,
            jobs: jobs.to_vec(),
        })
        .map(drop)
    }

    fn run(&self, ctx: &Context, every: Duration) {
        let every_ms = every.as_millis().max(1) as u64;
        while !ctx.is_done() {
            if self.call(ctx, |id| Request::Run { id, every_ms }).is_ok() || ctx.is_done() {
                continue;
            }
            // The helper died (or could not start): try again shortly.
            let _ = ctx.done().recv_timeout(Duration::from_secs(1));
        }
    }

    fn flush(&self, ctx: &Context) -> Result<(), UplinkError> {
        self.call(ctx, |id| Request::Flush { id }).map(drop)
    }

    fn pending(&self) -> Result<usize, String> {
        self.call(&Context::new(), |id| Request::Pending { id })
            .map(|r| r.pending)
            .map_err(|e| e.to_string())
    }
}

/// Tests: an uplink whose helper runs on threads (the real server code, no process).
#[cfg(test)]
pub(crate) fn thread_uplink(cfg: &UplinkConfig) -> Result<Arc<dyn Uplink>, String> {
    let starts = Arc::new(AtomicU64::new(0));
    Ok(Arc::new(ProcessUplink::start(
        cfg,
        tests::thread_spawner(starts),
    )?))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A helper served on threads (the real `tick_uplink::helper::serve`), no process.
    pub(crate) fn thread_spawner(starts: Arc<AtomicU64>) -> SpawnFn {
        Arc::new(move |_: &Path| {
            starts.fetch_add(1, Ordering::SeqCst);
            let (req_rd, req_wr) = std::io::pipe()?;
            let (resp_rd, resp_wr) = std::io::pipe()?;
            std::thread::spawn(move || {
                tick_uplink::helper::serve(std::io::BufReader::new(req_rd), resp_wr)
            });
            Ok(Conn {
                tx: Box::new(req_wr),
                rx: Box::new(std::io::BufReader::new(resp_rd)),
                child: None,
                spool_dir: None,
            })
        })
    }

    fn cfg(url: &str, spool: &std::path::Path) -> UplinkConfig {
        UplinkConfig {
            url: url.into(),
            host: "h".into(),
            token: "t".into(),
            spool_dir: spool.to_path_buf(),
            attempts: 1,
            base_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(1),
        }
    }

    #[test]
    fn bad_settings_fail_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let starts = Arc::new(AtomicU64::new(0));
        let e = ProcessUplink::start(&cfg("ftp://x", dir.path()), thread_spawner(starts))
            .err()
            .unwrap();
        assert!(e.contains("URL"), "{e}");
        let e = ProcessUplink::start(
            &cfg("http://x", dir.path()),
            Arc::new(|_: &Path| Err(std::io::Error::other("no such file"))),
        )
        .err()
        .unwrap();
        assert!(
            e.contains("start helper") && e.contains("no such file"),
            "{e}"
        );
    }

    #[test]
    fn unreachable_server_spools_and_a_dead_helper_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let starts = Arc::new(AtomicU64::new(0));
        // Port 9 on loopback: nothing listens, the connection is refused at once.
        let u = ProcessUplink::start(
            &cfg("http://127.0.0.1:9", dir.path()),
            thread_spawner(starts.clone()),
        )
        .unwrap();
        u.enqueue(RunEvent {
            run: tick_executor::blank_run("h:j", "h"),
        });
        let mut ev = tick_executor::blank_run("h:j", "h");
        ev.id = "r1".into();
        u.enqueue(RunEvent { run: ev });
        let e = u.flush(&Context::new()).unwrap_err();
        assert!(matches!(e, UplinkError::Spooled(_)), "{e:?}");
        assert!(u.pending().unwrap() >= 1);
        assert!(matches!(
            u.push_inventory(&Context::new(), &[]),
            Err(UplinkError::Spooled(_))
        ));

        // A helper that dies with a request in flight: the request goes to a new one.
        let dying: SpawnFn = {
            let (n, real) = (
                AtomicU64::new(0),
                thread_spawner(Arc::new(AtomicU64::new(0))),
            );
            Arc::new(move |spool: &Path| {
                if n.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Accepts the settings, then exits without answering anything else.
                    let (req_rd, req_wr) = std::io::pipe()?;
                    let (resp_rd, mut resp_wr) = std::io::pipe()?;
                    std::thread::spawn(move || {
                        let mut first = String::new();
                        let mut rd = std::io::BufReader::new(req_rd);
                        let _ = rd.read_line(&mut first);
                        let _ = resp_wr.write_all(b"{\"id\":0}\n");
                        let _ = rd.read_line(&mut first); // the request; then exit
                    });
                    return Ok(Conn {
                        tx: Box::new(req_wr),
                        rx: Box::new(std::io::BufReader::new(resp_rd)),
                        child: None,
                        spool_dir: None,
                    });
                }
                real(spool)
            })
        };
        let d = ProcessUplink::start(&cfg("http://127.0.0.1:9", dir.path()), dying).unwrap();
        assert!(d.pending().unwrap() >= 1, "answered by the second helper");

        // The helper goes away: the next request starts a new one.
        u.lock()
            .as_ref()
            .unwrap()
            .dead
            .store(true, Ordering::SeqCst);
        assert!(
            u.pending().unwrap() >= 1,
            "spooled events survive the helper"
        );
        assert_eq!(starts.load(Ordering::SeqCst), 2);

        // A canceled context cancels the delivery loop.
        let ctx = Context::new();
        let (u, c2) = (Arc::new(u), ctx.clone());
        let u2 = u.clone();
        let h = std::thread::spawn(move || u2.run(&c2, Duration::from_millis(5)));
        std::thread::sleep(Duration::from_millis(30));
        ctx.cancel();
        h.join().unwrap();
        assert!(matches!(
            u.flush(&Context::canceled()),
            Err(UplinkError::Spooled(_)) | Ok(())
        ));
    }

    #[test]
    fn plain_http_only_to_this_machine() {
        use crate::uplink::plaintext_ok;
        for ok in [
            "https://tick.example.com",
            "http://127.0.0.1:7801",
            "http://localhost/x",
            "http://[::1]:80",
            "http://u@127.0.0.2",
        ] {
            assert!(plaintext_ok(ok), "{ok}");
        }
        for bad in [
            "http://tick.example.com",
            "http://10.0.0.1:80",
            "http://localhost.evil.com",
            "http://127.0.0.1@evil.com",
            // Spellings the URL parser reads as plain http to tick.example.com.
            "HTTP://tick.example.com",
            "Http://tick.example.com",
            "http:tick.example.com",
            "http:/tick.example.com",
            "http:\\\\tick.example.com",
            "http://tick.example.com\\@127.0.0.1",
            "http://127.0.0.1\t.evil.com",
            "ftp://127.0.0.1",
        ] {
            assert!(!plaintext_ok(bad), "{bad}");
        }
    }

    #[test]
    fn root_never_finds_the_helper_on_path() {
        let rel = |k: &str| (k == ENV_HELPER).then(|| "tick-uplink".to_string());
        let p = helper_path_for(&rel, true);
        assert!(p.is_absolute(), "{p:?}");
        assert_eq!(helper_path_for(&rel, false), PathBuf::from("tick-uplink"));
        assert_eq!(helper_path_for(&|_| None, false), PathBuf::from(HELPER));
    }

    #[test]
    fn helper_path_prefers_the_env_then_the_binary_dir() {
        assert_eq!(
            helper_path(&|k| (k == ENV_HELPER).then(|| "/opt/h".to_string())),
            PathBuf::from("/opt/h")
        );
        let p = helper_path(&|_| None);
        assert!(p.ends_with(HELPER), "{p:?}");
    }

    #[test]
    fn the_helper_environment_is_minimal() {
        let env = helper_env(&|k| match k {
            "HTTPS_PROXY" => Some("http://proxy:3128".into()),
            "TICK_TOKEN" | "LD_PRELOAD" => Some("leak".into()),
            _ => None,
        });
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["PATH", "HOME", "HTTPS_PROXY"]);
    }

    /// As root on Linux: the spool goes to the helper's user, links planted in it do not.
    #[cfg(target_os = "linux")]
    #[test]
    fn prepare_spool_hands_over_only_the_spool() {
        use std::os::unix::fs::MetadataExt;
        let Ok(Some(nobody)) = tick_executor::proc::credential_for("nobody") else {
            return;
        };
        if !tick_executor::is_root() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let spool = d.path().join("state/spool");
        std::fs::create_dir_all(&spool).unwrap();
        std::fs::write(spool.join("old.jsonl"), "{}\n").unwrap();
        let outside = d.path().join("outside");
        std::fs::write(&outside, "root's").unwrap();
        std::fs::hard_link(&outside, spool.join("hard")).unwrap();
        std::os::unix::fs::symlink(&outside, spool.join("soft")).unwrap();
        let dir = prepare_spool(&spool, &nobody).unwrap();
        let md = dir.metadata().unwrap();
        assert_eq!((md.uid(), md.mode() & 0o7777), (nobody.uid, 0o700));
        assert_eq!(
            std::fs::metadata(spool.join("old.jsonl")).unwrap().uid(),
            nobody.uid
        );
        assert_eq!(
            std::fs::metadata(&outside).unwrap().uid(),
            0,
            "hard link not followed"
        );
        assert_eq!(
            std::fs::symlink_metadata(spool.join("soft")).unwrap().uid(),
            0,
            "symlink left alone"
        );
        // A spool path that is a symlink is refused.
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&spool, &link).unwrap();
        assert!(prepare_spool(&link, &nobody).is_err());
    }

    /// As root on Linux, without the helper's user: a spool directory an earlier helper user
    /// owned is taken back before a root helper uses it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_root_helper_takes_its_spool_back() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Ok(Some(nobody)) = tick_executor::proc::credential_for("nobody") else {
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let spool = d.path().join("spool");
        // Created when missing (root's already: nothing to change).
        prepare_root_spool(&spool).unwrap();
        let md = std::fs::metadata(&spool).unwrap();
        assert_eq!(md.mode() & 0o7777, 0o700);
        std::os::unix::fs::chown(&spool, Some(nobody.uid), Some(nobody.gid)).unwrap();
        std::fs::set_permissions(&spool, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_root_spool(&spool).unwrap();
        let md = std::fs::metadata(&spool).unwrap();
        assert_eq!((md.uid(), md.gid(), md.mode() & 0o7777), (0, 0, 0o700));
        // A spool path that is a symlink is refused.
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&spool, &link).unwrap();
        assert!(prepare_root_spool(&link).is_err());
    }

    #[test]
    fn command_spawner_reports_a_missing_binary() {
        let spool = tempfile::tempdir().unwrap();
        let e = command_spawner(PathBuf::from("/nonexistent/tick-uplink"))(spool.path())
            .err()
            .unwrap();
        assert!(e.to_string().contains("/nonexistent/tick-uplink"), "{e}");
    }
}
