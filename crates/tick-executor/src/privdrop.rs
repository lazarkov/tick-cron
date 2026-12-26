//! The one place tick needs `unsafe`: work between fork and exec that std cannot do.
//!
//! std's `CommandExt::uid`/`gid` cannot set supplementary groups (`groups` is unstable), and
//! std runs `pre_exec` closures only after its own uid switch and directory change, so the whole
//! switch happens in a `pre_exec` closure: `setgroups`, then `setgid`, then `setuid`, then
//! `chdir` (so the directory is entered with the user's rights, not root's). std has no
//! `setsid` either: [`new_session`] adds it when tick has a terminal, and [`set_exec_context`] the job's SELinux context
//! (libselinux's `setexeccon` is not async-signal-safe).
//!
//! Safety of the closures: they run in the forked child, where only async-signal-safe
//! operations are allowed. They allocate nothing (the group list and the directory are
//! converted before fork and moved in) and only perform raw syscalls through nix's thin
//! wrappers.
#![allow(unsafe_code)]

#[cfg(not(target_vendor = "apple"))]
use crate::proc::Credential;
use nix::unistd::setsid;
#[cfg(not(target_vendor = "apple"))]
use nix::unistd::{Gid, Uid, chdir, setgid, setgroups, setuid};
#[cfg(not(target_vendor = "apple"))]
use std::ffi::CString;
#[cfg(not(target_vendor = "apple"))]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
#[cfg(not(target_vendor = "apple"))]
use std::path::Path;
use std::process::Command;

/// Makes `cmd`'s child drop to `cred` right before exec, then change to `dir` (if given and
/// not empty) as that user.
#[cfg(not(target_vendor = "apple"))]
pub fn drop_privileges(cmd: &mut Command, cred: &Credential, dir: Option<&Path>) {
    let groups: Vec<Gid> = cred.groups.iter().map(|g| Gid::from_raw(*g)).collect();
    let (uid, gid) = (Uid::from_raw(cred.uid), Gid::from_raw(cred.gid));
    let dir = dir
        .filter(|d| !d.as_os_str().is_empty())
        .and_then(|d| CString::new(d.as_os_str().as_bytes()).ok());
    // SAFETY: see the module docs; the closure only issues async-signal-safe syscalls on data
    // prepared before fork.
    unsafe {
        cmd.pre_exec(move || {
            setgroups(&groups)?;
            setgid(gid)?;
            setuid(uid)?;
            if let Some(d) = &dir {
                chdir(d.as_c_str())?;
            }
            Ok(())
        });
    }
}

/// Makes `cmd`'s child exec in the SELinux context `context` (raw form): libselinux's
/// `setexeccon`, without libselinux, which may allocate and is not async-signal-safe. The
/// closure opens `/proc/self/attr/exec` (in the forked child the only thread is the process
/// itself), writes the context with its NUL as libselinux does, and closes it: three raw
/// syscalls on a path and a string prepared before fork. Register it before
/// [`drop_privileges`]: writing the attribute needs the root identity cron writes it with.
/// The kernel keeps it across setuid and applies it to the next execve only. With
/// `required` (SELinux enforcing) a failure fails the start; otherwise it is ignored.
#[cfg(target_os = "linux")]
pub fn set_exec_context(cmd: &mut Command, context: CString, required: bool) {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::Mode;
    const ATTR: &std::ffi::CStr = c"/proc/self/attr/exec";
    // SAFETY: see above; open, write and close are async-signal-safe, the path is a static
    // C string (nix passes a `CStr` through without copying) and `context` was converted
    // before fork.
    unsafe {
        cmd.pre_exec(move || {
            let set = || -> nix::Result<()> {
                let fd = open(ATTR, OFlag::O_WRONLY | OFlag::O_CLOEXEC, Mode::empty())?;
                let b = context.as_bytes_with_nul();
                if nix::unistd::write(&fd, b)? != b.len() {
                    return Err(nix::errno::Errno::EIO);
                }
                Ok(()) // the descriptor closes on drop
            };
            match set() {
                Err(e) if required => Err(e.into()),
                _ => Ok(()),
            }
        });
    }
}

/// Makes `cmd`'s child lead its own process group (pgid = pid), so a timeout's kill reaches
/// all of it and nothing it does signals tick's group. When tick has a controlling terminal
/// (started from a shell) the child starts a new session instead, which also detaches it from
/// that terminal, as cron's jobs are. A daemon has no terminal to detach from, and there the
/// plain process group lets std start the job with `posix_spawn` rather than forking all of
/// tick: a `pre_exec` closure forces a fork, which with hundreds of jobs running costs twice
/// the CPU and start latency of a burst.
pub fn new_session(cmd: &mut Command) {
    if !has_controlling_terminal() {
        cmd.process_group(0);
        return;
    }
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            setsid()?;
            Ok(())
        });
    }
}

