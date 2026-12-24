//! Process plumbing: process groups, group signals, user switching and exit statuses.
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
#[cfg(target_vendor = "apple")]
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};

/// Formats an I/O error the way Go prints syscall errors ("no such file or directory").
pub fn io_error(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => nix::errno::Errno::from_raw(code).desc().to_lowercase(),
        None => e.to_string(),
    }
}

/// Puts the child in its own session (and so its own process group, pgid = pid), so the whole
/// job can be signaled at once and it has no controlling terminal: a job must not reach the
/// terminal `tick run` was started from (cron calls setsid() for the same reason).
pub fn set_process_group(cmd: &mut Command) {
    crate::privdrop::new_session(cmd);
}

/// Whether the child `pid` (of this process, not yet reaped) has exited, without reaping it,
/// so its process group can still be signaled safely; `None` when that cannot be told without
/// reaping (the caller then uses `try_wait`).
pub fn exited_unreaped(pid: u32) -> Option<bool> {
    crate::supervise::exited(pid)
}

/// Signals the job's whole process group (`pid` is the group leader), so grandchildren die
/// with the shell. Errors (group already gone) are ignored.
pub fn signal_group(pid: Option<u32>, kill: bool) {
    let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) else {
        return;
    };
    let sig = if kill {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    let _ = killpg(Pid::from_raw(pid), sig);
}

/// The identity a child switches to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub uid: u32,
    pub gid: u32,
    /// Supplementary groups (applied on Linux; macOS drops them, see [`apply_credential`]).
    pub groups: Vec<u32>,
}

/// Resolves the credential to run as `name`. `None` means "run as this process": `name` is empty
/// or the current user. Switching to another user requires root.
pub fn credential_for(name: &str) -> Result<Option<Credential>, String> {
    if name.is_empty() {
        return Ok(None);
    }
    // The agent's own account never changes: look it up once, not on every run.
    static CURRENT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let cur = CURRENT.get_or_init(|| {
        nix::unistd::User::from_uid(nix::unistd::getuid())
            .ok()
            .flatten()
            .map(|u| u.name)
    });
    if cur.as_deref() == Some(name) {
        return Ok(None);
    }
    let q = tick_assert::go::quote(name);
    let u = match nix::unistd::User::from_name(name) {
        Ok(Some(u)) => u,
        Ok(None) => return Err(format!("run as {q}: user: unknown user {name}")),
        Err(e) => return Err(format!("run as {q}: {}", e.desc())),
    };
    if !nix::unistd::geteuid().is_root() {
        return Err(format!("run as {q}: tick must run as root to switch users"));
    }
    Ok(Some(Credential {
        uid: u.uid.as_raw(),
        gid: u.gid.as_raw(),
        groups: group_ids(&u),
    }))
}

#[cfg(not(target_vendor = "apple"))]
fn group_ids(u: &nix::unistd::User) -> Vec<u32> {
    let Ok(name) = std::ffi::CString::new(u.name.as_bytes()) else {
        return vec![u.gid.as_raw()];
    };
    match nix::unistd::getgrouplist(&name, u.gid) {
        Ok(gs) => gs.into_iter().map(|g| g.as_raw()).collect(),
        Err(_) => vec![u.gid.as_raw()],
    }
}

#[cfg(target_vendor = "apple")]
fn group_ids(u: &nix::unistd::User) -> Vec<u32> {
    vec![u.gid.as_raw()]
}

/// Arranges for `cmd` to run with `cred`. On Linux the child sets its supplementary groups,
/// gid and uid right before exec (see the `privdrop` module); elsewhere std's uid/gid switch is
/// used, which clears supplementary groups.
pub fn apply_credential(cmd: &mut Command, cred: &Credential) {
    #[cfg(not(target_vendor = "apple"))]
    crate::privdrop::drop_privileges(cmd, cred, None);
    #[cfg(target_vendor = "apple")]
    {
        cmd.gid(cred.gid).uid(cred.uid);
    }
}

