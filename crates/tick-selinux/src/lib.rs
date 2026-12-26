//! Minimal libselinux bindings for running a cron job in its SELinux context: the calls
//! cronie's `security.c` makes, nothing else.
//!
//! cronie (built `--with-selinux`) computes each crontab's job context when it loads it:
//! `getseuserbyname` and `get_default_context_with_level` for a user crontab (the user's
//! SELinux user and level, from crond's own context), `getcon` and
//! `get_default_context_with_rolelevel` with crond's own user and role for a system crontab;
//! then it checks with `security_compute_av` that this context may use the crontab file's
//! context (`fgetfilecon`) as an `entrypoint` (class `file`), as if the crontab were the
//! job's executable. Right before the job it calls `setexeccon` so the job's `execve`
//! transitions to that context. This crate wraps exactly those calls; the decisions
//! (enforcing versus permissive, `MLS_LEVEL`) are tick-executor's, and the exec context
//! itself is written in the forked child without libselinux (an async-signal-safe
//! `open`/`write` of `/proc/self/attr/exec`, see tick-executor's `privdrop`).
//!
//! Hand-written FFI rather than `selinux-sys`/`selinux`: those run bindgen (libclang) at build
//! time; the dozen declarations below are libselinux's stable ABI (`<selinux/selinux.h>`,
//! `<selinux/get_context_list.h>`). It links libselinux directly (no dlopen). Without the
//! `link` feature (or off Linux) the crate is a stub that reports SELinux as disabled, so the
//! workspace builds without the SELinux development files.
//!
//! libselinux initializes global state lazily (the selinuxfs mount, the policy root, the
//! class map) and does not document its thread safety, while tick runs jobs on many threads:
//! every call here holds one process-wide lock.
//!
//! All `unsafe` in tick's SELinux support lives in this crate (besides the `pre_exec`
//! registration in tick-executor's `privdrop`, which needs no libselinux).
#![deny(unsafe_op_in_unsafe_fn)]

use std::fmt;

/// A libselinux failure: the call that failed and why (its errno, or what was wrong).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub call: &'static str,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.call, self.message)
    }
}

impl std::error::Error for Error {}

/// Whether this build can use SELinux.
pub const AVAILABLE: bool = cfg!(all(feature = "link", target_os = "linux"));

/// The parts of a security context `user:role:type[:range]` (the range, MLS/MCS only, may
/// itself hold colons: `s0-s0:c0.c1023`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context<'a> {
    pub user: &'a str,
    pub role: &'a str,
    pub kind: &'a str,
    pub range: Option<&'a str>,
}

impl<'a> Context<'a> {
    /// Splits a context string; `None` unless it has a non-empty user, role and type.
    pub fn parse(s: &'a str) -> Option<Context<'a>> {
        let mut it = s.splitn(4, ':');
        let (user, role, kind) = (it.next()?, it.next()?, it.next()?);
        let range = it.next();
        if user.is_empty() || role.is_empty() || kind.is_empty() || range == Some("") {
            return None;
        }
        Some(Context {
            user,
            role,
            kind,
            range,
        })
    }

    /// The same context with its range replaced (cronie's `context_range_set`, for
    /// `MLS_LEVEL`).
    pub fn with_range(&self, range: &str) -> String {
        format!("{}:{}:{}:{range}", self.user, self.role, self.kind)
    }
}

impl fmt::Display for Context<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.user, self.role, self.kind)?;
        if let Some(r) = self.range {
            write!(f, ":{r}")?;
        }
        Ok(())
    }
}

#[cfg(all(feature = "link", target_os = "linux"))]
mod ffi {
    #![allow(non_camel_case_types)]
    use libc::{c_char, c_int, c_uint};

    pub type security_class_t = u16;
    pub type access_vector_t = u32;

    /// `struct av_decision` (`<selinux/selinux.h>`).
    #[repr(C)]
    #[derive(Default)]
    pub struct av_decision {
        pub allowed: access_vector_t,
        pub decided: access_vector_t,
        pub auditallow: access_vector_t,
        pub auditdeny: access_vector_t,
        pub seqno: c_uint,
        pub flags: c_uint,
    }

