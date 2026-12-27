//! Crontab discovery and loading, and entry → job conversion, shared by run, status, doctor and
//! shadow.
use crate::App;
use crate::crontab::{Compiled, Entry, Kind, Severity};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tick_api::{JobSpec, RunStatus};
use tick_assert::go;
use tick_executor::selinux::Origin;
use tick_executor::{Account, Spec, cron_env, current_account, lookup_account};
use tick_journal::{Query, Store};
use tick_scheduler::{HistoryFn, Job, Options, Schedule, derive_name, parse_options};

/// The pseudo-path that reads the current user's crontab through `crontab -l`.
pub const CRONTAB_L: &str = "crontab -l";

/// A crontab file's SELinux context, when read (see [`tick_executor::selinux::Origin`]).
pub type FileContext = Option<Result<String, String>>;

/// One crontab file to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// File path, or [`CRONTAB_L`].
    pub path: String,
    pub kind: Kind,
    /// User crontab owner; empty for system crontabs (user column) or the current user.
    pub owner: String,
}

impl Source {
    pub fn new(path: &str, kind: Kind) -> Source {
        Source {
            path: path.to_string(),
            kind,
            owner: String::new(),
        }
    }

    /// Like [`Source::read`], but as root a crontab file must pass cron's checks before its
    /// lines run as anyone (see [`trust`]); returns the content, the account its user jobs
    /// run as (the file's owner for a `--crontab` file given without one) and, as root with
    /// SELinux, the file's context read from the same descriptor (as cronie's `fgetfilecon`).
    pub fn read_trusted(&self, app: &App) -> Result<(Vec<u8>, String, FileContext), String> {
        if self.path == CRONTAB_L || !tick_executor::is_root() {
            return Ok((self.read(app)?, self.owner.clone(), None));
        }
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let open_err = |e: std::io::Error| {
            format!("open {}: {}", self.path, tick_executor::proc::io_error(&e))
        };
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&self.path)
            .map_err(open_err)?;
        let m = f.metadata().map_err(open_err)?;
        let mut owner = self.owner.clone();
        // A file named with --crontab (no owner from a spool name) runs as whoever owns it,
        // and like /etc/cron.d it only has to be safe from other writers.
        let named = self.kind == Kind::User && owner.is_empty();
        if named {
            owner = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(m.uid()))
                .ok()
                .flatten()
                .map(|u| u.name)
                .ok_or_else(|| format!("{}: owned by unknown uid {}", self.path, m.uid()))?;
        }
        let want = match self.kind {
            Kind::System => 0,
            Kind::User => nix::unistd::User::from_name(&owner)
                .ok()
                .flatten()
                .map(|u| u.uid.as_raw())
                .ok_or_else(|| format!("ORPHAN (no passwd entry for {owner})"))?,
        };
        let rule = if named { Kind::System } else { self.kind };
        trust(rule, want, m.uid(), m.mode(), m.nlink(), m.is_file())?;
        // A user's spool file is held to what `tick crontab` installs: one written by other
        // means (a restore, an old cron) must not cost the root daemon more.
        let cap = match self.kind {
            Kind::User => crate::cmd_crontab::MAX_CRONTAB,
            Kind::System => u64::MAX,
        };
        let mut b = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(&mut f, cap.saturating_add(1)),
            &mut b,
        )
        .map_err(open_err)?;
        if b.len() as u64 > cap {
            return Err(format!(
                "larger than {cap} bytes (the crontab limit); not loaded"
            ));
        }
        Ok((b, owner, tick_executor::selinux::file_context(&f)))
    }

    /// The file's content (`crontab -l` with no crontab is empty, not an error).
    pub fn read(&self, app: &App) -> Result<Vec<u8>, String> {
        if self.path != CRONTAB_L {
            return std::fs::read(&self.path)
                .map_err(|e| format!("open {}: {}", self.path, tick_executor::proc::io_error(&e)));
        }
        let mut cmd = std::process::Command::new("crontab");
        cmd.arg("-l").stdin(std::process::Stdio::null());
        if let Some(p) = app.getenv("PATH") {
            cmd.env("PATH", p);
        }
        let out = tick_executor::supervise::output(&mut cmd)
            .map_err(|e| format!("crontab -l: {}", tick_executor::proc::io_error(&e)))?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        if String::from_utf8_lossy(&out.stderr).contains("no crontab") {
            return Ok(Vec::new());
        }
        Err(format!("crontab -l: {}", out.status))
    }
}

