//! The one place Tick needs `unsafe`: work between fork and exec that std cannot do.
//!
//! std's `CommandExt::uid`/`gid` cannot set supplementary groups (`groups` is unstable), and
//! std runs `pre_exec` closures only after its own uid switch and directory change, so the whole
//! switch happens in a `pre_exec` closure: `setgroups`, then `setgid`, then `setuid`, then
//! `chdir` (so the directory is entered with the user's rights, not root's). std has no
//! `setsid` either: [`new_session`] adds it.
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

/// Makes `cmd`'s child start a new session: it leads its own process group (pgid = pid) and
/// has no controlling terminal.
pub fn new_session(cmd: &mut Command) {
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            setsid()?;
            Ok(())
        });
    }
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
