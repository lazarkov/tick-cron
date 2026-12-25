//! Work done in a short-lived child process: the `tick __tick-helper MODE` hidden subcommand.
//!
//! Two things must not happen inside the long-running, multi-threaded `tick run` process:
//!
//! - **`expect.file` as the job's user** (`file-check`). The glob and the stats must be done
//!   with the user's rights, or a job's assertion could reveal files only root can see. Between
//!   fork and exec of a multi-threaded process only async-signal-safe calls are allowed (no
//!   allocation, so no glob), and per-thread credential tricks (`setfsuid`) leak through libc's
//!   broadcast of `setgroups`. So the agent starts its own executable again (`/proc/self/exe`
//!   on Linux, which survives a package upgrade replacing the file) with the credential dropped
//!   before exec, exactly as for a job, writes the pattern on its stdin and reads one
//!   [`tick_assert::encode_match`] reply from its stdout. The child runs the same
//!   [`tick_assert::newest_match`] (same `**` refusal and match cap), has an empty environment,
//!   and is killed after [`FILE_CHECK_TIMEOUT`].
//! - **PAM** (`pam-session`, feature `pam`, Linux): session modules change the calling process
//!   (`pam_limits` its rlimits, `pam_loginuid` its loginuid, `pam_keyinit` its keyring), so as in
//!   cron a per-job process opens the session as root, forks the job as the user, waits, and
//!   closes the session (see `pam` below). With SELinux it also sets the job's exec context.
//!
//! The `tick` binary calls [`dispatch`] first thing, which also marks the executable as one
//! that serves these modes; in any other program (the crates' test binaries) there is no
//! helper: `expect.file` of a job run as another user fails closed, and jobs run without PAM.
//! Neither mode grants anything: the
//! binary is not setuid, `file-check` runs with whatever rights it was started with, and
//! `pam-session` needs real root to switch users.
use crate::proc::{self, Credential};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tick_assert::Artifact;

/// The hidden first argument.
pub const ARG: &str = "__tick-helper";

/// How long an `expect.file` check as the job's user may take (a hung NFS mount).
pub const FILE_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

static SERVES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Runs a helper mode if `args` (without argv0) asks for one; `None` otherwise. Call it first
/// thing in `main`: it also records that this executable can be started as a helper.
pub fn dispatch(args: &[String]) -> Option<i32> {
    SERVES.store(true, std::sync::atomic::Ordering::Relaxed);
    run_mode(args)
}

fn run_mode(args: &[String]) -> Option<i32> {
    if args.first().map(String::as_str) != Some(ARG) {
        return None;
    }
    Some(match args.get(1).map(String::as_str) {
        // Started set-id, it would check with borrowed rights, not the caller's.
        Some("file-check") if set_id() => {
            eprintln!("tick: {ARG}: refused: started with set-id privileges");
            2
        }
        Some("file-check") => file_check_main(&mut std::io::stdin().lock(), &mut std::io::stdout()),
        #[cfg(all(feature = "pam", target_os = "linux"))]
        Some("pam-session") => pam::session_main(&args[2..]),
        _ => {
            eprintln!("tick: {ARG}: unknown mode (internal use only)");
            2
        }
    })
}

/// Whether this process holds ids other than its real ones (an executable installed set-id;
/// on Linux the saved ids count too, so a group dropped only from the effective set is seen).
pub fn set_id() -> bool {
    #[cfg(target_os = "linux")]
    {
        let (Ok(u), Ok(g)) = (nix::unistd::getresuid(), nix::unistd::getresgid()) else {
            return true;
        };
        u.real != u.effective || u.real != u.saved || g.real != g.effective || g.real != g.saved
    }
    #[cfg(not(target_os = "linux"))]
    {
        use nix::unistd::{getegid, geteuid, getgid, getuid};
        getuid() != geteuid() || getgid() != getegid()
    }
}

/// The executable to start helpers from: this one, if it called [`dispatch`].
fn helper_exe() -> Option<PathBuf> {
    if !SERVES.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    if cfg!(target_os = "linux") {
        return Some(PathBuf::from("/proc/self/exe"));
    }
    std::env::current_exe().ok()
}