/// Debian cron's checks on a crontab file before root runs its lines (database.c): a regular
/// file with one link; a system crontab owned by root and not writable by group or others; a
/// user crontab owned by its user (or by root: cronie's setuid `crontab` on RHEL writes every
/// spool file as root, and cronie accepts either) and private to them. Anything else could be
/// a file someone else planted or can still change. The message matches cron's log wording.
pub fn trust(
    kind: Kind,
    want_uid: u32,
    uid: u32,
    mode: u32,
    nlink: u64,
    is_file: bool,
) -> Result<(), String> {
    if !is_file {
        return Err("NOT REGULAR".into());
    }
    if nlink != 1 {
        return Err("NUMBER OF HARD LINKS > 1".into());
    }
    if uid != want_uid && !(kind == Kind::User && uid == 0) {
        return Err(format!("WRONG FILE OWNER (uid {uid}, want {want_uid})"));
    }
    let bad = if kind == Kind::System { 0o022 } else { 0o077 };
    if mode & bad != 0 {
        return Err(format!("BAD FILE MODE ({:o})", mode & 0o7777));
    }
    Ok(())
}

/// Debian cron reads only /etc/cron.d files named like run-parts scripts: letters, digits,
/// '-' and '_'. So `foo.disabled` or `foo.bak` stays off, as admins expect.
pub fn valid_system_name(n: &str) -> bool {
    !n.is_empty()
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Mirrors cron: as root, the system crontabs and every user's spool file; otherwise the current
/// user's crontab (via `crontab -l`).
/// The cluster host rule applies here too (see [`Spool`]), so `tick status`, `doctor` and
/// `shadow` list only the user crontabs this host would run; they never clean the spool.
pub fn default_sources() -> Vec<Source> {
    let (mut srcs, dirs) = default_roots();
    let view = Spool::new(
        PathBuf::from(CLUSTER_HOST_FILE),
        Arc::new(tick_executor::hostname),
        false,
    );
    srcs.extend(view.sources(&dirs, &|_| {}));
    srcs
}

/// [`default_sources`] before listing the directories: the single files, and the directories
/// whose files are crontabs (so a file added later is found).
pub fn default_roots() -> (Vec<Source>, Vec<(PathBuf, Kind)>) {
    if !tick_executor::is_root() {
        return (vec![Source::new(CRONTAB_L, Kind::User)], Vec::new());
    }
    let mut srcs = Vec::new();
    if Path::new("/etc/crontab").exists() {
        srcs.push(Source::new("/etc/crontab", Kind::System));
    }
    let mut dirs = vec![(PathBuf::from("/etc/cron.d"), Kind::System)];
    for spool in ["/var/spool/cron/crontabs", "/var/spool/cron"] {
        // Debian, RHEL
        dirs.push((PathBuf::from(spool), Kind::User));
    }
    (srcs, dirs)
}

/// cronie's cluster host file, written by `crontab -n` (see [`Spool`]).
pub const CLUSTER_HOST_FILE: &str = "/var/spool/cron/.cron.hostname";

/// How `tick run` scans the spool directories on every load: cronie's cluster host and the
/// install temp files a killed `crontab` left behind.
///
/// * Cluster: cronie's `crond -c` runs the user crontabs of a (shared) spool only on the host
///   named in [`CLUSTER_HOST_FILE`]. tick has no `-c` switch: the file existing is the opt-in.
///   When it names another host (or is empty: no host), the user crontabs in the spool
///   directories are not loaded here; system crontabs (/etc/crontab, /etc/cron.d) and
///   `--crontab` files always are. As root the file must be a regular file owned by root and
///   not writable by group or others, else it is ignored; an existing file that cannot be read
///   keeps the user crontabs off (cronie does the same). Each change is logged once.
/// * Stale temp files: with `clean` (root), `.tick-crontab.<user>.<id>` files older than
///   [`crate::cmd_crontab::STALE_TEMP_AGE`] are removed from the user spool directories, and
///   each removal is logged (see [`crate::cmd_crontab::remove_stale_temps`]).
pub struct Spool {
    pub cluster_file: PathBuf,
    /// This host's name, asked on every scan (as cronie calls gethostname).
    pub hostname: Arc<dyn Fn() -> String + Send + Sync>,
    /// Remove stale install temp files.
    pub clean: bool,
    /// The last cluster note logged, so a state is logged once, not on every scan.
    last: std::sync::Mutex<Option<String>>,
}

impl Spool {
    pub fn new(
        cluster_file: PathBuf,
        hostname: Arc<dyn Fn() -> String + Send + Sync>,
        clean: bool,
    ) -> Spool {
        Spool {
            cluster_file,
            hostname,
            clean,
            last: std::sync::Mutex::new(None),
        }
    }

    /// The real system's: [`CLUSTER_HOST_FILE`], gethostname, cleaning as root.
    pub fn system() -> &'static Spool {
        static S: std::sync::OnceLock<Spool> = std::sync::OnceLock::new();
        S.get_or_init(|| {
            Spool::new(
                PathBuf::from(CLUSTER_HOST_FILE),
                Arc::new(tick_executor::hostname),
                tick_executor::is_root(),
            )
        })
    }

    /// Whether the user crontabs are kept off this host, and the note describing the state
    /// (`None`: no cluster file).
    pub fn cluster(&self) -> (bool, Option<String>) {
        use std::os::unix::fs::MetadataExt;
        let f = self.cluster_file.display();
        if tick_executor::is_root() {
            match std::fs::symlink_metadata(&self.cluster_file) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (false, None),
                Ok(m) if !m.file_type().is_file() || m.uid() != 0 || m.mode() & 0o022 != 0 => {
                    let why = format!(
                        "cluster: {f} is not a root-owned, root-only-writable file; ignored"
                    );
                    return (false, Some(why));
                }
                _ => {}
            }
        }
        match crate::cmd_crontab::read_cluster_host(&self.cluster_file) {
            Ok(None) => (false, None),
            Err(e) => (
                true,
                Some(format!("cluster: {e}; user crontabs are not run")),
            ),
            Ok(Some(h)) => {
                let me = (self.hostname)();
                if h == me {
                    (
                        false,
                        Some(format!(
                            "cluster: {f} names this host ({me}): user crontabs run here"
                        )),
                    )
                } else {
                    let msg = format!(
                        "cluster: {f} names host {}, this is {}: user crontabs are not run here",
                        go::quote(&h),
                        go::quote(&me)
                    );
                    (true, Some(msg))
                }
            }
        }
    }

    /// The crontab files in `dirs`, in order, after the cluster rule and the cleanup.
    pub fn sources(&self, dirs: &[(PathBuf, Kind)], logf: &dyn Fn(&str)) -> Vec<Source> {
        let (skip, note) = self.cluster();
        {
            let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
            if *last != note {
                match &note {
                    Some(n) => logf(n),
                    None => logf(&format!(
                        "cluster: {} is gone: user crontabs run here",
                        self.cluster_file.display()
                    )),
                }
                *last = note;
            }
        }
        let mut out = Vec::new();
        for (d, k) in dirs {
            if *k == Kind::User {
                if self.clean {
                    remove_busybox_update(d, logf);
                    let now = std::time::SystemTime::now();
                    let age = crate::cmd_crontab::STALE_TEMP_AGE;
                    for r in crate::cmd_crontab::remove_stale_temps(d, None, None, now, age) {
                        match r {
                            Ok(p) => logf(&format!("removed stale crontab temp file {p}")),
                            Err(e) => logf(&e),
                        }
                    }
                }
                if skip {
                    continue;
                }
            }
            out.extend(dir_sources(d, *k));
        }
        out
    }
}

