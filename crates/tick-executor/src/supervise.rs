//! Supervises one running attempt from the calling thread: copies stdout/stderr into their
//! tails, feeds stdin, notices the exit, and enforces the timeout, cancellation, kill grace and
//! wait delay. One `poll` loop replaces the four helper threads (two readers, a stdin writer and
//! a waiter) an attempt used to need, so a running job costs one thread and no buffer until it
//! prints more than a line or two.
//!
//! # The leader stays unreaped while its group may be signaled
//!
//! A job is signaled as a process group whose id is the shell's pid. Once the shell is reaped
//! and the rest of its group is gone, the kernel may hand that number to an unrelated process,
//! and a late `killpg` (the timeout firing while background children still hold the pipes, the
//! SIGKILL escalation, or the final SIGKILL for stragglers) would hit it. On Linux the loop
//! therefore only *looks* at the exit with `waitid(P_PID, WEXITED | WNOHANG | WNOWAIT)`, which
//! leaves the shell a zombie: a zombie keeps its pid, so the group id cannot be reused. The
//! shell is reaped (with std's `Child::wait`, which returns at once) only after the last group
//! signal. macOS has no `waitid` in `nix` and rejects `WNOWAIT` in `waitpid`, so there the loop
//! asks a kqueue instead: `EVFILT_PROC` with `NOTE_EXIT` fires when the shell exits and is
//! refused with `ESRCH` once it has, and neither reaps, so the shell stays a zombie there too
//! until the last group signal. Other systems reap the shell as soon as it exits.
//!
//! # Orphans (Linux)
//!
//! A job that backgrounds a process and exits orphans it. Normally init adopts and reaps it;
//! when `tick run` is PID 1 (a container), or a child subreaper ([`adopt_orphans`] sets
//! `PR_SET_CHILD_SUBREAPER`), tick adopts it instead and must reap it, or it stays a zombie.
//! A blanket `waitpid(-1)` would also reap the children tick waits for itself, stealing their
//! exit status, so the reaper never does that:
//!
//! - Every child tick waits for is *managed*: started with [`spawn`] (or [`output`],
//!   [`status`]) and waited for only through [`Managed`]: jobs, PAM wrappers, file checks,
//!   sendmail, the uplink helper, `crontab -l`, `ps`. It is registered under a read lock held
//!   across the spawn, while a sweep holds the write lock, so a child that exits before `spawn`
//!   returns can never look unmanaged.
//! - [`Managed`] reaps under the same read lock, and the pid leaves the set *before* the reap:
//!   once reaped, the number may go at once to a concurrent spawn, whose registration must not
//!   be undone by a late removal. A blocking wait first waits for the exit without reaping
//!   (`waitid(WNOWAIT)`, no lock held), then reaps under the lock.
//! - The reaper first peeks with `waitid(P_ALL, WEXITED | WNOHANG | WNOWAIT)`: no zombie,
//!   nothing to do (the common case costs one syscall a second). Then it lists the children from
//!   `/proc/self/task/*/children` (or, on kernels without that file, takes the one zombie the
//!   peek named) and reaps every zombie that is not managed: the orphans of jobs, and those of
//!   tick's other children (a grandchild of the uplink helper), whatever their session.
//! - A [`Managed`] dropped without being reaped leaves the set, so the reaper takes it.

use crate::proc::{self, WaitError};
use crate::{Context, Output, Tail, Waited};
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

/// The longest the loop sleeps without checking for cancellation or the process's exit (the
/// exit is seen at once when it closes the pipes; only a background child keeping them open
/// delays it to this tick).
const TICK: Duration = Duration::from_millis(250);

/// Read buffer for streams with a lot of output, shared by both streams.
const BUF: usize = 16 << 10;
/// First read buffer, on the stack.
const SMALL: usize = 512;

/// Where the attempt's streams go.
pub(crate) struct Pipes<'a> {
    pub stdin: &'a [u8],
    pub out: (&'a Tail, Option<&'a Output>),
    pub err: (&'a Tail, Option<&'a Output>),
    /// Both streams in the order their bytes arrived (as cron mails them), capped like the
    /// others; `None` when the run will not be mailed, so no third buffer is kept.
    pub both: Option<&'a Tail>,
}

