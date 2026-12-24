//! Minimal PAM bindings for running a cron job: the calls cron makes, nothing else.
//!
//! cron (cronie, Debian's cron) runs every job through PAM: `pam_start(service, user)`,
//! `pam_acct_mgmt` (refuse expired accounts, `pam_access`, `pam_time` ...),
//! `pam_setcred(PAM_ESTABLISH_CRED)`, `pam_open_session` (`pam_limits`, `pam_loginuid`,
//! `pam_env` ...), then adds `pam_getenvlist` to the job's environment, and after the job
//! `pam_setcred(PAM_DELETE_CRED)`, `pam_close_session` and `pam_end`. [`Session`] does exactly
//! that, with `PAM_SILENT` and no conversation function (as cronie: cron cannot answer prompts,
//! so a stack that needs one fails).
//!
//! Session modules act on the *calling process* (`pam_limits` sets its rlimits,
//! `pam_loginuid` writes its `/proc/self/loginuid`), so the caller must be a process that then
//! forks the job, never a long-lived daemon.
//!
//! Hand-written FFI rather than `pam-sys`/`pam-client`: `pam-sys` 1.0 is an alpha that runs
//! bindgen (libclang) at build time and `pam-client` (unmaintained since 2022) sits on top of
//! it; the dozen declarations below are the stable Linux-PAM ABI (`<security/pam_appl.h>`).
//! It links libpam directly (no dlopen). Linux-PAM only: OpenPAM's constants differ, so other
//! systems get the stub. Without the `link` feature the crate is that stub too, so the
//! workspace builds without the PAM development files.
//!
//! All `unsafe` in Tick's PAM support lives in this crate.
#![deny(unsafe_op_in_unsafe_fn)]

use std::fmt;

/// A PAM failure: the step that failed, its return code and `pam_strerror`'s text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub step: &'static str,
    pub code: i32,
    pub message: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.step, self.message)
    }
}

impl std::error::Error for Error {}

/// Whether this build can use PAM.
pub const AVAILABLE: bool = cfg!(all(feature = "link", target_os = "linux"));