    #[link(name = "selinux")]
    unsafe extern "C" {
        pub fn is_selinux_enabled() -> c_int;
        pub fn security_getenforce() -> c_int;
        pub fn getcon_raw(con: *mut *mut c_char) -> c_int;
        pub fn fgetfilecon_raw(fd: c_int, con: *mut *mut c_char) -> c_int;
        pub fn lgetfilecon_raw(path: *const c_char, con: *mut *mut c_char) -> c_int;
        pub fn freecon(con: *mut c_char);
        pub fn getseuserbyname(
            linuxuser: *const c_char,
            seuser: *mut *mut c_char,
            level: *mut *mut c_char,
        ) -> c_int;
        pub fn get_default_context_with_level(
            user: *const c_char,
            level: *const c_char,
            fromcon: *const c_char,
            newcon: *mut *mut c_char,
        ) -> c_int;
        pub fn get_default_context_with_rolelevel(
            user: *const c_char,
            role: *const c_char,
            level: *const c_char,
            fromcon: *const c_char,
            newcon: *mut *mut c_char,
        ) -> c_int;
        pub fn selinux_trans_to_raw_context(trans: *const c_char, raw: *mut *mut c_char) -> c_int;
        pub fn string_to_security_class(name: *const c_char) -> security_class_t;
        pub fn string_to_av_perm(tclass: security_class_t, name: *const c_char) -> access_vector_t;
        pub fn security_compute_av_raw(
            scon: *const c_char,
            tcon: *const c_char,
            tclass: security_class_t,
            requested: access_vector_t,
            avd: *mut av_decision,
        ) -> c_int;
    }
}

#[cfg(all(feature = "link", target_os = "linux"))]
mod imp {
    use super::{Error, ffi};
    use libc::c_char;
    use std::ffi::{CStr, CString};
    use std::os::fd::{AsRawFd, BorrowedFd};
    use std::sync::Mutex;

    static LOCK: Mutex<()> = Mutex::new(());

    fn locked<T>(f: impl FnOnce() -> T) -> T {
        let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        f()
    }

    fn cstring(call: &'static str, s: &str) -> Result<CString, Error> {
        CString::new(s).map_err(|_| Error {
            call,
            message: format!("{s:?} contains a NUL byte"),
        })
    }

    fn os_error(call: &'static str) -> Error {
        let e = std::io::Error::last_os_error().to_string();
        // "Invalid argument (os error 22)" -> "Invalid argument"
        let message = e.split(" (os error ").next().unwrap_or(&e).to_string();
        Error { call, message }
    }

    /// Takes a context libselinux allocated: copies it and `freecon`s it.
    ///
    /// # Safety
    /// `p` is null or a NUL-terminated string from a libselinux call that hands ownership to
    /// the caller (to be released with `freecon`), not used afterwards.
    unsafe fn take_con(p: *mut c_char) -> Option<String> {
        if p.is_null() {
            return None;
        }
        // SAFETY: non-null and NUL-terminated per the contract.
        let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
        // SAFETY: owned by us, released exactly once.
        unsafe { ffi::freecon(p) };
        Some(s)
    }

    /// Takes a string libselinux allocated with malloc (getseuserbyname's): copies, frees.
    ///
    /// # Safety
    /// As [`take_con`], but released with `free`.
    unsafe fn take_malloced(p: *mut c_char) -> Option<String> {
        if p.is_null() {
            return None;
        }
        // SAFETY: non-null and NUL-terminated per the contract.
        let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
        // SAFETY: malloc'd by libselinux and owned by us, freed exactly once.
        unsafe { libc::free(p.cast()) };
        Some(s)
    }

    pub fn enabled() -> bool {
        // SAFETY: no arguments; reads /sys/fs/selinux state.
        locked(|| unsafe { ffi::is_selinux_enabled() } > 0)
    }

    pub fn enforcing() -> bool {
        // SAFETY: no arguments; reads /sys/fs/selinux/enforce.
        locked(|| unsafe { ffi::security_getenforce() } > 0)
    }