/// Time limits of one attempt.
pub(crate) struct Limits {
    /// When the attempt times out, if it has a timeout.
    pub timeout: Option<Instant>,
    /// How long output pipes may stay open after the shell exited.
    pub wait_delay: Duration,
    /// Time between SIGTERM and SIGKILL.
    pub kill_grace: Duration,
    /// The run's cgroup, signaled with the process group (it also holds what left the group).
    pub cgroup: Option<std::sync::Arc<crate::cgroup::Slot>>,
}

struct Stream<'a, R> {
    pipe: Option<R>,
    tail: &'a Tail,
    tee: Option<&'a Output>,
    both: Option<&'a Tail>,
}

impl<R: Read + AsFd> Stream<'_, R> {
    /// Reads everything available without blocking; closes the stream at EOF or on error.
    /// Reads go to a small stack buffer first and to `big` (allocated on first need) only once
    /// a stream has more to say, so the many jobs that print nothing cost no buffer at all.
    fn drain(&mut self, big: &mut Vec<u8>, err: &mut Option<WaitError>) {
        let mut small = [0u8; SMALL];
        while let Some(p) = self.pipe.as_mut() {
            let buf: &mut [u8] = if big.is_empty() { &mut small } else { big };
            match p.read(buf) {
                Ok(0) => self.pipe = None,
                Ok(n) => {
                    self.tail.write(&buf[..n]);
                    if let Some(b) = self.both {
                        b.write(&buf[..n]);
                    }
                    if let Some(t) = self.tee
                        && let Err(e) = t.write_all(&buf[..n])
                    {
                        err.get_or_insert(WaitError::Other(format!(
                            "write output: {}",
                            proc::io_error(&e)
                        )));
                        self.pipe = None;
                    }
                    let full = n == buf.len();
                    if full && big.is_empty() {
                        big.resize(BUF, 0);
                    } else if !full {
                        return; // the pipe is (very likely) empty: save a read that would block
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) => {
                    err.get_or_insert(WaitError::Other(format!(
                        "read output: {}",
                        proc::io_error(&e)
                    )));
                    self.pipe = None;
                }
            }
        }
    }
}

fn nonblocking<F: AsFd>(f: F) -> F {
    if let Ok(bits) = fcntl(&f, FcntlArg::F_GETFL) {
        let flags = OFlag::from_bits_truncate(bits) | OFlag::O_NONBLOCK;
        let _ = fcntl(&f, FcntlArg::F_SETFL(flags));
    }
    f
}

fn poll_timeout(d: Duration) -> PollTimeout {
    let ms = d.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    PollTimeout::try_from(ms).unwrap_or(PollTimeout::MAX)
}

