//! SELinux job contexts, computed as cronie computes them (feature `selinux`, Linux).
//!
//! When SELinux is enabled and `tick run` runs as root, every job that comes from a crontab
//! file gets the context cronie (`security.c`) would give it:
//!
//! - a **user crontab** (`/var/spool/cron/USER`, `--crontab FILE`): the owner's SELinux user
//!   and level (`getseuserbyname`: `semanage login` mappings, else `__default__`), and that
//!   user's default context reached from the agent's own context
//!   (`get_default_context_with_level`): `unconfined_u:unconfined_r:unconfined_t:s0-s0:c0.c1023`
//!   for root and unconfined users, `user_u:user_r:user_t:s0` for a user mapped to `user_u`
//!   (from crond_t, as listed in `/etc/selinux/targeted/contexts/users/`);
//! - a **system crontab** (`/etc/crontab`, `/etc/cron.d/*`), whatever its user column: the
//!   default context for the agent's own SELinux user and role
//!   (`get_default_context_with_rolelevel`), e.g. `system_u:system_r:system_cronjob_t:s0` from
//!   crond_t;
//! - the crontab file's context, read when it was loaded, must be an `entrypoint` (class
//!   `file`) of that context, as if the crontab were the job's executable: a user crontab is
//!   `user_cron_spool_t`, a system one `system_cron_spool_t`. A file relabeled to anything
//!   else is refused;
//! - `MLS_LEVEL` in the crontab's environment replaces the context's range, if the user's
//!   range `contains` it (class `context`).
//!
//! The job's `execve` then transitions to that context (written to `/proc/self/attr/exec` in
//! the forked child, see `privdrop::set_exec_context`).
//!
//! Enforcing, any failure refuses the run with a reason that says why. Permissive, the run
//! goes ahead and the failure is logged, again as cronie does: a context that could not be
//! computed or was not authorized is not set (the job keeps the agent's default transition);
//! an unreadable file context or an unauthorized `MLS_LEVEL` still sets the context.
use tick_assert::go;

/// The crontab file a job comes from, as far as SELinux cares. Shared by its jobs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Origin {
    pub path: String,
    /// `/etc/crontab` or `/etc/cron.d`: the job context is the system one, not the user's.
    pub system: bool,
    /// The file's context, read from the descriptor the crontab was loaded from. `None`: not
    /// read (SELinux disabled, not root, or a build without SELinux); `Err`: reading it failed.
    pub file_context: Option<Result<String, String>>,
}

/// The answers libselinux gives (a trait so that the decisions can be tested anywhere).
pub trait Policy {
    fn enabled(&self) -> bool;
    fn enforcing(&self) -> bool;
    /// This process's context.
    fn current(&self) -> Result<String, String>;
    /// `getseuserbyname`: SELinux user and level.
    fn seuser(&self, name: &str) -> Result<(String, Option<String>), String>;
    /// `get_default_context_with_level` from this process's context.
    fn default_context(&self, seuser: &str, level: Option<&str>) -> Result<String, String>;
    /// `get_default_context_with_rolelevel` from this process's context.
    fn default_context_for_role(&self, user: &str, role: &str) -> Result<String, String>;
    /// `security_compute_av`: is `perm` of `class` granted to `scon` on `tcon`?
    fn allowed(&self, scon: &str, tcon: &str, class: &str, perm: &str) -> Result<bool, String>;
}

/// What a run gets.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decision {
    /// The context to exec the job in; `None`: no transition is asked for.
    pub context: Option<String>,
    /// SELinux enforced when this was decided: failing to set the context fails the job.
    pub enforcing: bool,
    /// What a permissive host let through, to log.
    pub warnings: Vec<String>,
}