/// BusyBox `crontab` (Alpine) appends the user's name to this file in the spool after each
/// install, for BusyBox crond to notice; it is not a crontab. crond reads it and deletes it.
pub const BUSYBOX_UPDATE: &str = "cron.update";

/// Deletes BusyBox's [`BUSYBOX_UPDATE`] note from a user spool, as BusyBox crond does after
/// reading it (tick needs no note: it watches the spool). Only a regular file is removed.
fn remove_busybox_update(dir: &Path, logf: &dyn Fn(&str)) {
    let p = dir.join(BUSYBOX_UPDATE);
    if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file())
        && let Err(e) = std::fs::remove_file(&p)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        logf(&format!("cannot remove {}: {e}", p.display()));
    }
}

/// The crontab files in `dirs`, in order.
pub fn expand_dirs(dirs: &[(PathBuf, Kind)]) -> Vec<Source> {
    dirs.iter().flat_map(|(d, k)| dir_sources(d, *k)).collect()
}

/// Lists crontab files in `dir` the way cron does: skipping dotfiles, editor backups and
/// package-manager leftovers. Sorted by name.
pub fn dir_sources(dir: &Path, kind: Kind) -> Vec<Source> {
    let Ok(ents) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<(String, PathBuf)> = ents
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter(|(n, _)| kind != Kind::System || valid_system_name(n))
        .filter(|(n, _)| kind != Kind::User || n != BUSYBOX_UPDATE)
        .filter(|(n, _)| {
            !(n.starts_with('.')
                || n.ends_with('~')
                || n.contains(".dpkg-")
                || n.ends_with(".rpmsave")
                || n.ends_with(".rpmnew"))
        })
        .map(|(n, p)| Source {
            path: p.to_string_lossy().into_owned(),
            kind,
            owner: if kind == Kind::User { n } else { String::new() },
        })
        .collect()
}