/// Runs the attempt to its end and returns how it ended, and whether it timed out or was
/// canceled (in both cases the process group got SIGTERM, then SIGKILL after the grace period).
pub(crate) fn supervise(
    child: &mut Managed,
    p: Pipes<'_>,
    ctx: &Context,
    lim: Limits,
) -> (Waited, bool, bool) {
    let pid = Some(child.id());
    let signal = |kill: bool| {
        proc::signal_group(pid, kill);
        if let Some(c) = &lim.cgroup {
            c.signal(kill);
        }
    };
    // A job without stdin data sees EOF at once, as under cron.
    let mut stdin = child
        .child()
        .stdin
        .take()
        .filter(|_| !p.stdin.is_empty())
        .map(nonblocking);
    let mut fed = 0;
    let mut out = Stream {
        pipe: child.child().stdout.take().map(nonblocking),
        tail: p.out.0,
        tee: p.out.1,
        both: p.both,
    };
    let mut errs = Stream {
        pipe: child.child().stderr.take().map(nonblocking),
        tail: p.err.0,
        tee: p.err.1,
        both: p.both,
    };
    let mut buf = Vec::new();
    let mut err: Option<WaitError> = None;
    let mut status = None;
    let mut exited_at: Option<Instant> = None;
    // Whether the exit was only seen (the shell is still an unreaped zombie), see the module docs.
    let mut unreaped = false;
    // Set once a kill started: when to escalate to SIGKILL, and whether that happened.
    let mut kill: Option<(Instant, bool)> = None;
    let (mut timed_out, mut canceled) = (false, false);
    // How often to look for the exit while no pipe is open to wait on (grows to TICK).
    let mut idle = Duration::from_millis(1);

    loop {
        let now = Instant::now();
        if exited_at.is_none() {
            match exited(child.id()) {
                Some(true) => {
                    unreaped = true;
                    exited_at = Some(now);
                }
                Some(false) => {}
                None => match child.try_wait() {
                    Ok(Some(st)) => {
                        status = Some(st);
                        exited_at = Some(now);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        err.get_or_insert(WaitError::Other(format!(
                            "wait: {}",
                            proc::io_error(&e)
                        )));
                        exited_at = Some(now);
                    }
                },
            }
        }
        let reading = out.pipe.is_some() || errs.pipe.is_some();
        if let Some(at) = exited_at {
            if !reading {
                break;
            }
            if now >= at + lim.wait_delay {
                err.get_or_insert(WaitError::WaitDelay);
                break;
            }
        }

        match kill {
            None => {
                timed_out = lim.timeout.is_some_and(|t| now >= t);
                canceled = !timed_out && ctx.is_done();
                if timed_out || canceled {
                    signal(false);
                    kill = Some((now + lim.kill_grace, false));
                }
            }
            Some((at, false)) if now >= at => {
                signal(true);
                kill = Some((at, true));
            }
            Some(_) => {}
        }

        let mut wait = TICK;
        match kill {
            None => {
                if let Some(t) = lim.timeout {
                    wait = wait.min(t.saturating_duration_since(now));
                }
            }
            Some((at, false)) => wait = wait.min(at.saturating_duration_since(now)),
            Some(_) => {}
        }
        if let Some(at) = exited_at {
            wait = wait.min((at + lim.wait_delay).saturating_duration_since(now));
        }
        if exited_at.is_none() && !reading {
            wait = wait.min(idle);
            idle = (idle * 2).min(TICK);
        }

        {
            let mut fds = Vec::with_capacity(3);
            if let Some(o) = &out.pipe {
                fds.push(PollFd::new(o.as_fd(), PollFlags::POLLIN));
            }
            if let Some(e) = &errs.pipe {
                fds.push(PollFd::new(e.as_fd(), PollFlags::POLLIN));
            }
            if let Some(i) = &stdin {
                fds.push(PollFd::new(i.as_fd(), PollFlags::POLLOUT));
            }
            if fds.is_empty() {
                std::thread::sleep(wait);
            } else {
                let _ = poll(&mut fds, poll_timeout(wait)); // EINTR: just go round again
            }
        }

        out.drain(&mut buf, &mut err);
        errs.drain(&mut buf, &mut err);
        if let Some(i) = stdin.as_mut() {
            match i.write(&p.stdin[fed..]) {
                Ok(n) => fed += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => fed = p.stdin.len(), // a job that does not read stdin is fine
            }
            if fed >= p.stdin.len() {
                stdin = None;
            }
        }
    }
    if let Some((_, false)) = kill {
        signal(true); // reap stragglers that ignored SIGTERM but left the shell
    }
    // The group will not be signaled again: only now may the shell's pid be freed.
    if unreaped {
        match child.wait() {
            Ok(st) => status = Some(st),
            Err(e) => {
                err.get_or_insert(WaitError::Other(format!("wait: {}", proc::io_error(&e))));
            }
        }
    }
    (Waited { status, err }, timed_out, canceled)
}

/// Whether the managed child `pid` has exited, leaving it unreaped (a zombie keeps its pid, and
/// so its process group id, from being reused); `None` when this cannot be told without reaping
/// (neither Linux nor macOS, or the kernel call failed): the caller then falls back to
/// `try_wait`.
#[cfg(target_os = "linux")]
pub(crate) fn exited(pid: u32) -> Option<bool> {
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).ok()?);
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
    match waitid(Id::Pid(pid), flags) {
        Ok(WaitStatus::StillAlive) => Some(false),
        Ok(_) => Some(true),
        Err(nix::errno::Errno::EINTR) => Some(false), // look again next time round
        Err(_) => None,
    }
}