/// cronie's `get_security_context`, `cron_get_job_range` and `cron_change_selinux_range` for
/// one run: the context for a job from `origin` run as `user` (the crontab's owner; unused for
/// a system crontab), with the crontab's `MLS_LEVEL`. `Err` is a refusal (enforcing only,
/// except for a malformed context, which cronie refuses in either mode).
pub fn decide(
    p: &dyn Policy,
    origin: &Origin,
    user: &str,
    mls_level: Option<&str>,
) -> Result<Decision, String> {
    let mut d = Decision::default();
    if !p.enabled() {
        return Ok(d);
    }
    d.enforcing = p.enforcing();
    let path = go::quote(&origin.path);
    // Enforcing: refuses. Permissive: notes it and goes on.
    let fail = |d: &mut Decision, why: String| -> Result<(), String> {
        let why = format!("selinux: {why}");
        if d.enforcing {
            return Err(why);
        }
        d.warnings
            .push(format!("{why} (SELinux is permissive: running it anyway)"));
        Ok(())
    };
    let scontext = if origin.system {
        p.current()
            .and_then(|c| {
                let x = tick_selinux::Context::parse(&c)
                    .ok_or_else(|| format!("malformed context {c:?}"))?;
                p.default_context_for_role(x.user, x.role)
                    .map_err(|e| format!("{e} (user {}, role {})", x.user, x.role))
            })
            .map_err(|e| format!("no context for system crontab {path}: {e}"))
    } else {
        let q = go::quote(user);
        match p.seuser(user) {
            Err(e) => {
                fail(&mut d, format!("no SELinux user for {q}: {e}"))?;
                return Ok(d);
            }
            Ok((seuser, level)) => p.default_context(&seuser, level.as_deref()).map_err(|e| {
                let l = level
                    .as_deref()
                    .map(|l| format!(", level {l}"))
                    .unwrap_or_default();
                format!("no context for {q} (SELinux user {seuser}{l}): {e}")
            }),
        }
    };
    let scontext = match scontext {
        Ok(c) => c,
        Err(e) => {
            fail(&mut d, e)?;
            return Ok(d);
        }
    };
    match &origin.file_context {
        None => fail(
            &mut d,
            format!("the context of crontab {path} was not read"),
        )?,
        Some(Err(e)) => fail(&mut d, format!("crontab {path}: {e}"))?,
        Some(Ok(fc)) => {
            if p.allowed(&scontext, fc, "file", "entrypoint") != Ok(true) {
                fail(
                    &mut d,
                    format!(
                        "context {scontext} may not run crontab {path}: its file context {fc} \
                         is not an entrypoint for it"
                    ),
                )?;
                return Ok(d);
            }
        }
    }
    let mut ucontext = scontext.clone();
    if let Some(level) = mls_level {
        let c = tick_selinux::Context::parse(&scontext)
            .ok_or_else(|| format!("selinux: MLS_LEVEL={level}: malformed context {scontext:?}"))?;
        ucontext = c.with_range(level);
        if ucontext != scontext
            && p.allowed(&scontext, &ucontext, "context", "contains") != Ok(true)
        {
            fail(
                &mut d,
                format!("MLS_LEVEL={level}: {ucontext} is outside the range of {scontext}"),
            )?;
        }
    }
    d.context = Some(ucontext);
    Ok(d)
}

/// libselinux itself.
#[cfg(all(feature = "selinux", target_os = "linux"))]
pub struct System;

#[cfg(all(feature = "selinux", target_os = "linux"))]
impl Policy for System {
    fn enabled(&self) -> bool {
        tick_selinux::enabled()
    }
    fn enforcing(&self) -> bool {
        tick_selinux::enforcing()
    }
    fn current(&self) -> Result<String, String> {
        tick_selinux::current_context().map_err(|e| e.to_string())
    }
    fn seuser(&self, name: &str) -> Result<(String, Option<String>), String> {
        tick_selinux::seuser_by_name(name).map_err(|e| e.to_string())
    }
    fn default_context(&self, seuser: &str, level: Option<&str>) -> Result<String, String> {
        tick_selinux::default_context(seuser, level).map_err(|e| e.to_string())
    }
    fn default_context_for_role(&self, user: &str, role: &str) -> Result<String, String> {
        tick_selinux::default_context_for_role(user, role, None).map_err(|e| e.to_string())
    }
    fn allowed(&self, scon: &str, tcon: &str, class: &str, perm: &str) -> Result<bool, String> {
        tick_selinux::allowed(scon, tcon, class, perm).map_err(|e| e.to_string())
    }
}

/// Whether this build supports SELinux and the host has it enabled.
pub fn enabled() -> bool {
    #[cfg(all(feature = "selinux", target_os = "linux"))]
    {
        tick_selinux::enabled()
    }
    #[cfg(not(all(feature = "selinux", target_os = "linux")))]
    {
        false
    }
}

/// The context of a crontab file just opened for loading, when SELinux applies (see
/// [`Origin::file_context`]).
pub fn file_context(f: &std::fs::File) -> Option<Result<String, String>> {
    #[cfg(all(feature = "selinux", target_os = "linux"))]
    {
        use std::os::fd::AsFd;
        enabled().then(|| tick_selinux::fd_context(f.as_fd()).map_err(|e| e.to_string()))
    }
    #[cfg(not(all(feature = "selinux", target_os = "linux")))]
    {
        let _ = f;
        None
    }
}