/// How privileged a job's crontab is, for [`disambiguate`]: system crontabs, then root's, then
/// every other user's.
fn rank(j: &LoadedJob) -> u8 {
    if j.origin.as_ref().is_some_and(|o| o.system) {
        0
    } else if j.owner == "root" {
        1
    } else {
        2
    }
}

/// Makes job IDs unique. Two entries named alike get the file name appended, then the whole
/// source, then their position, round after round until nothing collides: one user must never
/// be able to choose names that make another user's job collide (the scheduler keeps only the
/// first of two equal IDs). The most privileged of the entries sharing a name keeps it, if it
/// alone is that privileged: a user who copies the name of root's job (or of a system job) is
/// the one renamed, so the job's history, lock and tickd identity stay put.
fn disambiguate(jobs: &mut [LoadedJob], warns: &mut Vec<String>) {
    use std::collections::HashMap;
    for round in 0..16 {
        // Per ID: how many entries have it, and the best rank among them and how many hold it.
        let mut seen: HashMap<String, (usize, u8, usize)> = HashMap::new();
        for j in jobs.iter() {
            let r = rank(j);
            let e = seen.entry(j.id.clone()).or_insert((0, u8::MAX, 0));
            e.0 += 1;
            match r.cmp(&e.1) {
                std::cmp::Ordering::Less => (e.1, e.2) = (r, 1),
                std::cmp::Ordering::Equal => e.2 += 1,
                std::cmp::Ordering::Greater => {}
            }
        }
        if seen.values().all(|e| e.0 == 1) {
            return;
        }
        for (i, j) in jobs.iter_mut().enumerate() {
            let (n, best, holders) = seen[&j.id];
            if n < 2 || (holders == 1 && rank(j) == best) {
                continue;
            }
            let base = Path::new(&j.source)
                .file_name()
                .map(|b| b.to_string_lossy().into_owned())
                .unwrap_or_default();
            let new_id = match round {
                0 => format!("{}@{base}", j.id),
                1 => format!("{}@{}", j.id, j.source),
                _ => format!("{}#{i}.{round}", j.id),
            };
            warns.push(format!(
                "{}: job name {} is used more than once; using {}",
                j.source,
                go::quote(&j.id),
                go::quote(&new_id)
            ));
            j.id = new_id;
        }
    }
}

