//! Supervises one running attempt from the calling thread: copies stdout/stderr into their
//! tails, feeds stdin, notices the exit, and enforces the timeout, cancellation, kill grace and
//! wait delay. One `poll` loop replaces the four helper threads (two readers, a stdin writer and
//! a waiter) an attempt used to need, so a running job costs one thread and no buffer until it prints more than a line or two.
use crate::proc::{self, WaitError};
use crate::{Context, Output, Tail, Waited};
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::process::Child;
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
}

/// Time limits of one attempt.
pub(crate) struct Limits {
    /// When the attempt times out, if it has a timeout.
    pub timeout: Option<Instant>,
    /// How long output pipes may stay open after the shell exited.
    pub wait_delay: Duration,
    /// Time between SIGTERM and SIGKILL.
    pub kill_grace: Duration,
}

struct Stream<'a, R> {
    pipe: Option<R>,
    tail: &'a Tail,
    tee: Option<&'a Output>,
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
    child: &mut Child,
    p: Pipes<'_>,
    ctx: &Context,
    lim: Limits,
) -> (Waited, bool, bool) {
    let pid = Some(child.id());
    // A job without stdin data sees EOF at once, as under cron.
    let mut stdin = child
        .stdin
        .take()
        .filter(|_| !p.stdin.is_empty())
        .map(nonblocking);
    let mut fed = 0;
    let mut out = Stream {
        pipe: child.stdout.take().map(nonblocking),
        tail: p.out.0,
        tee: p.out.1,
    };
    let mut errs = Stream {
        pipe: child.stderr.take().map(nonblocking),
        tail: p.err.0,
        tee: p.err.1,
    };
    let mut buf = Vec::new();
    let mut err: Option<WaitError> = None;
    let mut status = None;
    let mut exited_at: Option<Instant> = None;
    // Set once a kill started: when to escalate to SIGKILL, and whether that happened.
    let mut kill: Option<(Instant, bool)> = None;
    let (mut timed_out, mut canceled) = (false, false);
    // How often to look for the exit while no pipe is open to wait on (grows to TICK).
    let mut idle = Duration::from_millis(1);

    loop {
        let now = Instant::now();
        if exited_at.is_none() {
            match child.try_wait() {
                Ok(Some(st)) => {
                    status = Some(st);
                    exited_at = Some(now);
                }
                Ok(None) => {}
                Err(e) => {
                    err.get_or_insert(WaitError::Other(format!("wait: {}", proc::io_error(&e))));
                    exited_at = Some(now);
                }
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
                    proc::signal_group(pid, false);
                    kill = Some((now + lim.kill_grace, false));
                }
            }
            Some((at, false)) if now >= at => {
                proc::signal_group(pid, true);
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
        proc::signal_group(pid, true); // reap stragglers that ignored SIGTERM but left the shell
    }
    (Waited { status, err }, timed_out, canceled)
}
