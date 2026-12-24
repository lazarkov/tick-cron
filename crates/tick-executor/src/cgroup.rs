//! Containment for other users' jobs (Linux, cgroup v2).
//!
//! A job's process group is not a boundary: `setsid` (or `setpgid`) takes a process out of it,
//! so a timeout's group kill misses it, and nothing caps how many processes one user's jobs
//! start. When tick runs as root and may manage its cgroup (systemd's `Delegate=yes`, or a
//! writable `/sys/fs/cgroup` in a container), every job that runs as another user starts in a
//! cgroup of its own, under one cgroup per user:
//!
//! ```text
//! <tick's cgroup>/tick-daemon      tick itself (cgroup v2 keeps processes in leaves)
//! <tick's cgroup>/user-<uid>       pids.max = --max-procs-per-user, over all that user's runs
//! <tick's cgroup>/user-<uid>/run-N one run: a timeout or cancel kills every process in it
//! ```
//!
//! The child joins its run's cgroup between fork and exec (as root, before the user switch),
//! so nothing it starts is ever outside it. Without the pids controller, or without cgroups at
//! all, the per-user cap falls back to `RLIMIT_NPROC` for the job (which counts every process
//! of that user on the host, so it is only ever lowered to the cap, never raised).
//!
//! Root's jobs stay as they are, as under cron: root can leave any cgroup anyway, and they run
//! without a fork-time hook (see `privdrop::new_session`).
use std::path::PathBuf;
use std::sync::Arc;

/// Processes one user's jobs may have at once, all runs together (`tick run --max-procs-per-user`).
pub const DEFAULT_MAX_PROCS: u64 = 4096;

