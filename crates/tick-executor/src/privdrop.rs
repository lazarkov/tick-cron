//! The one place Tick needs `unsafe`: switching a child to another user on Linux.
//!
//! std's `CommandExt::uid`/`gid` cannot set supplementary groups (`groups` is unstable), and
//! std runs `pre_exec` closures only after its own uid switch, so the whole switch happens in a
//! `pre_exec` closure: `setgroups`, then `setgid`, then `setuid`, between fork and exec.
//!
//! Safety of the closure: it runs in the forked child, where only async-signal-safe operations
//! are allowed. It allocates nothing (the group list is converted before fork and moved in) and
//! only performs the three raw syscalls through nix's thin wrappers.
#![allow(unsafe_code)]

use crate::proc::Credential;
use nix::unistd::{Gid, Uid, setgid, setgroups, setuid};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Makes `cmd`'s child drop to `cred` right before exec.
pub fn drop_privileges(cmd: &mut Command, cred: &Credential) {
    let groups: Vec<Gid> = cred.groups.iter().map(|g| Gid::from_raw(*g)).collect();
    let (uid, gid) = (Uid::from_raw(cred.uid), Gid::from_raw(cred.gid));
    // SAFETY: see the module docs; the closure only issues async-signal-safe syscalls on data
    // prepared before fork.
    unsafe {
        cmd.pre_exec(move || {
            setgroups(&groups)?;
            setgid(gid)?;
            setuid(uid)?;
            Ok(())
        });
    }
}