/// macOS: registers `EVFILT_PROC`/`NOTE_EXIT` for `pid` on a fresh kqueue and polls it without
/// blocking. A process that has already exited cannot be watched any more: the kernel refuses
/// the registration with `ESRCH`, as it does for a pid that is gone. The caller owns `pid` as an
/// unreaped child (nothing else on macOS reaps it: there is no orphan reaper, and tick never
/// ignores SIGCHLD), so `ESRCH` here means a zombie, whose pid stays reserved until the caller
/// reaps it. Neither answer reaps.
#[cfg(target_os = "macos")]
pub(crate) fn exited(pid: u32) -> Option<bool> {
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
    let ident = usize::try_from(i32::try_from(pid).ok()?).ok()?;
    let kq = Kqueue::new().ok()?;
    let change = KEvent::new(
        ident,
        EventFilter::EVFILT_PROC,
        EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
        FilterFlag::NOTE_EXIT,
        0,
        0,
    );
    let mut got = [change];
    let now = nix::libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    match kq.kevent(&[change], &mut got, Some(now)) {
        Ok(0) => Some(false),
        Ok(_) if got[0].flags().contains(EvFlags::EV_ERROR) => {
            (got[0].data() == nix::errno::Errno::ESRCH as isize).then_some(true)
        }
        Ok(_) => Some(got[0].fflags().contains(FilterFlag::NOTE_EXIT)),
        Err(nix::errno::Errno::EINTR) => Some(false), // look again next time round
        Err(_) => None,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn exited(_: u32) -> Option<bool> {
    None
}

/// A child the orphan reaper leaves alone, because this process waits for it (see the module
/// docs). Wait for it only through [`Managed::wait`] and [`Managed::try_wait`], never through
/// the [`Child`] (whose pipes [`Managed::child`] gives access to).
#[derive(Debug)]
pub struct Managed {
    child: Child,
    status: Option<ExitStatus>,
}

impl Managed {
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// The process, for its pipes. Do not wait on it: use [`Managed::wait`].
    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// SIGKILL, unless it was already reaped (its pid may belong to someone else by now).
    pub fn kill(&mut self) -> std::io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        self.child.kill()
    }

    /// Reaps it if it has exited.
    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if let Some(st) = self.status {
            return Ok(Some(st));
        }
        let child = &mut self.child;
        let st = orphans::reap(child.id(), || child.try_wait())?;
        self.status = st;
        Ok(st)
    }

    /// Waits for it to exit and reaps it.
    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        if let Some(st) = self.status {
            return Ok(st);
        }
        #[cfg(target_os = "linux")]
        {
            // Wait without reaping and without the lock, then reap (at once) under it.
            orphans::wait_exited(self.child.id());
            loop {
                if let Some(st) = self.try_wait()? {
                    return Ok(st);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let st = self.child.wait()?;
            self.status = Some(st);
            Ok(st)
        }
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        if self.status.is_none() {
            // Nobody will wait for it: the reaper may (it is not reaped, so the pid is not
            // reused before that).
            orphans::release(self.child.id());
        }
    }
}

/// Starts `cmd` as a [`Managed`] child.
pub fn spawn(cmd: &mut Command) -> std::io::Result<Managed> {
    Ok(Managed {
        child: orphans::spawn(cmd)?,
        status: None,
    })
}

/// [`Command::status`] for a managed child (its stdio as `cmd` sets it, inherited by default).
pub fn status(cmd: &mut Command) -> std::io::Result<ExitStatus> {
    spawn(cmd)?.wait()
}

/// [`Command::output`] for a managed child: stdout and stderr are captured; stdin is whatever
/// `cmd` sets (inherited by default, unlike `Command::output`).
pub fn output(cmd: &mut Command) -> std::io::Result<std::process::Output> {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = spawn(cmd)?;
    let (mut out, err) = (child.child().stdout.take(), child.child().stderr.take());
    let err = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(mut e) = err {
            let _ = e.read_to_end(&mut b);
        }
        b
    });
    let mut stdout = Vec::new();
    if let Some(o) = out.as_mut() {
        let _ = o.read_to_end(&mut stdout);
    }
    drop(out);
    let stderr = err.join().unwrap_or_default();
    Ok(std::process::Output {
        status: child.wait()?,
        stdout,
        stderr,
    })
}