/// [`apply_credential`], then enters `dir` as that user (an empty `dir` changes nothing).
/// std changes directory before running `pre_exec` closures, so on Linux the directory change
/// moves into the closure, after `setuid`; std's own uid switch (macOS) already precedes it.
pub fn apply_credential_in(cmd: &mut Command, cred: &Credential, dir: &std::path::Path) {
    #[cfg(not(target_vendor = "apple"))]
    crate::privdrop::drop_privileges(cmd, cred, Some(dir));
    #[cfg(target_vendor = "apple")]
    {
        cmd.gid(cred.gid).uid(cred.uid);
        if !dir.as_os_str().is_empty() {
            cmd.current_dir(dir);
        }
    }
}

/// How waiting for a process ended besides its status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitError {
    /// The process exited but a background child kept stdout/stderr open past the wait delay.
    WaitDelay,
    /// Anything else (e.g. copying output failed).
    Other(String),
}

/// Turns a wait result into an exit code (128+N for signal N, as shells report it) and a reason.
pub fn exit_info(status: Option<ExitStatus>, err: Option<&WaitError>) -> (i32, String) {
    let Some(st) = status else {
        return match err {
            Some(WaitError::Other(e)) => (-1, e.clone()),
            Some(WaitError::WaitDelay) => (-1, "wait delay expired".to_string()),
            None => (-1, "no process state".to_string()),
        };
    };
    if let Some(sig) = st.signal() {
        return (128 + sig, format!("killed by signal {}", signal_name(sig)));
    }
    let code = st.code().unwrap_or(-1);
    match (code, err) {
        (0, Some(WaitError::WaitDelay)) => (0, String::new()),
        (0, Some(WaitError::Other(e))) => (-1, e.clone()),
        (0, None) => (0, String::new()),
        (c, _) => (c, format!("exit status {c}")),
    }
}

/// Go's description of a signal ("killed", "terminated"), as `syscall.Signal.String` prints it.
pub fn signal_name(sig: i32) -> String {
    let Ok(s) = Signal::try_from(sig) else {
        return format!("signal {sig}");
    };
    match s {
        Signal::SIGHUP => "hangup",
        Signal::SIGINT => "interrupt",
        Signal::SIGQUIT => "quit",
        Signal::SIGILL => "illegal instruction",
        Signal::SIGTRAP => "trace/breakpoint trap",
        #[cfg(target_vendor = "apple")]
        Signal::SIGABRT => "abort trap",
        #[cfg(not(target_vendor = "apple"))]
        Signal::SIGABRT => "aborted",
        Signal::SIGBUS => "bus error",
        Signal::SIGFPE => "floating point exception",
        Signal::SIGKILL => "killed",
        Signal::SIGUSR1 => "user defined signal 1",
        Signal::SIGSEGV => "segmentation fault",
        Signal::SIGUSR2 => "user defined signal 2",
        Signal::SIGPIPE => "broken pipe",
        Signal::SIGALRM => "alarm clock",
        Signal::SIGTERM => "terminated",
        Signal::SIGXCPU => "cputime limit exceeded",
        Signal::SIGXFSZ => "file size limit exceeded",
        _ => return format!("signal {sig}"),
    }
    .to_string()
}

/// A wait status for tests and callers that synthesize results.
pub fn exit_status_from_raw(raw: i32) -> ExitStatus {
    ExitStatus::from_raw(raw)
}

/// Makes the open descriptor `fd` the child's descriptor `target` across exec, without making
/// it inheritable in this process (no other child sees it). `fd` must stay open until spawn
/// returns.
pub fn pass_fd(cmd: &mut Command, fd: std::os::fd::BorrowedFd<'_>, target: i32) {
    use std::os::fd::AsRawFd;
    crate::privdrop::pass_fd(cmd, fd.as_raw_fd(), target);
}

/// Makes `cmd`'s child exec in the SELinux context `d` asks for, if any (see [`crate::selinux`]):
/// written before any user switch registered after this call. When the decision was made
/// while enforcing, failing to set it fails the start; permissive, it is ignored (cronie).
pub fn set_exec_context(cmd: &mut Command, d: &crate::selinux::Decision) -> Result<(), String> {
    let Some(c) = &d.context else {
        return Ok(());
    };
    let raw = std::ffi::CString::new(c.as_bytes())
        .map_err(|_| format!("selinux: malformed context {c:?}"))?;
    #[cfg(target_os = "linux")]
    {
        crate::privdrop::set_exec_context(cmd, raw, d.enforcing);
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cmd, raw);
        Err("selinux: exec contexts need Linux".to_string())
    }
}