/// The sources named by `--crontab`/`--system`, or the defaults when there are none.
pub fn sources_from_flags(user: &[String], system: &[String]) -> Vec<Source> {
    if user.is_empty() && system.is_empty() {
        return default_sources();
    }
    let mut out: Vec<Source> = user.iter().map(|p| Source::new(p, Kind::User)).collect();
    out.extend(system.iter().map(|p| Source::new(p, Kind::System)));
    out
}

/// Changes when any source's content changes (for reload).
pub fn fingerprint(app: &App, srcs: &[Source]) -> String {
    let mut h = Sha1::new();
    for s in srcs {
        let b = s.read(app).unwrap_or_default();
        h.update(format!("{}\0{}\0", s.path, b.len()).as_bytes());
        h.update(&b);
        // A relabeled crontab (chcon, restorecon) is reloaded too: its jobs' context changes.
        if s.path != CRONTAB_L
            && let Some(c) = tick_executor::selinux::path_context(Path::new(&s.path))
        {
            h.update(format!("\0selinux\0{c}\0").as_bytes());
        }
    }
    tick_executor::hex(&h.finalize())
}

/// One crontab entry with everything derived from it.
#[derive(Clone)]
pub struct LoadedJob {
    pub id: String,
    /// `path:line`.
    pub source: String,
    /// The account the job runs as.
    pub owner: String,
    pub entry: Entry,
    pub opts: Options,
    /// `None` for @reboot or on error.
    pub schedule: Option<Arc<dyn Schedule>>,
    pub reboot: bool,
    /// The schedule could not be parsed.
    pub err: Option<String>,
    /// The crontab file it comes from (its SELinux context), shared by its jobs; `None` for
    /// `crontab -l`.
    pub origin: Option<Arc<Origin>>,
}

/// What [`load_jobs`] found.
pub struct Loaded {
    pub jobs: Vec<LoadedJob>,
    pub warnings: Vec<String>,
    /// Set only if nothing at all could be read.
    pub err: Option<String>,
}

/// Parses every source. Problems are returned as warnings so one broken file never stops the
/// others.
pub fn load_jobs(app: &App, srcs: &[Source]) -> Loaded {
    let mut jobs = Vec::new();
    let mut warns = Vec::new();
    let mut compiled: HashMap<(String, String), Arc<dyn Schedule>> = HashMap::new();
    let cur = current_account().name;
    let mut read = 0;
    for src in srcs {
        let (data, owner, file_context) = match src.read_trusted(app) {
            Ok(d) => d,
            Err(e) => {
                warns.push(format!("{}: {e}; skipped", src.path));
                continue;
            }
        };
        let f = match app.crontab.parse(&data, &src.path, src.kind) {
            Ok(f) => f,
            Err(e) => {
                warns.push(format!("{}: {e}", src.path));
                continue;
            }
        };
        read += 1;
        let origin = (src.path != CRONTAB_L).then(|| {
            Arc::new(Origin {
                path: src.path.clone(),
                system: src.kind == Kind::System,
                file_context,
            })
        });
        for d in &f.diagnostics {
            let sev = if d.severity == Severity::Error {
                "error"
            } else {
                "warning"
            };
            warns.push(format!("{}:{}: {sev}: {}", src.path, d.line, d.message));
        }
        for e in f.entries {
            let mut owner = if src.kind == Kind::System {
                e.user.clone()
            } else {
                owner.clone()
            };
            if owner.is_empty() {
                owner = cur.clone();
            }
            let (opts, ow) = parse_options(&e.annotations);
            warns.extend(
                ow.into_iter()
                    .map(|w| format!("{}:{}: {w}", src.path, e.line)),
            );
            let mut lj = LoadedJob {
                id: opts.name.clone(),
                source: format!("{}:{}", src.path, e.line),
                owner: owner.clone(),
                entry: e,
                opts,
                schedule: None,
                reboot: false,
                err: None,
                origin: origin.clone(),
            };
            if lj.id.is_empty() {
                lj.id = derive_name(&owner, &lj.entry.schedule, &lj.entry.command);
            }
            if lj.entry.reboot || lj.entry.schedule.trim().eq_ignore_ascii_case("@reboot") {
                lj.reboot = true;
            } else {
                let mut tz = None;
                if !lj.entry.timezone.is_empty() {
                    match tick_cronexpr::load_location(&lj.entry.timezone) {
                        Ok(z) => tz = Some(z),
                        Err(_) => {
                            let z = &lj.entry.timezone;
                            lj.err = Some(format!("CRON_TZ={z}: unknown time zone {z}"));
                        }
                    }
                }
                let key = (lj.entry.schedule.clone(), lj.entry.timezone.clone());
                if lj.err.is_none()
                    && let Some(s) = compiled.get(&key)
                {
                    // Crontabs repeat schedules ("0 * * * *"): those jobs share one.
                    lj.schedule = Some(s.clone());
                } else if lj.err.is_none() {
                    match app.crontab.compile(&lj.entry.schedule, tz.as_ref()) {
                        Ok(Compiled::Reboot) => lj.reboot = true,
                        Ok(Compiled::Schedule(s)) => {
                            compiled.insert(key, s.clone());
                            lj.schedule = Some(s);
                        }
                        Err(e) => lj.err = Some(e),
                    }
                }
            }
            jobs.push(lj);
        }
    }
    disambiguate(&mut jobs, &mut warns);
    let err = (read == 0 && !srcs.is_empty()).then(|| "no crontab could be read".to_string());
    Loaded {
        jobs,
        warnings: warns,
        err,
    }
}