/// Makes this process reap the orphans of its jobs. On Linux it becomes a child subreaper
/// (`PR_SET_CHILD_SUBREAPER`; PID 1 already is one), so a job's background processes that
/// outlive it are reparented to tick rather than to init, and starts a thread that reaps the
/// adopted ones (once a second while it has children; it parks when it has none) without touching the children tick waits for itself (see the
/// module docs). Elsewhere it does nothing. Calling it again does not start another thread.
pub fn adopt_orphans() -> Result<(), String> {
    orphans::adopt()
}

#[cfg(target_os = "linux")]
pub(crate) mod orphans {
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid, waitpid};
    use nix::unistd::{Pid, getpid};
    use std::collections::HashSet;
    use std::process::{Child, Command, ExitStatus};
    use std::sync::{Mutex, OnceLock, RwLock};
    use std::time::Duration;

    /// Held for reading across each managed spawn and for writing by a sweep.
    static GATE: RwLock<()> = RwLock::new(());
    /// The pids of managed children not yet reaped.
    static MANAGED: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    /// How often the reaper looks for zombies while this process has children.
    const EVERY: Duration = Duration::from_secs(1);
    /// The longest a reaper with no children to watch stays parked (a spawn wakes it sooner).
    const IDLE: Duration = Duration::from_secs(600);
    /// The reaper thread, unparked by each spawn.
    static REAPER: OnceLock<std::thread::Thread> = OnceLock::new();
    /// Sweeps in a row whose first zombie was a managed child: after this many the full scan
    /// runs anyway, in case an unmanaged zombie is queued behind managed ones.
    const PATIENCE: u32 = 5;

    fn managed() -> std::sync::MutexGuard<'static, HashSet<u32>> {
        MANAGED
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
        let _g = GATE.read().unwrap_or_else(|p| p.into_inner());
        let child = cmd.spawn()?;
        managed().insert(child.id());
        // A parked reaper (no children until now) resumes its sweeps.
        if let Some(t) = REAPER.get() {
            t.unpark();
        }
        Ok(child)
    }

    /// Whether `pid` is registered as managed (tests).
    #[cfg(test)]
    pub(crate) fn is_managed(pid: u32) -> bool {
        managed().contains(&pid)
    }

    /// Forgets a managed child that was not reaped (the reaper takes it).
    pub(crate) fn release(pid: u32) {
        let _g = GATE.read().unwrap_or_else(|p| p.into_inner());
        managed().remove(&pid);
    }

    /// Runs `f`, which may reap the managed child `pid`, under the read lock with `pid` out of
    /// the set (see the module docs); puts it back if `f` did not reap it.
    pub(crate) fn reap(
        pid: u32,
        f: impl FnOnce() -> std::io::Result<Option<ExitStatus>>,
    ) -> std::io::Result<Option<ExitStatus>> {
        let _g = GATE.read().unwrap_or_else(|p| p.into_inner());
        managed().remove(&pid);
        let r = f();
        if matches!(r, Ok(None)) {
            managed().insert(pid);
        }
        r
    }

    /// Blocks until the child `pid` has exited, without reaping it. Returns at once if it
    /// cannot be waited for (the caller's reap reports why).
    pub(crate) fn wait_exited(pid: u32) {
        let Ok(raw) = i32::try_from(pid) else { return };
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
        while let Err(nix::errno::Errno::EINTR) = waitid(Id::Pid(Pid::from_raw(raw)), flags) {}
    }

    pub(crate) fn adopt() -> Result<(), String> {
        static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
        STARTED
            .get_or_init(|| {
                if getpid().as_raw() != 1 {
                    nix::sys::prctl::set_child_subreaper(true)
                        .map_err(|e| format!("become child subreaper: {}", e.desc()))?;
                }
                std::thread::Builder::new()
                    .name("tick-reaper".into())
                    .spawn(|| {
                        let mut waited = 0;
                        loop {
                            match peek() {
                                // No children at all: nothing can become an orphan zombie
                                // until the next spawn, which unparks this thread. An orphan is
                                // reparented before the job it outlived can be reaped, so it
                                // is always seen here as a child first.
                                Peek::NoChildren => {
                                    waited = 0;
                                    std::thread::park_timeout(IDLE);
                                    continue;
                                }
                                Peek::Running => waited = 0,
                                // Its supervisor is about to reap it: skip the costly scan
                                // of every thread's children, unless that keeps happening.
                                Peek::Zombie(pid) if is_managed_pid(pid) && waited < PATIENCE => {
                                    waited += 1;
                                }
                                Peek::Zombie(_) => {
                                    waited = 0;
                                    sweep();
                                }
                            }
                            std::thread::sleep(EVERY);
                        }
                    })
                    .map(|h| {
                        let _ = REAPER.set(h.thread().clone());
                    })
                    .map_err(|e| format!("start the orphan reaper: {e}"))
            })
            .clone()
    }

    const PEEK: WaitPidFlag = WaitPidFlag::WEXITED
        .union(WaitPidFlag::WNOHANG)
        .union(WaitPidFlag::WNOWAIT);

    enum Peek {
        NoChildren,
        Running,
        Zombie(Pid),
    }

    /// Whether this process has children, and the first zombie among them, without reaping.
    fn peek() -> Peek {
        match waitid(Id::All, PEEK) {
            Err(nix::errno::Errno::ECHILD) => Peek::NoChildren,
            Ok(st) => st.pid().map_or(Peek::Running, Peek::Zombie),
            Err(_) => Peek::Running,
        }
    }

    fn is_managed_pid(pid: Pid) -> bool {
        u32::try_from(pid.as_raw()).is_ok_and(|u| managed().contains(&u))
    }

    /// A zombie child, if any, without reaping it.
    fn some_zombie(id: Id<'_>) -> Option<Pid> {
        match waitid(id, PEEK) {
            Ok(WaitStatus::StillAlive) | Err(_) => None,
            Ok(st) => st.pid(),
        }
    }

    /// This process's children (of every thread), or `None` if the kernel does not list them.
    fn children() -> Option<Vec<i32>> {
        let mut out = Vec::new();
        for t in std::fs::read_dir("/proc/self/task").ok()? {
            let t = t.ok()?;
            let list = std::fs::read_to_string(t.path().join("children")).ok()?;
            out.extend(
                list.split_ascii_whitespace()
                    .filter_map(|p| p.parse::<i32>().ok()),
            );
        }
        Some(out)
    }

    /// Reaps the zombies among the children nobody waits for; returns how many.
    pub(crate) fn sweep() -> usize {
        let Some(first) = some_zombie(Id::All) else {
            return 0;
        };
        let _g = GATE.write().unwrap_or_else(|p| p.into_inner());
        let candidates = children().unwrap_or_else(|| vec![first.as_raw()]);
        let mut n = 0;
        for raw in candidates {
            let Ok(u) = u32::try_from(raw) else { continue };
            if managed().contains(&u) {
                continue; // its supervisor reaps it
            }
            let pid = Pid::from_raw(raw);
            if some_zombie(Id::Pid(pid)).is_none() {
                continue; // still running
            }
            if waitpid(pid, Some(WaitPidFlag::WNOHANG)).is_ok() {
                n += 1;
            }
        }
        n
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) mod orphans {
    use std::process::{Child, Command, ExitStatus};

    pub(crate) fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
        cmd.spawn()
    }

    pub(crate) fn release(_: u32) {}

    pub(crate) fn reap(
        _: u32,
        f: impl FnOnce() -> std::io::Result<Option<ExitStatus>>,
    ) -> std::io::Result<Option<ExitStatus>> {
        f()
    }

    pub(crate) fn adopt() -> Result<(), String> {
        Ok(())
    }
}