/// The context of a crontab path (not following a final symlink), for noticing a relabel;
/// `None` when SELinux does not apply or it cannot be read.
pub fn path_context(p: &std::path::Path) -> Option<String> {
    #[cfg(all(feature = "selinux", target_os = "linux"))]
    {
        enabled()
            .then(|| tick_selinux::path_context(p).ok())
            .flatten()
    }
    #[cfg(not(all(feature = "selinux", target_os = "linux")))]
    {
        let _ = p;
        None
    }
}

/// What `tick run` logs when it starts, if SELinux applies (this build, an enabled host,
/// root): the agent's context, and a warning when that is not cronie's `crond_t`, from which
/// alone the policy defines the job contexts (`/etc/selinux/*/contexts/default_contexts`) and
/// allows the transitions: anywhere else jobs are refused while enforcing.
pub fn agent_note() -> Option<String> {
    #[cfg(all(feature = "selinux", target_os = "linux"))]
    if enabled() && crate::is_root() {
        let mode = if tick_selinux::enforcing() {
            "enforcing"
        } else {
            "permissive"
        };
        return Some(match tick_selinux::current_context() {
            Err(e) => format!("selinux: {mode}; the agent's own context is unknown ({e})"),
            Ok(c) if tick_selinux::Context::parse(&c).is_some_and(|x| x.kind == CROND_TYPE) => {
                format!("selinux: {mode}; jobs run in their cron contexts (agent {c})")
            }
            Ok(c) => format!(
                "selinux: {mode}, but the agent runs in {c}, not {CROND_TYPE}: the policy gives \
                 cron job contexts only from {CROND_TYPE}, so jobs will be refused while \
                 enforcing. Start it from a file labelled crond_exec_t (the RPM's tick.service \
                 runs /usr/lib/tick/tick-crond; see docs/install.md)"
            ),
        });
    }
    None
}

/// cronie's domain, the one the policy's cron job transitions start from.
pub const CROND_TYPE: &str = "crond_t";