    pub fn current_context() -> Result<String, Error> {
        locked(|| {
            let mut p = std::ptr::null_mut();
            // SAFETY: `p` is a valid out pointer; on success it holds a context we own.
            if unsafe { ffi::getcon_raw(&mut p) } < 0 {
                return Err(os_error("getcon"));
            }
            // SAFETY: from getcon_raw, ours to freecon.
            unsafe { take_con(p) }.ok_or_else(|| os_error("getcon"))
        })
    }

    pub fn fd_context(fd: BorrowedFd<'_>) -> Result<String, Error> {
        locked(|| {
            let mut p = std::ptr::null_mut();
            // SAFETY: `fd` is open for the duration of the call (borrowed); `p` is a valid out
            // pointer that on success holds a context we own.
            if unsafe { ffi::fgetfilecon_raw(fd.as_raw_fd(), &mut p) } < 0 {
                return Err(os_error("fgetfilecon"));
            }
            // SAFETY: from fgetfilecon_raw, ours to freecon.
            unsafe { take_con(p) }.ok_or_else(|| os_error("fgetfilecon"))
        })
    }

    pub fn path_context(path: &std::path::Path) -> Result<String, Error> {
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error {
            call: "lgetfilecon",
            message: "path contains a NUL byte".into(),
        })?;
        locked(|| {
            let mut p = std::ptr::null_mut();
            // SAFETY: `c` is a valid C string for the call; `p` a valid out pointer.
            if unsafe { ffi::lgetfilecon_raw(c.as_ptr(), &mut p) } < 0 {
                return Err(os_error("lgetfilecon"));
            }
            // SAFETY: from lgetfilecon_raw, ours to freecon.
            unsafe { take_con(p) }.ok_or_else(|| os_error("lgetfilecon"))
        })
    }

    pub fn seuser_by_name(name: &str) -> Result<(String, Option<String>), Error> {
        let n = cstring("getseuserbyname", name)?;
        locked(|| {
            let (mut u, mut l) = (std::ptr::null_mut(), std::ptr::null_mut());
            // SAFETY: `n` is a valid C string; `u` and `l` are valid out pointers that on
            // success hold malloc'd strings we own (the level may stay null).
            let rc = unsafe { ffi::getseuserbyname(n.as_ptr(), &mut u, &mut l) };
            // SAFETY: both are null or ours to free, and are not used afterwards.
            let (u, l) = unsafe { (take_malloced(u), take_malloced(l)) };
            if rc < 0 {
                return Err(os_error("getseuserbyname"));
            }
            let u = u.ok_or_else(|| Error {
                call: "getseuserbyname",
                message: "no SELinux user".into(),
            })?;
            Ok((u, l))
        })
    }

    /// Converts a context from libselinux's default (translated) form to the raw form the
    /// kernel takes, as cronie does; without a translation daemon both are the same.
    ///
    /// # Safety
    /// `p` as for [`take_con`]; called with the lock held.
    unsafe fn to_raw(call: &'static str, p: *mut c_char) -> Result<String, Error> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: `p` is a live context string; `raw` a valid out pointer.
        let ok = unsafe { ffi::selinux_trans_to_raw_context(p, &mut raw) } == 0;
        // SAFETY: `p` is ours; released here exactly once, after its last use above.
        let trans = unsafe { take_con(p) };
        if ok {
            // SAFETY: from selinux_trans_to_raw_context, ours to freecon.
            if let Some(r) = unsafe { take_con(raw) } {
                return Ok(r);
            }
        }
        trans.ok_or_else(|| os_error(call))
    }

    pub fn default_context(seuser: &str, level: Option<&str>) -> Result<String, Error> {
        const CALL: &str = "get_default_context_with_level";
        let u = cstring(CALL, seuser)?;
        let l = level.map(|l| cstring(CALL, l)).transpose()?;
        locked(|| {
            let mut p = std::ptr::null_mut();
            // SAFETY: valid C strings or null (level: none; fromcon: this process's context);
            // `p` a valid out pointer that on success holds a context we own.
            let rc = unsafe {
                ffi::get_default_context_with_level(
                    u.as_ptr(),
                    l.as_ref().map_or(std::ptr::null(), |l| l.as_ptr()),
                    std::ptr::null(),
                    &mut p,
                )
            };
            if rc < 0 || p.is_null() {
                return Err(os_error(CALL));
            }
            // SAFETY: from the call above, ours; the lock is held.
            unsafe { to_raw(CALL, p) }
        })
    }

    pub fn default_context_for_role(
        user: &str,
        role: &str,
        level: Option<&str>,
    ) -> Result<String, Error> {
        const CALL: &str = "get_default_context_with_rolelevel";
        let (u, r) = (cstring(CALL, user)?, cstring(CALL, role)?);
        let l = level.map(|l| cstring(CALL, l)).transpose()?;
        locked(|| {
            let mut p = std::ptr::null_mut();
            // SAFETY: as in default_context.
            let rc = unsafe {
                ffi::get_default_context_with_rolelevel(
                    u.as_ptr(),
                    r.as_ptr(),
                    l.as_ref().map_or(std::ptr::null(), |l| l.as_ptr()),
                    std::ptr::null(),
                    &mut p,
                )
            };
            if rc < 0 || p.is_null() {
                return Err(os_error(CALL));
            }
            // SAFETY: from the call above, ours; the lock is held.
            unsafe { to_raw(CALL, p) }
        })
    }

    pub fn allowed(scon: &str, tcon: &str, class: &str, perm: &str) -> Result<bool, Error> {
        const CALL: &str = "security_compute_av";
        let (s, t) = (cstring(CALL, scon)?, cstring(CALL, tcon)?);
        let (c, p) = (cstring(CALL, class)?, cstring(CALL, perm)?);
        locked(|| {
            // SAFETY: valid C string; returns 0 for a class the policy does not define.
            let tclass = unsafe { ffi::string_to_security_class(c.as_ptr()) };
            if tclass == 0 {
                return Err(Error {
                    call: "string_to_security_class",
                    message: format!("the policy has no class {class:?}"),
                });
            }
            // SAFETY: valid class and C string; returns 0 for an unknown permission.
            let bit = unsafe { ffi::string_to_av_perm(tclass, p.as_ptr()) };
            if bit == 0 {
                return Err(Error {
                    call: "string_to_av_perm",
                    message: format!("class {class:?} has no permission {perm:?}"),
                });
            }
            let mut avd = ffi::av_decision::default();
            // SAFETY: valid C strings, and `avd` a live, correctly laid out av_decision.
            let rc = unsafe {
                ffi::security_compute_av_raw(s.as_ptr(), t.as_ptr(), tclass, bit, &mut avd)
            };
            if rc < 0 {
                return Err(os_error(CALL));
            }
            Ok(avd.allowed & bit == bit)
        })
    }
}