/// Shares accounts and environments between the specs of many jobs: one crontab owner's
/// jobs usually have the same environment, and looking the account up once is enough.
#[derive(Default)]
pub struct SpecCache {
    accounts: HashMap<String, Account>,
    /// Keyed by owner and the crontab's variables, by identity: entries that see the same env
    /// lines share one map, so hashing or comparing its content per job would bring back the
    /// cost of copying it (n env lines × n jobs).
    envs: HashMap<(String, SameMap), Arc<Vars>>,
    users: HashMap<String, Arc<str>>,
    lock_dir: Option<Arc<Path>>,
}

type Vars = BTreeMap<String, String>;

/// A shared map compared and hashed by address (it is kept alive with the key, so the address
/// is not reused while the cache holds it).
#[derive(Clone)]
struct SameMap(Arc<Vars>);

impl PartialEq for SameMap {
    fn eq(&self, o: &Self) -> bool {
        Arc::ptr_eq(&self.0, &o.0)
    }
}

impl Eq for SameMap {}

impl std::hash::Hash for SameMap {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.0), h);
    }
}

impl LoadedJob {
    /// The executor spec for this job.
    pub fn spec(&self, lock_dir: &Path) -> Spec {
        self.spec_cached(lock_dir, &mut SpecCache::default())
    }

    /// [`LoadedJob::spec`], reusing what `cache` already holds.
    pub fn spec_cached(&self, lock_dir: &Path, cache: &mut SpecCache) -> Spec {
        let acct = cache
            .accounts
            .entry(self.owner.clone())
            .or_insert_with(|| {
                lookup_account(&self.owner).unwrap_or(Account {
                    name: self.owner.clone(),
                    home: String::new(),
                })
            })
            .clone();
        let env = cache
            .envs
            .entry((self.owner.clone(), SameMap(self.entry.env.clone())))
            .or_insert_with(|| Arc::new(cron_env(&acct, &self.entry.env)))
            .clone();
        let user = cache
            .users
            .entry(self.owner.clone())
            .or_insert_with(|| self.owner.as_str().into())
            .clone();
        let lock_dir = match &cache.lock_dir {
            Some(d) if **d == *lock_dir => d.clone(),
            _ => cache.lock_dir.insert(lock_dir.into()).clone(),
        };
        let s = Spec {
            job_id: self.id.as_str().into(),
            command: self.entry.command.clone(),
            stdin: self.entry.stdin.clone(),
            env: Some(env),
            lock_dir: (!lock_dir.as_os_str().is_empty()).then_some(lock_dir),
            user,
            origin: self.origin.clone(),
            ..Spec::default()
        };
        self.opts.apply(s)
    }