/// The decision for one run of `s`: nothing unless SELinux applies (this build, an enabled
/// host, root, and a job from a crontab file).
pub fn for_job(s: &crate::Spec) -> Result<Decision, String> {
    #[cfg(all(feature = "selinux", target_os = "linux"))]
    if let Some(o) = &s.origin
        && crate::is_root()
    {
        let user = if s.user.is_empty() {
            crate::current_account().name
        } else {
            s.user.to_string()
        };
        let level = s
            .env
            .as_deref()
            .and_then(|e| e.get("MLS_LEVEL"))
            .filter(|l| !l.is_empty());
        return decide(&System, o, &user, level.map(String::as_str));
    }
    let _ = s;
    Ok(Decision::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A policy like RHEL 9's targeted one, seen from crond_t.
    struct Fake {
        enabled: bool,
        enforcing: bool,
        seusers: HashMap<&'static str, (&'static str, Option<&'static str>)>,
        /// (scon type, tcon type, perm) triples that are allowed.
        allow: Vec<(&'static str, &'static str, &'static str)>,
    }

    fn kind(c: &str) -> &str {
        tick_selinux::Context::parse(c).map_or("", |c| c.kind)
    }

    impl Fake {
        fn new(enforcing: bool) -> Fake {
            Fake {
                enabled: true,
                enforcing,
                seusers: HashMap::from([
                    ("root", ("unconfined_u", Some("s0-s0:c0.c1023"))),
                    ("alice", ("unconfined_u", Some("s0-s0:c0.c1023"))),
                    ("bob", ("user_u", Some("s0"))),
                ]),
                allow: vec![
                    ("unconfined_t", "user_cron_spool_t", "entrypoint"),
                    ("user_t", "user_cron_spool_t", "entrypoint"),
                    ("system_cronjob_t", "system_cron_spool_t", "entrypoint"),
                    ("unconfined_t", "unconfined_t", "contains"),
                ],
            }
        }
    }

    impl Policy for Fake {
        fn enabled(&self) -> bool {
            self.enabled
        }
        fn enforcing(&self) -> bool {
            self.enforcing
        }
        fn current(&self) -> Result<String, String> {
            Ok("system_u:system_r:crond_t:s0-s0:c0.c1023".into())
        }
        fn seuser(&self, name: &str) -> Result<(String, Option<String>), String> {
            self.seusers
                .get(name)
                .map(|(u, l)| (u.to_string(), l.map(str::to_string)))
                .ok_or_else(|| "getseuserbyname: No such file or directory".into())
        }
        fn default_context(&self, seuser: &str, level: Option<&str>) -> Result<String, String> {
            let l = level.unwrap_or("s0");
            match seuser {
                "unconfined_u" => Ok(format!("unconfined_u:unconfined_r:unconfined_t:{l}")),
                "user_u" => Ok(format!("user_u:user_r:user_t:{l}")),
                _ => Err("get_default_context_with_level: Invalid argument".into()),
            }
        }
        fn default_context_for_role(&self, user: &str, role: &str) -> Result<String, String> {
            assert_eq!((user, role), ("system_u", "system_r"));
            Ok("system_u:system_r:system_cronjob_t:s0".into())
        }
        fn allowed(&self, s: &str, t: &str, _class: &str, perm: &str) -> Result<bool, String> {
            Ok(self.allow.contains(&(kind(s), kind(t), perm)))
        }
    }

    fn user_tab(fc: &str) -> Origin {
        Origin {
            path: "/var/spool/cron/bob".into(),
            system: false,
            file_context: Some(Ok(format!("system_u:object_r:{fc}:s0"))),
        }
    }

    fn system_tab(fc: &str) -> Origin {
        Origin {
            path: "/etc/cron.d/job".into(),
            system: true,
            file_context: Some(Ok(format!("system_u:object_r:{fc}:s0"))),
        }
    }

    #[test]
    fn users_get_their_mapped_context() {
        let p = Fake::new(true);
        let d = decide(&p, &user_tab("user_cron_spool_t"), "bob", None).unwrap();
        assert_eq!(d.context.as_deref(), Some("user_u:user_r:user_t:s0"));
        assert!(d.enforcing && d.warnings.is_empty());
        let d = decide(&p, &user_tab("user_cron_spool_t"), "root", None).unwrap();
        assert_eq!(
            d.context.as_deref(),
            Some("unconfined_u:unconfined_r:unconfined_t:s0-s0:c0.c1023")
        );
    }

    #[test]
    fn system_crontabs_get_the_system_context_whatever_the_user() {
        let p = Fake::new(true);
        for user in ["root", "bob", "nobody-at-all"] {
            let d = decide(&p, &system_tab("system_cron_spool_t"), user, None).unwrap();
            assert_eq!(
                d.context.as_deref(),
                Some("system_u:system_r:system_cronjob_t:s0")
            );
        }
    }

    #[test]
    fn enforcing_refuses_a_crontab_with_the_wrong_label() {
        let p = Fake::new(true);
        let e = decide(&p, &user_tab("tmp_t"), "bob", None).unwrap_err();
        assert_eq!(
            e,
            "selinux: context user_u:user_r:user_t:s0 may not run crontab \
             \"/var/spool/cron/bob\": its file context system_u:object_r:tmp_t:s0 is not an \
             entrypoint for it"
        );
        // A system crontab labelled as a user one is no entrypoint for system_cronjob_t.
        assert!(decide(&p, &system_tab("user_cron_spool_t"), "root", None).is_err());
    }

    #[test]
    fn permissive_runs_without_a_context_and_says_why() {
        let p = Fake::new(false);
        let d = decide(&p, &user_tab("tmp_t"), "bob", None).unwrap();
        assert_eq!(d.context, None);
        assert!(!d.enforcing);
        assert_eq!(d.warnings.len(), 1);
        assert!(d.warnings[0].starts_with("selinux: context user_u:user_r:user_t:s0 may not"));
        assert!(d.warnings[0].ends_with("(SELinux is permissive: running it anyway)"));
    }

    #[test]
    fn unknown_users_and_contexts() {
        let p = Fake::new(true);
        let e = decide(&p, &user_tab("user_cron_spool_t"), "carol", None).unwrap_err();
        assert_eq!(
            e,
            "selinux: no SELinux user for \"carol\": getseuserbyname: No such file or directory"
        );
        let mut p = Fake::new(true);
        p.seusers.insert("dave", ("weird_u", None));
        let e = decide(&p, &user_tab("user_cron_spool_t"), "dave", None).unwrap_err();
        assert!(
            e.contains("no context for \"dave\" (SELinux user weird_u)"),
            "{e}"
        );
        p.enforcing = false;
        let d = decide(&p, &user_tab("user_cron_spool_t"), "dave", None).unwrap();
        assert_eq!((d.context, d.warnings.len()), (None, 1));
    }

    #[test]
    fn an_unread_file_context() {
        let mut o = user_tab("user_cron_spool_t");
        o.file_context = Some(Err("fgetfilecon: Operation not supported".into()));
        let e = decide(&Fake::new(true), &o, "bob", None).unwrap_err();
        assert!(e.contains("fgetfilecon: Operation not supported"), "{e}");
        // Permissive: cronie still uses the user's context.
        let d = decide(&Fake::new(false), &o, "bob", None).unwrap();
        assert_eq!(d.context.as_deref(), Some("user_u:user_r:user_t:s0"));
        o.file_context = None;
        assert!(decide(&Fake::new(true), &o, "bob", None).is_err());
    }

    #[test]
    fn mls_level_narrows_the_range() {
        let p = Fake::new(true);
        let o = user_tab("user_cron_spool_t");
        let d = decide(&p, &o, "alice", Some("s0:c1")).unwrap();
        assert_eq!(
            d.context.as_deref(),
            Some("unconfined_u:unconfined_r:unconfined_t:s0:c1")
        );
        // user_t has no `contains` rule in the fake: refused, or allowed with a warning.
        let e = decide(&p, &o, "bob", Some("s0:c5")).unwrap_err();
        assert_eq!(
            e,
            "selinux: MLS_LEVEL=s0:c5: user_u:user_r:user_t:s0:c5 is outside the range of \
             user_u:user_r:user_t:s0"
        );
        let d = decide(&Fake::new(false), &o, "bob", Some("s0:c5")).unwrap();
        assert_eq!(d.context.as_deref(), Some("user_u:user_r:user_t:s0:c5"));
        assert_eq!(d.warnings.len(), 1);
        // The same level as the user's needs no check.
        let d = decide(&p, &o, "bob", Some("s0")).unwrap();
        assert_eq!(d.context.as_deref(), Some("user_u:user_r:user_t:s0"));
    }

    #[test]
    fn nothing_happens_when_selinux_is_off() {
        let mut p = Fake::new(true);
        p.enabled = false;
        assert_eq!(
            decide(&p, &user_tab("tmp_t"), "carol", Some("s9")),
            Ok(Decision::default())
        );
    }

    #[test]
    fn permissive_warnings_are_logged_once() {
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let g = got.clone();
        let log = crate::OnceLog::new(std::sync::Arc::new(move |m: &str| {
            g.lock().unwrap().push(m.to_string())
        }));
        for m in ["a", "b", "a", "a", "b", "c"] {
            log.log(m);
        }
        assert_eq!(*got.lock().unwrap(), ["a", "b", "c"]);
    }

    /// The child's write of `/proc/self/attr/exec`: a context no policy has fails it with
    /// SELinux (EINVAL) and without (no LSM takes it), which fails the start only when
    /// required.
    #[cfg(target_os = "linux")]
    #[test]
    fn exec_contexts_are_required_only_when_enforcing() {
        let start = |enforcing: bool| {
            let mut cmd = std::process::Command::new("/bin/true");
            let d = Decision {
                context: Some("nobody_u:nobody_r:no_such_t:s0".into()),
                enforcing,
                warnings: vec![],
            };
            crate::proc::set_exec_context(&mut cmd, &d).unwrap();
            cmd.status()
        };
        assert!(start(false).unwrap().success());
        assert!(start(true).is_err());
        let mut cmd = std::process::Command::new("/bin/true");
        let bad = Decision {
            context: Some("a\0b".into()),
            ..Decision::default()
        };
        assert!(crate::proc::set_exec_context(&mut cmd, &bad).is_err());
        assert_eq!(
            crate::proc::set_exec_context(&mut cmd, &Decision::default()),
            Ok(())
        );
    }

    #[test]
    fn no_agent_note_without_selinux() {
        if !enabled() {
            assert_eq!(agent_note(), None);
        }
    }

    #[cfg(not(all(feature = "selinux", target_os = "linux")))]
    #[test]
    fn builds_without_selinux_never_ask() {
        assert!(!enabled());
        let s = crate::Spec {
            origin: Some(std::sync::Arc::new(user_tab("tmp_t"))),
            ..crate::Spec::default()
        };
        assert_eq!(for_job(&s), Ok(Decision::default()));
        let f = std::fs::File::open("/").unwrap();
        assert_eq!(file_context(&f), None);
        assert_eq!(path_context(std::path::Path::new("/")), None);
    }
}