/// Whether this process has a controlling terminal (checked once): `/dev/tty` opens only then.
pub(crate) fn has_controlling_terminal() -> bool {
    static TTY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TTY.get_or_init(|| {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOCTTY)
            .open("/dev/tty")
            .is_ok()
    })
}

/// Makes the open descriptor `fd` the child's descriptor `target`, inherited across exec (the
/// parent's copy stays close-on-exec, so no other child sees it). Used for a PAM wrapper's
/// status pipe and the uplink helper's spool directory.
pub fn pass_fd(cmd: &mut Command, fd: std::os::fd::RawFd, target: std::os::fd::RawFd) {
    use nix::libc;
    // SAFETY: dup2 and fcntl are async-signal-safe; `fd` is kept open by the caller until
    // spawn returns, so it is valid in the child.
    unsafe {
        cmd.pre_exec(move || {
            let rc = if fd == target {
                // dup2(fd, fd) would keep close-on-exec: clear it instead.
                libc::fcntl(fd, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, target)
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The inherited descriptor `fd` (see [`pass_fd`]) as an owned file, made close-on-exec so the
/// job does not inherit it. `None` if `fd` is not open. Call once per process.
#[cfg(all(feature = "pam", target_os = "linux"))]
pub fn take_fd(fd: std::os::fd::RawFd) -> Option<std::fs::File> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use std::os::fd::{BorrowedFd, FromRawFd};
    // SAFETY: borrowed only for the duration of the fcntl calls; F_GETFD fails with EBADF if
    // `fd` is not open, in which case nothing takes ownership of it.
    let b = unsafe { BorrowedFd::borrow_raw(fd) };
    fcntl(b, FcntlArg::F_GETFD).ok()?;
    fcntl(b, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).ok()?;
    // SAFETY: `fd` is open, was inherited for this purpose, and nothing else in the process
    // owns it (the caller takes it once, at startup).
    Some(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(all(feature = "pam", target_os = "linux"))]
extern "C" fn ignore_signal(_: nix::libc::c_int) {}

/// Makes SIGTERM, SIGINT and SIGHUP no-ops for this process (a PAM wrapper that must outlive
/// its job to close the session). A caught signal reverts to the default action across exec,
/// so the job itself still gets the default behaviour, unlike with SIG_IGN.
#[cfg(all(feature = "pam", target_os = "linux"))]
pub fn survive_termination() {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    let act = SigAction::new(
        SigHandler::Handler(ignore_signal),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    for s in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        // SAFETY: the handler is an empty extern "C" function (trivially async-signal-safe).
        let _ = unsafe { sigaction(s, &act) };
    }
}

/// Ends this process the way its job ended: killed by `sig` (default action restored, no core
/// dump), falling back to exit status 128+`sig`.
#[cfg(all(feature = "pam", target_os = "linux"))]
pub fn die_by_signal(sig: i32) -> ! {
    use nix::sys::signal::{SigHandler, SigSet, Signal, raise, signal};
    if let Ok(s) = Signal::try_from(sig) {
        let _ = nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0);
        // SAFETY: restoring the default action installs no handler.
        let _ = unsafe { signal(s, SigHandler::SigDfl) };
        let mut set = SigSet::empty();
        set.add(s);
        let _ = set.thread_unblock();
        let _ = raise(s);
    }
    std::process::exit(128 + sig)
}

/// Makes `cmd`'s child move itself into the cgroup whose `cgroup.procs` is open as `procs`
/// ("0" names the writer), so it and everything it starts are in that cgroup from exec on.
/// Register it before [`drop_privileges`]: the move needs root.
#[cfg(target_os = "linux")]
pub fn join_cgroup(cmd: &mut Command, procs: std::os::fd::RawFd) {
    use nix::libc;
    // SAFETY: write is async-signal-safe; `procs` is kept open by the caller (the run's
    // `cgroup::Slot`) until the job ends, so it is valid in the child.
    unsafe {
        cmd.pre_exec(move || {
            if libc::write(procs, b"0".as_ptr().cast(), 1) != 1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Lowers `cmd`'s child's `RLIMIT_NPROC` (the number of processes its user may have) to at
/// most `max`; never raises it. Register it before [`drop_privileges`]: the limit is then
/// counted against the user it switches to.
#[cfg(target_os = "linux")]
pub fn limit_processes(cmd: &mut Command, max: u64) {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    // SAFETY: getrlimit and setrlimit are async-signal-safe raw syscalls.
    unsafe {
        cmd.pre_exec(move || {
            let (soft, hard) = getrlimit(Resource::RLIMIT_NPROC)?;
            setrlimit(Resource::RLIMIT_NPROC, soft.min(max), hard.min(max))?;
            Ok(())
        });
    }
}