#[cfg(not(all(feature = "link", target_os = "linux")))]
mod imp {
    use super::Error;
    use std::os::fd::BorrowedFd;

    fn unavailable(call: &'static str) -> Error {
        Error {
            call,
            message: "this build of tick has no SELinux support (Linux, feature `selinux`)".into(),
        }
    }

    pub fn enabled() -> bool {
        false
    }
    pub fn enforcing() -> bool {
        false
    }
    pub fn current_context() -> Result<String, Error> {
        Err(unavailable("getcon"))
    }
    pub fn fd_context(_fd: BorrowedFd<'_>) -> Result<String, Error> {
        Err(unavailable("fgetfilecon"))
    }
    pub fn path_context(_path: &std::path::Path) -> Result<String, Error> {
        Err(unavailable("lgetfilecon"))
    }
    pub fn seuser_by_name(_name: &str) -> Result<(String, Option<String>), Error> {
        Err(unavailable("getseuserbyname"))
    }
    pub fn default_context(_seuser: &str, _level: Option<&str>) -> Result<String, Error> {
        Err(unavailable("get_default_context_with_level"))
    }
    pub fn default_context_for_role(
        _user: &str,
        _role: &str,
        _level: Option<&str>,
    ) -> Result<String, Error> {
        Err(unavailable("get_default_context_with_rolelevel"))
    }
    pub fn allowed(_scon: &str, _tcon: &str, _class: &str, _perm: &str) -> Result<bool, Error> {
        Err(unavailable("security_compute_av"))
    }
}