/// Whether jobs that switch users go through PAM in this process (feature `pam`, Linux, and
/// the helper available).
pub fn pam_enabled() -> bool {
    cfg!(all(feature = "pam", target_os = "linux")) && helper_exe().is_some()
}

/// `file-check`: reads a pattern from `input`, writes the reply for it.
pub fn file_check_main(input: &mut dyn Read, out: &mut dyn Write) -> i32 {
    let mut pattern = String::new();
    if input.take(64 << 10).read_to_string(&mut pattern).is_err() {
        return 2;
    }
    let res = tick_assert::newest_match(&pattern);
    match out
        .write_all(&tick_assert::encode_match(&res))
        .and_then(|()| out.flush())
    {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// [`tick_assert::newest_match`] with the rights of `cred`, in a child process.
pub fn newest_match_as(user: &str, cred: &Credential, pattern: &str) -> Result<Artifact, String> {
    let q = tick_assert::go::quote(user);
    let Some(exe) = helper_exe() else {
        return Err(format!(
            "checking as {q}: this program cannot check files as another user (only the tick binary can)"
        ));
    };
    let mut cmd = Command::new(&exe);
    cmd.arg(ARG)
        .arg("file-check")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    proc::apply_credential(&mut cmd, cred);
    run_file_check(cmd, pattern, FILE_CHECK_TIMEOUT).map_err(|e| format!("checking as {q}: {e}"))
}

/// The most a `file-check` reply may hold (a status line and one path).
const MAX_REPLY: usize = 16 << 10;
/// The most of its stderr kept for an error message.
const MAX_STDERR: usize = 4 << 10;
/// How long a `file-check` that exited may keep its output open (it cannot legitimately: only
/// a process it left behind, which the job's user can arrange, holds it).
const LINGER: Duration = Duration::from_millis(500);

/// Runs a prepared `file-check` command and decodes its reply. The child runs as the job's user,
/// who can make it do anything (ptrace), so nothing here trusts it to end or to close its
/// output: it runs in a session of its own, which is killed at the end, the output is read
/// without threads on the caller's own deadline, and a reply counts only if the child exited
/// successfully and closed its output.
fn run_file_check(mut cmd: Command, pattern: &str, timeout: Duration) -> Result<Artifact, String> {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::{AsFd, OwnedFd};
    proc::set_process_group(&mut cmd);
    // Managed, so the orphan reaper (supervise) leaves it to us.
    let mut child = crate::supervise::spawn(&mut cmd)
        .map_err(|e| format!("start file check: {}", proc::io_error(&e)))?;
    let pid = child.id();
    let c = child.child();
    let file = |fd: OwnedFd| nonblocking(std::fs::File::from(fd));
    let mut stdin = c.stdin.take().map(|p| file(p.into()));
    let mut pipes = [
        c.stdout.take().map(|p| file(p.into())),
        c.stderr.take().map(|p| file(p.into())),
    ];
    let caps = [MAX_REPLY + 1, MAX_STDERR];
    let mut bufs = [Vec::new(), Vec::new()];
    let input = pattern.as_bytes();
    let mut fed = 0;
    let deadline = Instant::now() + timeout;
    // When it was seen to exit, and whether it is still unreaped (Linux, macOS: only looked at).
    let mut exited_at: Option<Instant> = None;
    let mut status = None;
    enum End {
        Done,
        Lingered,
        TimedOut,
        Wait(std::io::Error),
    }
    let end = loop {
        let now = Instant::now();
        if exited_at.is_none() {
            match crate::supervise::exited(pid) {
                Some(true) => exited_at = Some(now),
                Some(false) => {}
                None => match child.try_wait() {
                    Ok(Some(st)) => {
                        status = Some(st);
                        exited_at = Some(now);
                    }
                    Ok(None) => {}
                    Err(e) => break End::Wait(e),
                },
            }
        }
        let open = pipes.iter().any(Option::is_some);
        if let Some(at) = exited_at {
            if !open {
                break End::Done;
            }
            if now >= at + LINGER {
                break End::Lingered;
            }
        }
        if now >= deadline {
            break End::TimedOut;
        }
        let mut wait = Duration::from_millis(10).min(deadline - now);
        if let Some(at) = exited_at {
            wait = wait.min((at + LINGER).saturating_duration_since(now));
        }
        {
            let mut fds: Vec<PollFd<'_>> = pipes
                .iter()
                .flatten()
                .map(|p| PollFd::new(p.as_fd(), PollFlags::POLLIN))
                .collect();
            if let Some(i) = &stdin {
                fds.push(PollFd::new(i.as_fd(), PollFlags::POLLOUT));
            }
            let ms = i32::try_from(wait.as_millis().max(1)).unwrap_or(i32::MAX);
            if fds.is_empty() {
                std::thread::sleep(wait);
            } else {
                let _ = poll(
                    &mut fds,
                    PollTimeout::try_from(ms).unwrap_or(PollTimeout::MAX),
                );
            }
        }
        for ((p, b), cap) in pipes.iter_mut().zip(bufs.iter_mut()).zip(caps) {
            drain(p, b, cap);
        }
        if let Some(i) = stdin.as_mut() {
            match i.write(&input[fed..]) {
                Ok(n) => fed += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => fed = input.len(),
            }
            if fed >= input.len() {
                stdin = None;
            }
        }
    };
    drop((stdin, pipes));
    // Whatever it left behind in its session goes too. Before the reap, while its pid (the
    // group id) cannot have been reused; after a reap only when nothing could reuse it yet.
    if status.is_none() {
        proc::signal_group(Some(pid), true);
        let _ = child.kill();
    }
    let st = match child.wait() {
        Ok(st) => status.or(Some(st)),
        Err(_) => status,
    };
    let [out, err] = bufs;
    match end {
        End::Done => {}
        End::Wait(e) => return Err(format!("file check: wait: {}", proc::io_error(&e))),
        End::TimedOut => {
            return Err(format!(
                "file check did not finish within {}",
                tick_assert::go::format_duration(timeout)
            ));
        }
        End::Lingered => return Err("file check exited but left its output open".to_string()),
    }
    let Some(st) = st else {
        return Err("file check: no exit status".to_string());
    };
    if st.success() {
        if out.len() > MAX_REPLY {
            return Err("malformed reply from the file check".to_string());
        }
        return tick_assert::decode_match(&out);
    }
    let (_, why) = proc::exit_info(Some(st), None);
    let line = crate::last_line(&String::from_utf8_lossy(&err));
    Err(if line.is_empty() {
        format!("file check failed: {why}")
    } else {
        format!("file check failed: {why}: {line}")
    })
}

fn nonblocking(f: std::fs::File) -> std::fs::File {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    if let Ok(bits) = fcntl(&f, FcntlArg::F_GETFL) {
        let _ = fcntl(
            &f,
            FcntlArg::F_SETFL(OFlag::from_bits_truncate(bits) | OFlag::O_NONBLOCK),
        );
    }
    f
}

/// Reads what `p` has without blocking, keeping up to `cap` bytes in `b` (the rest is read
/// and dropped, so the writer never blocks); closes it at EOF or on error.
fn drain(p: &mut Option<std::fs::File>, b: &mut Vec<u8>, cap: usize) {
    let mut chunk = [0u8; 4096];
    while let Some(f) = p.as_mut() {
        match f.read(&mut chunk) {
            Ok(0) => *p = None,
            Ok(n) => {
                let keep = n.min(cap.saturating_sub(b.len()));
                b.extend_from_slice(&chunk[..keep]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(_) => *p = None,
        }
    }
}

/// PAM sessions for jobs that run as another user (feature `pam`, Linux).
///
/// The agent starts `tick __tick-helper pam-session SERVICE USER DIR SHELL COMMAND` in the
/// job's place (same session, process group, pipes and timeout handling). That wrapper, as
/// root and with a clean environment (the crontab's environment arrives on descriptor
/// [`ENV_FD`], never as the wrapper's own, so `LD_PRELOAD=` in a user's crontab cannot reach a
/// root process, and a large one cannot make the wrapper's exec fail with E2BIG):
///
/// 1. `pam_start(SERVICE, USER)`, `PAM_TTY=cron`, `pam_acct_mgmt`,
///    `pam_setcred(PAM_ESTABLISH_CRED)`, `pam_open_session` (cronie's order, `PAM_SILENT`);
/// 2. sets the user's groups (`initgroups`) and `pam_setcred(PAM_REINITIALIZE_CRED)`, as
///    cronie does, so groups a module adds (`pam_group`) are kept: the job gets the wrapper's
///    resulting group list;
/// 3. adds `pam_getenvlist` to the job's environment where the crontab does not set a name
///    (cronie: the crontab's settings win), then runs `SHELL -c COMMAND` as the user in DIR,
///    inheriting what the session set on the wrapper (limits, loginuid, keyring);
/// 4. waits, `pam_setcred(PAM_DELETE_CRED)`, `pam_close_session`, `pam_end`, and exits as
///    the job did (same code, or killed by the same signal).
///
/// It ignores SIGTERM/SIGINT/SIGHUP (the job does not: caught signals reset at exec) so a
/// timeout's SIGTERM to the process group stops the job and the session still closes; the
/// SIGKILL after the grace period ends both. A PAM refusal is reported on descriptor 3, a
/// pipe the agent reads after the wrapper exits, and fails the run with that reason (it is
/// not the job's exit status). It refuses to run unless started by real root (not set-id).
///
/// With SELinux (feature `selinux`) the agent decides the job's context before starting the
/// wrapper and passes it as two more arguments, `CONTEXT REQUIRED` (`1` when enforcing): the
/// wrapper sets it on the job's child only, right before its exec (`privdrop`), so the wrapper
/// and the PAM modules keep the agent's context and only the job transitions. (cronie calls
/// `setexeccon` in its job process between `pam_setcred` and `pam_open_session`, so a session
/// module that execs a helper would run it in the job's context too.)
#[cfg(all(feature = "pam", target_os = "linux"))]
pub mod pam {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;

    /// The wrapper's status descriptor.
    pub const STATUS_FD: i32 = 3;
    /// The descriptor the job's environment arrives on (`NAME=value` entries separated by NUL,
    /// up to EOF).
    pub const ENV_FD: i32 = 4;
    /// The most job environment passed to the wrapper: what a pipe can hold at its largest by
    /// default (`/proc/sys/fs/pipe-max-size`), and more than an exec accepts anyway.
    pub const MAX_ENV: usize = 1 << 20;
    /// `PAM_TTY` for job sessions, as cronie sets it.
    pub const TTY: &str = "cron";

    /// The PAM service: `cron` (Debian, the name Tick documents), else `crond` where only that
    /// file exists (cronie on Red Hat/SUSE), so a stock config applies either way.
    pub fn service() -> &'static str {
        let has = |n: &str| {
            ["/etc/pam.d", "/usr/lib/pam.d", "/usr/etc/pam.d"]
                .iter()
                .any(|d| Path::new(d).join(n).exists())
        };
        if !has("cron") && has("crond") {
            "crond"
        } else {
            "cron"
        }
    }

    pub fn encode_env(env: &BTreeMap<String, String>) -> Vec<u8> {
        let mut b = Vec::new();
        for (k, v) in env {
            if !b.is_empty() {
                b.push(0);
            }
            b.extend_from_slice(k.as_bytes());
            b.push(b'=');
            b.extend_from_slice(v.as_bytes());
        }
        b
    }

    pub fn decode_env(b: &[u8]) -> Option<BTreeMap<String, String>> {
        if b.is_empty() {
            return Some(BTreeMap::new());
        }
        let text = std::str::from_utf8(b).ok()?;
        Some(crate::env_map(text.split('\0')))
    }

    /// The job's environment with the PAM environment added under it.
    pub fn merge_env(job: &mut BTreeMap<String, String>, pam: Vec<(String, String)>) {
        for (k, v) in pam {
            job.entry(k).or_insert(v);
        }
    }

    /// The pipes of a wrapper about to be started: the status pipe and the job's environment,
    /// whose child ends the caller keeps until spawn returns, then calls [`Prepared::spawned`].
    pub struct Prepared {
        status: std::io::PipeReader,
        status_w: std::io::PipeWriter,
        env_r: std::io::PipeReader,
    }

    impl Prepared {
        /// Closes this process's copies of the child's ends and returns the status pipe, to
        /// read after the wrapper exited.
        pub fn spawned(self) -> std::io::PipeReader {
            drop((self.status_w, self.env_r));
            self.status
        }
    }

    /// A pipe already holding `data` and closed for writing (its buffer grown to fit; what
    /// does not fit even then is refused, never written by a thread that could block).
    fn filled_pipe(data: &[u8]) -> std::io::Result<std::io::PipeReader> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let (r, mut w) = std::io::pipe()?;
        if data.is_empty() {
            return Ok(r);
        }
        let too_large = || {
            std::io::Error::other(format!(
                "the job's environment is too large to pass on ({} bytes, at most {MAX_ENV})",
                data.len()
            ))
        };
        if data.len() > MAX_ENV {
            return Err(too_large());
        }
        let want = i32::try_from(data.len()).unwrap_or(i32::MAX);
        let _ = fcntl(&w, FcntlArg::F_SETPIPE_SZ(want)); // the default 64 KiB may already do
        fcntl(&w, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(std::io::Error::from)?;
        match w.write_all(data) {
            Ok(()) => Ok(r),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(too_large()),
            Err(e) => Err(e),
        }
    }

    /// The wrapper command for a job, and its pipes.
    pub fn command(
        s: &crate::Spec,
        user: &str,
        sel: &crate::selinux::Decision,
    ) -> std::io::Result<(Command, Prepared)> {
        let empty = BTreeMap::new();
        let env_r = filled_pipe(&encode_env(s.env.as_deref().unwrap_or(&empty)))?;
        let (status, status_w) = std::io::pipe()?;
        let exe = helper_exe().ok_or_else(|| std::io::Error::other("no PAM helper"))?;
        let mut cmd = Command::new(exe);
        cmd.arg(ARG)
            .arg("pam-session")
            .arg(service())
            .arg(user)
            .arg(&s.dir)
            .arg(&s.shell)
            .arg(&s.command);
        if let Some(c) = &sel.context {
            cmd.arg(c).arg(if sel.enforcing { "1" } else { "0" });
        }
        cmd.env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
        crate::privdrop::pass_fd(&mut cmd, status_w.as_raw_fd(), STATUS_FD);
        crate::privdrop::pass_fd(&mut cmd, env_r.as_raw_fd(), ENV_FD);
        Ok((
            cmd,
            Prepared {
                status,
                status_w,
                env_r,
            },
        ))
    }

    /// The refusal the wrapper reported, if any (read after it exited).
    pub fn read_status(mut rd: std::io::PipeReader) -> Option<String> {
        let mut b = String::new();
        let _ = (&mut rd).take(64 << 10).read_to_string(&mut b);
        b.lines()
            .find_map(|l| l.strip_prefix("err ").map(str::to_string))
    }

    /// Reads the job's environment from [`ENV_FD`].
    fn read_env() -> Option<BTreeMap<String, String>> {
        let f = crate::privdrop::take_fd(ENV_FD)?;
        let mut b = Vec::new();
        f.take(MAX_ENV as u64 + 1).read_to_end(&mut b).ok()?;
        if b.len() > MAX_ENV {
            return None;
        }
        decode_env(&b)
    }

    /// The groups the job gets: the user's (`initgroups`), plus what PAM adds when asked to
    /// reinitialize credentials, read back from this process (cronie's `cron_change_groups`).
    fn session_groups(
        pam: &mut tick_pam::Session,
        user: &str,
        gid: u32,
    ) -> Result<Vec<u32>, String> {
        use nix::unistd::{Gid, getgroups, initgroups};
        let name = std::ffi::CString::new(user).map_err(|_| "bad user name".to_string())?;
        initgroups(&name, Gid::from_raw(gid)).map_err(|e| format!("initgroups: {}", e.desc()))?;
        // cronie ignores its result too: a stack without credential modules may refuse it.
        let _ = pam.reinitialize_cred();
        let gs = getgroups().map_err(|e| format!("getgroups: {}", e.desc()))?;
        Ok(gs.into_iter().map(Gid::as_raw).collect())
    }

    /// `pam-session SERVICE USER DIR SHELL COMMAND [CONTEXT REQUIRED]`.
    pub fn session_main(args: &[String]) -> i32 {
        let mut status = crate::privdrop::take_fd(STATUS_FD);
        let report = |status: &mut Option<std::fs::File>, msg: &str| {
            match status.as_mut() {
                Some(f) => {
                    let _ = writeln!(f, "err {}", msg.replace('\n', " "));
                }
                None => eprintln!("tick: {msg}"),
            }
            1
        };
        // Only the agent, as real root, starts it: never a set-id binary or another user.
        let root = nix::unistd::getuid().is_root() && nix::unistd::geteuid().is_root();
        if !root || set_id() {
            return report(&mut status, "pam-session: refused: not started by root");
        }
        let (fixed, sel) = args.split_at(args.len().min(5));
        let [service, user, dir, shell, command] = fixed else {
            return report(&mut status, "pam-session: bad arguments");
        };
        let sel = match sel {
            [] => crate::selinux::Decision::default(),
            [c, req] if req == "0" || req == "1" => crate::selinux::Decision {
                context: Some(c.clone()),
                enforcing: req == "1",
                warnings: Vec::new(),
            },
            _ => return report(&mut status, "pam-session: bad arguments"),
        };
        let Some(mut env) = read_env() else {
            return report(&mut status, "pam-session: bad job environment");
        };
        let q = tick_assert::go::quote(user);
        let mut cred = match proc::credential_for(user) {
            Ok(c) => c,
            Err(e) => return report(&mut status, &e),
        };
        crate::privdrop::survive_termination();
        let mut pam = match tick_pam::Session::start(service, user, TTY) {
            Ok(p) => p,
            Err(e) => return report(&mut status, &format!("run as {q}: pam ({service}): {e}")),
        };
        for step in [
            tick_pam::Session::acct_mgmt,
            tick_pam::Session::establish_cred,
            tick_pam::Session::open_session,
        ] {
            if let Err(e) = step(&mut pam) {
                return report(&mut status, &format!("run as {q}: pam ({service}): {e}"));
            }
        }
        if let Some(c) = cred.as_mut() {
            match session_groups(&mut pam, user, c.gid) {
                Ok(gs) => c.groups = gs,
                Err(e) => return report(&mut status, &format!("run as {q}: {e}")),
            }
        }
        merge_env(&mut env, tick_pam::split_env(pam.env_list()));
        let mut cmd = Command::new(shell);
        cmd.arg("-c").arg(command).env_clear().envs(&env);
        if let Err(e) = proc::set_exec_context(&mut cmd, &sel) {
            return report(&mut status, &e);
        }
        match &cred {
            Some(c) => proc::apply_credential_in(&mut cmd, c, Path::new(dir)),
            None => {
                cmd.current_dir(dir);
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                drop(pam);
                let mut why = format!("start: fork/exec {shell}: {}", proc::io_error(&e));
                if let Some(c) = &sel.context {
                    why = format!("{why} (SELinux exec context {c})");
                }
                return report(&mut status, &why);
            }
        };
        if let Some(f) = status.as_mut() {
            let _ = writeln!(f, "ok");
        }
        drop(status);
        let st = child.wait();
        if let Err(e) = pam.close() {
            eprintln!("tick: run as {q}: pam ({service}): {e}");
        }
        match st {
            Ok(st) => match (st.code(), st.signal()) {
                (Some(c), _) => c,
                (None, Some(sig)) => crate::privdrop::die_by_signal(sig),
                _ => 1,
            },
            Err(_) => 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_ignores_ordinary_arguments() {
        // (Not `dispatch`: that would make this test binary pose as the helper.)
        assert_eq!(run_mode(&[]), None);
        assert_eq!(run_mode(&["run".to_string()]), None);
        assert_eq!(run_mode(&[ARG.to_string(), "nope".to_string()]), Some(2));
        assert_eq!(helper_exe(), None);
        assert!(!pam_enabled());
    }

    #[test]
    fn file_check_replies_for_a_pattern() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        let pat = format!("{}/*.txt", dir.path().display());
        let mut out = Vec::new();
        assert_eq!(file_check_main(&mut pat.as_bytes(), &mut out), 0);
        let a = tick_assert::decode_match(&out).unwrap();
        assert_eq!((a.path.ends_with("/a.txt"), a.size), (true, 5));
        let mut out = Vec::new();
        assert_eq!(file_check_main(&mut &b"/x/**/y"[..], &mut out), 0);
        assert!(
            tick_assert::decode_match(&out)
                .unwrap_err()
                .contains("not allowed")
        );
    }

    #[test]
    fn file_check_children_are_bounded() {
        // A stand-in child that never answers: the check gives up at the deadline.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("exec sleep 5")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let t = Instant::now();
        let e = run_file_check(cmd, "/x", Duration::from_millis(100)).unwrap_err();
        assert_eq!(e, "file check did not finish within 100ms");
        assert!(t.elapsed() < Duration::from_secs(4));
        // One that fails says how, with its last stderr line.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("echo boom >&2; exit 3")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let e = run_file_check(cmd, "/x", Duration::from_secs(5)).unwrap_err();
        assert_eq!(e, "file check failed: exit status 3: boom");
        // One that answers is decoded.
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("cat >/dev/null; printf 'err\\nno file matches /x'")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let e = run_file_check(cmd, "/x", Duration::from_secs(5)).unwrap_err();
        assert_eq!(e, "no file matches /x");
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Whether `pid` is gone: no process, or (on Linux) a zombie, dead but not yet reaped by
    /// whoever inherited it (on CI that is the runner, not this test).
    fn gone(pid: &str) -> bool {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            #[cfg(target_os = "linux")]
            if std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|st| {
                st.rsplit(')')
                    .next()
                    .unwrap_or("")
                    .trim_start()
                    .starts_with('Z')
            }) {
                return true;
            }
            let alive = Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !alive {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_file_check_cannot_hold_the_run_open() {
        // A reply, then a process in a session of its own that keeps stdout and stderr: the
        // check ends at once (not at the timeout, not never) and does not trust the reply.
        let dir = tempfile::tempdir().unwrap();
        let pidf = dir.path().join("pid");
        let script = format!(
            "cat >/dev/null; printf 'err\\nfake'; perl -e 'use POSIX; fork and exit; POSIX::setsid(); \
             open(F, \">{}\"); print F $$; close F; sleep 30' & wait; exit 0",
            pidf.display()
        );
        let t = Instant::now();
        let e = run_file_check(sh(&script), "/x", Duration::from_secs(20)).unwrap_err();
        assert_eq!(e, "file check exited but left its output open");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        let pid = std::fs::read_to_string(&pidf).unwrap();
        let _ = Command::new("kill").args(["-9", pid.trim()]).status();
        // A timeout kills its whole session, not only the process itself.
        let script = format!("sleep 30 & echo $! > {}; exec sleep 30", pidf.display());
        let e = run_file_check(sh(&script), "/x", Duration::from_millis(300)).unwrap_err();
        assert_eq!(e, "file check did not finish within 300ms");
        let pid = std::fs::read_to_string(&pidf).unwrap();
        assert!(gone(pid.trim()), "the check's background process survived");
        // A long reply is refused, not decoded.
        let e = run_file_check(
            sh("cat >/dev/null; printf 'ok 1 2 3\\n'; head -c 100000 /dev/zero | tr '\\0' a"),
            "/x",
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(e, "malformed reply from the file check");
        // A pattern larger than a pipe's buffer is fed while the reply is read.
        let big = "/x".repeat(60 << 10);
        let e = run_file_check(
            sh("wc -c | tr -d ' ' >&2; exit 1"),
            &big,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(
            e,
            format!("file check failed: exit status 1: {}", big.len())
        );
    }

    #[cfg(all(feature = "pam", target_os = "linux"))]
    #[test]
    fn job_environments_survive_the_trip() {
        use std::collections::BTreeMap;
        let env = BTreeMap::from([
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "x=y z\t\u{e9}".to_string()),
            ("EMPTY".to_string(), String::new()),
        ]);
        assert_eq!(pam::decode_env(&pam::encode_env(&env)), Some(env.clone()));
        assert_eq!(pam::decode_env(b""), Some(BTreeMap::new()));
        assert_eq!(pam::decode_env(b"\xff"), None);
        let mut job = env;
        pam::merge_env(
            &mut job,
            vec![
                ("A".into(), "pam".into()),
                ("LANG".into(), "C.UTF-8".into()),
            ],
        );
        assert_eq!(job["A"], "1");
        assert_eq!(job["LANG"], "C.UTF-8");
    }
}