    /// The control-plane view of this job. `local_tz` is the host's IANA zone, used when the
    /// entry has no CRON_TZ/TZ, so tickd never has to guess the zone.
    pub fn job_spec(&self, host: &str, local_tz: &str) -> JobSpec {
        let tz = if self.entry.timezone.is_empty() {
            local_tz
        } else {
            &self.entry.timezone
        };
        JobSpec {
            id: crate::uplink::wire_id(host, &self.id),
            host: host.to_string(),
            name: self.id.clone(),
            schedule: self.entry.schedule.clone(),
            timezone: tz.to_string(),
            command: self.entry.command.clone(),
            user: self.owner.clone(),
            source: self.source.clone(),
            annotations: self.entry.annotations.clone(),
        }
    }
}

/// Orders loaded jobs by ID (stable).
pub fn sort_loaded(jobs: &mut [LoadedJob]) {
    jobs.sort_by(|a, b| a.id.cmp(&b.id));
}

/// Scheduler jobs for the loaded jobs that have a valid schedule (or are @reboot).
pub fn scheduler_jobs(loaded: &[LoadedJob], lock_dir: &Path, logf: &dyn Fn(&str)) -> Vec<Job> {
    let mut out = Vec::with_capacity(loaded.len());
    let mut cache = SpecCache::default();
    for lj in loaded {
        if let Some(e) = &lj.err {
            logf(&format!("{}: {}: not scheduled: {e}", lj.source, lj.id));
            continue;
        }
        // One copy of the ID, shared by the job, its spec and the planner.
        let mut spec = lj.spec_cached(lock_dir, &mut cache);
        let id = spec.job_id.clone();
        spec.job_id = id.clone();
        out.push(Job {
            id,
            schedule: lj.schedule.clone(),
            reboot: lj.reboot,
            catch_up: lj.opts.catch_up,
            spec,
        });
    }
    out
}

/// The latest scheduled time the journal has for a job (observed runs excluded).
pub fn last_scheduled(store: Arc<dyn Store>) -> HistoryFn {
    Arc::new(move |id: &str| {
        let runs = store
            .runs(&Query {
                job_id: id.to_string(),
                limit: 20,
                ..Query::default()
            })
            .ok()?;
        // Only tick's own runs count: `tick shadow --record` writes cron's runs and the fires
        // cron missed (IDs "obs-…") into the same journal, and those must not look like runs
        // `tick run` already handled (or skipped) when switching from cron.
        runs.iter()
            .filter(|r| r.status != RunStatus::Observed && !r.id.starts_with("obs-"))
            .filter_map(|r| r.scheduled)
            .max()
    })
}

#[cfg(test)]
mod spool_tests {
    use super::*;
    use std::sync::Mutex;

    fn spool(dir: &Path, host: &'static str, clean: bool) -> Spool {
        Spool::new(
            dir.join(".cron.hostname"),
            Arc::new(move || host.to_string()),
            clean,
        )
    }