/// Whether SELinux is enabled on this host (`is_selinux_enabled`); always false in a stub
/// build.
pub fn enabled() -> bool {
    imp::enabled()
}

/// Whether SELinux enforces (`security_getenforce`); false when permissive or disabled.
pub fn enforcing() -> bool {
    imp::enforcing()
}

/// This process's context (`getcon_raw`).
pub fn current_context() -> Result<String, Error> {
    imp::current_context()
}

/// The context of an open file (`fgetfilecon_raw`).
pub fn fd_context(fd: std::os::fd::BorrowedFd<'_>) -> Result<String, Error> {
    imp::fd_context(fd)
}

/// The context of a path, not following a final symlink (`lgetfilecon_raw`).
pub fn path_context(path: &std::path::Path) -> Result<String, Error> {
    imp::path_context(path)
}

/// A Linux user's SELinux user and level (`getseuserbyname`: `semanage login` mappings, else
/// `__default__`).
pub fn seuser_by_name(name: &str) -> Result<(String, Option<String>), Error> {
    imp::seuser_by_name(name)
}

/// The default context of SELinux user `seuser` at `level` reached from this process's
/// context (`get_default_context_with_level`), in raw form.
pub fn default_context(seuser: &str, level: Option<&str>) -> Result<String, Error> {
    imp::default_context(seuser, level)
}

/// The default context for `user` in `role` from this process's context
/// (`get_default_context_with_rolelevel`), in raw form.
pub fn default_context_for_role(
    user: &str,
    role: &str,
    level: Option<&str>,
) -> Result<String, Error> {
    imp::default_context_for_role(user, role, level)
}

/// Whether the policy grants `scon` the permission `perm` of class `class` on `tcon`
/// (`security_compute_av_raw`, whatever the enforcing mode).
pub fn allowed(scon: &str, tcon: &str, class: &str, perm: &str) -> Result<bool, Error> {
    imp::allowed(scon, tcon, class, perm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts_split_into_four_parts() {
        let c = Context::parse("user_u:user_r:cronjob_t:s0-s0:c0.c1023").unwrap();
        assert_eq!(
            (c.user, c.role, c.kind, c.range),
            ("user_u", "user_r", "cronjob_t", Some("s0-s0:c0.c1023"))
        );
        assert_eq!(c.to_string(), "user_u:user_r:cronjob_t:s0-s0:c0.c1023");
        assert_eq!(c.with_range("s0"), "user_u:user_r:cronjob_t:s0");
        let c = Context::parse("system_u:system_r:crond_t").unwrap();
        assert_eq!(c.range, None);
        assert_eq!(c.with_range("s0"), "system_u:system_r:crond_t:s0");
        for bad in ["", "a", "a:b", "a:b:", ":b:c", "a::c", "a:b:c:"] {
            assert_eq!(Context::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn errors_name_the_call() {
        let e = Error {
            call: "getseuserbyname",
            message: "No such file or directory".into(),
        };
        assert_eq!(e.to_string(), "getseuserbyname: No such file or directory");
    }

    #[cfg(not(all(feature = "link", target_os = "linux")))]
    #[test]
    fn the_stub_is_disabled() {
        const { assert!(!AVAILABLE) };
        assert!(!enabled());
        assert!(!enforcing());
        assert!(seuser_by_name("root").is_err());
        assert!(allowed("a:b:c", "a:b:c", "file", "entrypoint").is_err());
    }

    /// On any Linux host built with `link`: with SELinux off these fail cleanly, with it on
    /// this process has a context.
    #[cfg(all(feature = "link", target_os = "linux"))]
    #[test]
    fn the_linked_calls_answer() {
        if enabled() {
            let c = current_context().unwrap();
            assert!(Context::parse(&c).is_some(), "{c}");
            let f = path_context(std::path::Path::new("/etc/passwd")).unwrap();
            assert!(f.contains("passwd_file_t"), "{f}");
            assert_eq!(allowed(&c, &f, "file", "read"), Ok(true));
            assert!(allowed(&c, &f, "file", "no_such_perm").is_err());
        } else {
            assert!(!enforcing());
        }
    }
}