/// One run's cgroup. Dropping it removes the cgroup once it is empty (a run that leaves
/// background processes behind keeps it until they end, as cron keeps them running).
pub struct Slot {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    dir: PathBuf,
    #[cfg(target_os = "linux")]
    procs: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Slot;
    use std::fs;
    use std::io::{ErrorKind, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    const DAEMON: &str = "tick-daemon";
    /// Run cgroups that still had processes when their run ended, retried on later runs.
    const MAX_BUSY: usize = 4096;

    pub(super) struct Tree {
        base: PathBuf,
        pids: bool,
        max_procs: u64,
        next: AtomicU64,
        busy: Mutex<Vec<PathBuf>>,
    }

    pub(super) static TREE: OnceLock<Option<Tree>> = OnceLock::new();
    pub(super) static MAX_PROCS: AtomicU64 = AtomicU64::new(0);

    fn write(path: &Path, s: &str) -> std::io::Result<()> {
        fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .write_all(s.as_bytes())
    }

    fn err(what: &Path, e: &std::io::Error) -> String {
        format!("{}: {}", what.display(), crate::proc::io_error(e))
    }

    /// This process's cgroup v2 directory.
    fn own_cgroup() -> Result<PathBuf, String> {
        let s = fs::read_to_string("/proc/self/cgroup")
            .map_err(|e| err(Path::new("/proc/self/cgroup"), &e))?;
        let rel = s
            .lines()
            .find_map(|l| l.strip_prefix("0::"))
            .ok_or("no cgroup v2 hierarchy (/proc/self/cgroup has no 0:: line)")?;
        let root = Path::new("/sys/fs/cgroup");
        if !root.join("cgroup.controllers").exists() {
            return Err("/sys/fs/cgroup is not cgroup v2".into());
        }
        let mut dir = root.join(rel.trim_start_matches('/'));
        // Restarted inside the leaf an earlier tick moved itself to.
        if dir.file_name().is_some_and(|n| n == DAEMON)
            && let Some(p) = dir.parent()
        {
            dir = p.to_path_buf();
        }
        Ok(dir)
    }

    pub(super) fn setup(max_procs: u64) -> Result<Tree, String> {
        let base = own_cgroup()?;
        let daemon = base.join(DAEMON);
        match fs::create_dir(&daemon) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(err(&daemon, &e)),
        }
        // Into a leaf, so the pids controller can be enabled for the runs' cgroups. If other
        // processes share tick's cgroup (no Delegate=yes), that fails and the runs still get
        // cgroups of their own, without the controller.
        let moved = write(
            &daemon.join("cgroup.procs"),
            &std::process::id().to_string(),
        )
        .is_ok();
        let pids = max_procs > 0
            && moved
            && fs::read_to_string(base.join("cgroup.controllers"))
                .is_ok_and(|c| c.split_whitespace().any(|x| x == "pids"))
            && write(&base.join("cgroup.subtree_control"), "+pids").is_ok();
        let tree = Tree {
            base,
            pids,
            max_procs,
            next: AtomicU64::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_micros() as u64),
            ),
            busy: Mutex::new(Vec::new()),
        };
        tree.sweep();
        Ok(tree)
    }

    impl Tree {
        pub(super) fn describe(&self) -> String {
            let cap = if self.pids {
                format!("at most {} processes per user (pids.max)", self.max_procs)
            } else if self.max_procs > 0 {
                format!(
                    "pids controller unavailable, so at most {} processes per user via RLIMIT_NPROC",
                    self.max_procs
                )
            } else {
                "no per-user process cap".into()
            };
            format!(
                "other users' jobs run in their own cgroup under {} (a timeout kills everything a run started; {cap})",
                self.base.display()
            )
        }

        pub(super) fn pids(&self) -> bool {
            self.pids
        }

        /// Removes empty run and user cgroups an earlier tick left, and applies the cap to
        /// the users' cgroups still in use.
        fn sweep(&self) {
            let Ok(users) = fs::read_dir(&self.base) else {
                return;
            };
            for u in users.flatten() {
                if !u.file_name().to_string_lossy().starts_with("user-") {
                    continue;
                }
                let dir = u.path();
                if let Ok(runs) = fs::read_dir(&dir) {
                    for r in runs.flatten() {
                        if r.file_name().to_string_lossy().starts_with("run-") {
                            let _ = fs::remove_dir(r.path());
                        }
                    }
                }
                if fs::remove_dir(&dir).is_err() && self.pids {
                    let _ = write(&dir.join("pids.max"), &self.max_procs.to_string());
                }
            }
        }

        pub(super) fn enter(&self, uid: u32) -> Result<Slot, String> {
            {
                let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
                busy.retain(|d| fs::remove_dir(d).is_err_and(|e| e.kind() != ErrorKind::NotFound));
            }
            let user = self.base.join(format!("user-{uid}"));
            match fs::create_dir(&user) {
                Ok(()) if self.pids => write(&user.join("pids.max"), &self.max_procs.to_string())
                    .map_err(|e| err(&user.join("pids.max"), &e))?,
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(err(&user, &e)),
            }
            for _ in 0..100 {
                let dir = user.join(format!("run-{}", self.next.fetch_add(1, Ordering::Relaxed)));
                match fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(err(&dir, &e)),
                }
                let procs = dir.join("cgroup.procs");
                let f = match fs::OpenOptions::new().write(true).open(&procs) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = fs::remove_dir(&dir);
                        return Err(err(&procs, &e));
                    }
                };
                return Ok(Slot {
                    dir,
                    procs: OwnedFd::from(f),
                });
            }
            Err(format!("{}: no free run cgroup name", user.display()))
        }

        fn release(&self, dir: PathBuf) {
            if fs::remove_dir(&dir).is_err_and(|e| e.kind() == ErrorKind::ResourceBusy) {
                let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
                if busy.len() >= MAX_BUSY {
                    busy.remove(0);
                }
                busy.push(dir);
            }
        }
    }

    /// Makes `cmd`'s child join `slot` before exec. Register it before the user switch.
    pub(super) fn join(cmd: &mut Command, slot: &Slot) {
        crate::privdrop::join_cgroup(cmd, slot.procs.as_raw_fd());
    }

    fn pids_in(dir: &Path) -> Vec<i32> {
        fs::read_to_string(dir.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    }

    pub(super) fn signal(dir: &Path, kill: bool) {
        use nix::sys::signal::{Signal, kill as send};
        use nix::unistd::Pid;
        if !kill {
            for p in pids_in(dir) {
                let _ = send(Pid::from_raw(p), Signal::SIGTERM);
            }
            return;
        }
        // cgroup.kill (Linux 5.14) kills every process in it at once, forks in flight included.
        if write(&dir.join("cgroup.kill"), "1").is_ok() {
            return;
        }
        // Older kernels: freeze, so nothing forks between reading the list and the kill (a
        // frozen process still dies of SIGKILL), then thaw.
        let frozen = write(&dir.join("cgroup.freeze"), "1").is_ok();
        for _ in 0..100 {
            let pids = pids_in(dir);
            if pids.is_empty() {
                break;
            }
            for p in pids {
                let _ = send(Pid::from_raw(p), Signal::SIGKILL);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if frozen {
            let _ = write(&dir.join("cgroup.freeze"), "0");
        }
    }

    impl Drop for Slot {
        fn drop(&mut self) {
            if let Some(Some(t)) = TREE.get() {
                t.release(std::mem::take(&mut self.dir));
            }
        }
    }
}

/// Sets up job cgroups (once; call as root, before any job starts) with a cap of `max_procs`
/// processes per user (0: no cap). Returns the line to log.
pub fn init(max_procs: u64) -> String {
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::Ordering;
        imp::MAX_PROCS.store(max_procs, Ordering::Relaxed);
        let mut msg = None;
        let t = imp::TREE.get_or_init(|| match imp::setup(max_procs) {
            Ok(t) => Some(t),
            Err(e) => {
                msg = Some(e);
                None
            }
        });
        match (t, msg) {
            (Some(t), _) => t.describe(),
            (None, why) => {
                let cap = if max_procs > 0 {
                    format!("at most {max_procs} processes per user via RLIMIT_NPROC")
                } else {
                    "no per-user process cap".into()
                };
                format!(
                    "no job cgroups ({}): a timeout kills each run's process group only; {cap}",
                    why.unwrap_or_else(|| "disabled".into())
                )
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = max_procs;
        "no job cgroups on this system: a timeout kills each run's process group only".into()
    }
}

/// Only the per-user cap, without cgroups (`--no-cgroups`): `RLIMIT_NPROC` for other users' jobs.
pub fn init_without_cgroups(max_procs: u64) {
    #[cfg(target_os = "linux")]
    {
        imp::MAX_PROCS.store(max_procs, std::sync::atomic::Ordering::Relaxed);
        let _ = imp::TREE.set(None);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = max_procs;
}

/// Puts the job `cmd` (about to run as `uid`, not root) in a run cgroup of its own, and caps
/// that user's processes. `Ok(None)`: no cgroups (the process cap, if any, is applied).
pub(crate) fn prepare(
    cmd: &mut std::process::Command,
    uid: u32,
) -> Result<Option<Arc<Slot>>, String> {
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::Ordering;
        let tree = imp::TREE.get().and_then(|t| t.as_ref());
        let max = imp::MAX_PROCS.load(Ordering::Relaxed);
        if max > 0 && !tree.is_some_and(|t| t.pids()) {
            crate::privdrop::limit_processes(cmd, max);
        }
        let Some(tree) = tree else {
            return Ok(None);
        };
        // A run that cannot be contained does not start uncontained.
        let slot = tree.enter(uid).map_err(|e| format!("start: cgroup: {e}"))?;
        imp::join(cmd, &slot);
        Ok(Some(Arc::new(slot)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cmd, uid);
        Ok(None)
    }
}

impl Slot {
    /// SIGTERM (`kill` false) or SIGKILL to every process of the run, wherever its process
    /// group or session went.
    pub(crate) fn signal(&self, kill: bool) {
        #[cfg(target_os = "linux")]
        imp::signal(&self.dir, kill);
        #[cfg(not(target_os = "linux"))]
        let _ = kill;
    }
}