/// Splits `pam_getenvlist`'s `NAME=value` strings (entries without `=` are dropped).
pub fn split_env<I: IntoIterator<Item = String>>(list: I) -> Vec<(String, String)> {
    list.into_iter()
        .filter_map(|e| {
            let (k, v) = e.split_once('=')?;
            (!k.is_empty()).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

#[cfg(all(feature = "link", target_os = "linux"))]
mod ffi {
    #![allow(non_camel_case_types)]
    use libc::{c_char, c_int, c_void};

    /// `pam_handle_t`, opaque.
    #[repr(C)]
    pub struct pam_handle_t {
        _private: [u8; 0],
    }

    /// `struct pam_conv`. A null `conv` means "no conversation", as cronie passes it.
    #[repr(C)]
    pub struct pam_conv {
        pub conv: Option<
            unsafe extern "C" fn(c_int, *mut *const c_void, *mut *mut c_void, *mut c_void) -> c_int,
        >,
        pub appdata_ptr: *mut c_void,
    }

    pub const PAM_SUCCESS: c_int = 0;
    pub const PAM_SILENT: c_int = 0x8000;
    pub const PAM_ESTABLISH_CRED: c_int = 0x0002;
    pub const PAM_DELETE_CRED: c_int = 0x0004;
    pub const PAM_REINITIALIZE_CRED: c_int = 0x0008;
    pub const PAM_TTY: c_int = 3;

    #[link(name = "pam")]
    unsafe extern "C" {
        pub fn pam_start(
            service: *const c_char,
            user: *const c_char,
            conv: *const pam_conv,
            pamh: *mut *mut pam_handle_t,
        ) -> c_int;
        pub fn pam_end(pamh: *mut pam_handle_t, status: c_int) -> c_int;
        pub fn pam_set_item(pamh: *mut pam_handle_t, item: c_int, value: *const c_void) -> c_int;
        pub fn pam_acct_mgmt(pamh: *mut pam_handle_t, flags: c_int) -> c_int;
        pub fn pam_setcred(pamh: *mut pam_handle_t, flags: c_int) -> c_int;
        pub fn pam_open_session(pamh: *mut pam_handle_t, flags: c_int) -> c_int;
        pub fn pam_close_session(pamh: *mut pam_handle_t, flags: c_int) -> c_int;
        pub fn pam_getenvlist(pamh: *mut pam_handle_t) -> *mut *mut c_char;
        pub fn pam_strerror(pamh: *mut pam_handle_t, code: c_int) -> *const c_char;
    }
}

#[cfg(all(feature = "link", target_os = "linux"))]
mod imp {
    use super::{Error, ffi};
    use std::ffi::{CStr, CString};

    /// One PAM transaction for one user, from `pam_start` to `pam_end` (on drop).
    pub struct Session {
        h: *mut ffi::pam_handle_t,
        /// pam_start keeps a pointer to the conversation in some implementations: it lives as
        /// long as the handle, at a stable address.
        _conv: Box<ffi::pam_conv>,
        last: libc::c_int,
        creds: bool,
        open: bool,
    }

    fn cstring(step: &'static str, s: &str) -> Result<CString, Error> {
        CString::new(s).map_err(|_| Error {
            step,
            code: -1,
            message: format!("{s:?} contains a NUL byte"),
        })
    }

    impl Session {
        /// `pam_start(service, user)` and `PAM_TTY` = `tty` (cronie sets "cron", which
        /// `pam_access` and `pam_time` rules can match).
        pub fn start(service: &str, user: &str, tty: &str) -> Result<Session, Error> {
            let (svc, usr, tty) = (
                cstring("pam_start", service)?,
                cstring("pam_start", user)?,
                cstring("pam_set_item", tty)?,
            );
            let conv = Box::new(ffi::pam_conv {
                conv: None,
                appdata_ptr: std::ptr::null_mut(),
            });
            let mut h = std::ptr::null_mut();
            // SAFETY: the strings are valid NUL-terminated C strings for the call (Linux-PAM
            // copies them), `conv` points to a live, correctly laid out pam_conv that outlives
            // the handle (it is moved into the Session), and `h` is a valid out pointer.
            let rc = unsafe { ffi::pam_start(svc.as_ptr(), usr.as_ptr(), &*conv, &mut h) };
            if rc != ffi::PAM_SUCCESS || h.is_null() {
                return Err(Error {
                    step: "pam_start",
                    code: rc,
                    // No handle: pam_strerror accepts a null one in Linux-PAM.
                    message: strerror(std::ptr::null_mut(), rc),
                });
            }
            let mut s = Session {
                h,
                _conv: conv,
                last: rc,
                creds: false,
                open: false,
            };
            // SAFETY: `s.h` is the live handle from pam_start; PAM copies the item string.
            let rc = unsafe { ffi::pam_set_item(s.h, ffi::PAM_TTY, tty.as_ptr().cast()) };
            s.check("pam_set_item", rc)?;
            Ok(s)
        }

        fn check(&mut self, step: &'static str, rc: libc::c_int) -> Result<(), Error> {
            self.last = rc;
            if rc == ffi::PAM_SUCCESS {
                return Ok(());
            }
            Err(Error {
                step,
                code: rc,
                message: strerror(self.h, rc),
            })
        }

        /// `pam_acct_mgmt(PAM_SILENT)`: may this account be used now?
        pub fn acct_mgmt(&mut self) -> Result<(), Error> {
            // SAFETY: live handle.
            let rc = unsafe { ffi::pam_acct_mgmt(self.h, ffi::PAM_SILENT) };
            self.check("pam_acct_mgmt", rc)
        }

        /// `pam_setcred(PAM_ESTABLISH_CRED | PAM_SILENT)`.
        pub fn establish_cred(&mut self) -> Result<(), Error> {
            // SAFETY: live handle.
            let rc = unsafe { ffi::pam_setcred(self.h, ffi::PAM_ESTABLISH_CRED | ffi::PAM_SILENT) };
            self.check("pam_setcred", rc)?;
            self.creds = true;
            Ok(())
        }

        /// `pam_setcred(PAM_REINITIALIZE_CRED | PAM_SILENT)`: after the process's groups were
        /// set (`initgroups`), lets modules such as `pam_group` add theirs again (cronie).
        pub fn reinitialize_cred(&mut self) -> Result<(), Error> {
            // SAFETY: live handle.
            let rc =
                unsafe { ffi::pam_setcred(self.h, ffi::PAM_REINITIALIZE_CRED | ffi::PAM_SILENT) };
            self.check("pam_setcred", rc)
        }

        /// `pam_open_session(PAM_SILENT)`.
        pub fn open_session(&mut self) -> Result<(), Error> {
            // SAFETY: live handle.
            let rc = unsafe { ffi::pam_open_session(self.h, ffi::PAM_SILENT) };
            self.check("pam_open_session", rc)?;
            self.open = true;
            Ok(())
        }

        /// The PAM environment (`pam_getenvlist`), as `NAME=value` strings.
        pub fn env_list(&self) -> Vec<String> {
            // SAFETY: live handle. The result is a malloc'd, NULL-terminated array of
            // malloc'd C strings that the caller owns: each is copied, then freed, then the
            // array is freed, exactly once.
            unsafe {
                let list = ffi::pam_getenvlist(self.h);
                if list.is_null() {
                    return Vec::new();
                }
                let mut out = Vec::new();
                let mut i = 0;
                loop {
                    let p = *list.add(i);
                    if p.is_null() {
                        break;
                    }
                    out.push(CStr::from_ptr(p).to_string_lossy().into_owned());
                    libc::free(p.cast());
                    i += 1;
                }
                libc::free(list.cast());
                out
            }
        }

        /// Deletes the credentials and closes the session (whichever were established), then
        /// ends the transaction. Returns the first failure; every step is attempted.
        pub fn close(mut self) -> Result<(), Error> {
            self.finish()
        }

        fn finish(&mut self) -> Result<(), Error> {
            let mut first = Ok(());
            if self.creds {
                self.creds = false;
                // SAFETY: live handle.
                let rc =
                    unsafe { ffi::pam_setcred(self.h, ffi::PAM_DELETE_CRED | ffi::PAM_SILENT) };
                first = first.and(self.check("pam_setcred", rc));
            }
            if self.open {
                self.open = false;
                // SAFETY: live handle.
                let rc = unsafe { ffi::pam_close_session(self.h, ffi::PAM_SILENT) };
                first = first.and(self.check("pam_close_session", rc));
            }
            if !self.h.is_null() {
                // SAFETY: live handle, ended exactly once; it is nulled right after.
                unsafe { ffi::pam_end(self.h, self.last) };
                self.h = std::ptr::null_mut();
            }
            first
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            let _ = self.finish();
        }
    }

    fn strerror(h: *mut ffi::pam_handle_t, rc: libc::c_int) -> String {
        // SAFETY: Linux-PAM's pam_strerror ignores the handle and returns a pointer to a
        // static (possibly translated) string, or null.
        let p = unsafe { ffi::pam_strerror(h, rc) };
        if p.is_null() {
            return format!("PAM error {rc}");
        }
        // SAFETY: non-null, NUL-terminated, static.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

#[cfg(not(all(feature = "link", target_os = "linux")))]
mod imp {
    use super::Error;

    fn unavailable() -> Error {
        Error {
            step: "pam_start",
            code: -1,
            message: "this build of Tick has no PAM support (Linux, feature `pam`)".to_string(),
        }
    }

    /// Stub: PAM is not linked into this build; [`Session::start`] always fails.
    pub struct Session(());

    impl Session {
        pub fn start(_service: &str, _user: &str, _tty: &str) -> Result<Session, Error> {
            Err(unavailable())
        }
        pub fn acct_mgmt(&mut self) -> Result<(), Error> {
            Err(unavailable())
        }
        pub fn establish_cred(&mut self) -> Result<(), Error> {
            Err(unavailable())
        }
        pub fn open_session(&mut self) -> Result<(), Error> {
            Err(unavailable())
        }
        pub fn reinitialize_cred(&mut self) -> Result<(), Error> {
            Err(unavailable())
        }
        pub fn env_list(&self) -> Vec<String> {
            Vec::new()
        }
        pub fn close(self) -> Result<(), Error> {
            Ok(())
        }
    }
}

pub use imp::Session;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_lists_split_at_the_first_equals() {
        let v = split_env([
            "A=1".into(),
            "B=x=y".into(),
            "junk".into(),
            "=v".into(),
            "C=".into(),
        ]);
        assert_eq!(
            v,
            [
                ("A".into(), "1".into()),
                ("B".into(), "x=y".into()),
                ("C".into(), "".into())
            ]
        );
    }

    #[test]
    fn errors_name_the_step() {
        let e = Error {
            step: "pam_acct_mgmt",
            code: 13,
            message: "User account has expired".into(),
        };
        assert_eq!(e.to_string(), "pam_acct_mgmt: User account has expired");
    }

    #[cfg(not(all(feature = "link", target_os = "linux")))]
    #[test]
    fn the_stub_refuses() {
        const { assert!(!AVAILABLE) };
        assert!(Session::start("cron", "root", "cron").is_err());
    }

    /// Needs libpam and a PAM config: the "other" service of a stock Debian image permits root.
    #[cfg(all(feature = "link", target_os = "linux"))]
    #[test]
    fn a_transaction_for_an_unknown_user_fails_cleanly() {
        let mut s = Session::start("tick-pam-test-no-such-service", "no-such-user-xyz", "cron")
            .expect("pam_start");
        assert!(s.acct_mgmt().is_err());
        assert!(s.close().is_ok());
    }
}