    fn names(srcs: &[Source]) -> Vec<String> {
        srcs.iter()
            .map(|s| {
                Path::new(&s.path)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// `(dirs, log)`: a user spool with alice's crontab and a system dir with one file.
    fn setup(root: &Path) -> Vec<(PathBuf, Kind)> {
        let (u, sys) = (root.join("crontabs"), root.join("cron.d"));
        std::fs::create_dir(&u).unwrap();
        std::fs::create_dir(&sys).unwrap();
        std::fs::write(u.join("alice"), "* * * * * a\n").unwrap();
        std::fs::write(sys.join("job"), "* * * * * root b\n").unwrap();
        vec![(u, Kind::User), (sys, Kind::System)]
    }

    #[test]
    fn cluster_host_file_keeps_user_crontabs_off_other_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = setup(dir.path());
        let log = Mutex::new(Vec::<String>::new());
        let logf = |m: &str| log.lock().unwrap().push(m.to_string());
        let s = spool(dir.path(), "web1", false);

        // No file: everything, nothing logged.
        assert_eq!(names(&s.sources(&dirs, &logf)), ["alice", "job"]);
        assert!(log.lock().unwrap().is_empty());

        // Another host: only the system crontab; logged once.
        std::fs::write(&s.cluster_file, "web2\n").unwrap();
        assert_eq!(names(&s.sources(&dirs, &logf)), ["job"]);
        assert_eq!(names(&s.sources(&dirs, &logf)), ["job"]);
        let l = std::mem::take(&mut *log.lock().unwrap());
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(
            l[0].contains("names host \"web2\", this is \"web1\""),
            "{l:?}"
        );

        // An empty name is no host at all.
        std::fs::write(&s.cluster_file, "\n").unwrap();
        assert_eq!(names(&s.sources(&dirs, &logf)), ["job"]);

        // This host.
        std::fs::write(&s.cluster_file, "web1\n").unwrap();
        assert_eq!(names(&s.sources(&dirs, &logf)), ["alice", "job"]);
        assert!(
            log.lock()
                .unwrap()
                .last()
                .unwrap()
                .contains("user crontabs run here")
        );

        // Gone again.
        std::fs::remove_file(&s.cluster_file).unwrap();
        assert_eq!(names(&s.sources(&dirs, &logf)), ["alice", "job"]);
        assert!(log.lock().unwrap().last().unwrap().contains("is gone"));
    }

    #[test]
    fn cluster_file_that_is_a_symlink_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = setup(dir.path());
        let s = spool(dir.path(), "web1", false);
        let other = dir.path().join("other");
        std::fs::write(&other, "web2\n").unwrap();
        std::os::unix::fs::symlink(&other, &s.cluster_file).unwrap();
        let log = Mutex::new(Vec::<String>::new());
        let got = names(&s.sources(&dirs, &|m: &str| log.lock().unwrap().push(m.into())));
        if tick_executor::is_root() {
            // Untrusted: ignored, everything runs.
            assert_eq!(got, ["alice", "job"]);
            assert!(
                log.lock().unwrap()[0].contains("ignored"),
                "{:?}",
                log.lock().unwrap()
            );
        } else {
            // Unreadable through O_NOFOLLOW: fail closed, like cronie.
            assert_eq!(got, ["job"]);
        }
    }

    #[test]
    fn stale_install_temps_are_removed_when_cleaning() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = setup(dir.path());
        let (u, sys) = (&dirs[0].0, &dirs[1].0);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let mk = |d: &Path, n: &str, aged: bool| {
            let p = d.join(n);
            let f = std::fs::File::create(&p).unwrap();
            if aged {
                f.set_modified(old).unwrap();
            }
        };
        mk(u, ".tick-crontab.alice.1.0.ff", true); // stale: removed
        mk(u, ".tick-crontab.bob.2.0.aa", false); // fresh: kept
        mk(u, ".tick-crontab.junk", true); // not the pattern: kept
        mk(u, ".other.1.0.ff", true);
        mk(sys, ".tick-crontab.alice.1.0.ff", true); // system dir: untouched
        // A symlink with the pattern's name is neither followed nor removed.
        let target = dir.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, u.join(".tick-crontab.alice.3.0.ee")).unwrap();

        let log = Mutex::new(Vec::<String>::new());
        let logf = |m: &str| log.lock().unwrap().push(m.to_string());
        // Not cleaning: nothing removed.
        spool(dir.path(), "h", false).sources(&dirs, &logf);
        assert!(u.join(".tick-crontab.alice.1.0.ff").exists());

        let srcs = spool(dir.path(), "h", true).sources(&dirs, &logf);
        assert_eq!(names(&srcs), ["alice", "job"]);
        let mut left: Vec<String> = std::fs::read_dir(u)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                ".other.1.0.ff",
                ".tick-crontab.alice.3.0.ee",
                ".tick-crontab.bob.2.0.aa",
                ".tick-crontab.junk",
                "alice"
            ]
        );
        assert!(sys.join(".tick-crontab.alice.1.0.ff").exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        let l = log.lock().unwrap();
        assert_eq!(l.len(), 1, "{l:?}");
        assert!(
            l[0].contains("removed stale crontab temp file")
                && l[0].contains(".tick-crontab.alice.1.0.ff")
        );
    }
}
