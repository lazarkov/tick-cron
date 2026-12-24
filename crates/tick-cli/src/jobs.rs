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
use tick_executor::{Account, Spec, cron_env, current_account, lookup_account};
use tick_journal::{Query, Store};
use tick_scheduler::{HistoryFn, Job, Options, Schedule, derive_name, parse_options};

/// The pseudo-path that reads the current user's crontab through `crontab -l`.
pub const CRONTAB_L: &str = "crontab -l";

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
        let out = cmd
            .output()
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

/// Mirrors cron: as root, the system crontabs and every user's spool file; otherwise the current
/// user's crontab (via `crontab -l`).
pub fn default_sources() -> Vec<Source> {
    if !tick_executor::is_root() {
        return vec![Source::new(CRONTAB_L, Kind::User)];
    }
    let mut srcs = Vec::new();
    if Path::new("/etc/crontab").exists() {
        srcs.push(Source::new("/etc/crontab", Kind::System));
    }
    srcs.extend(dir_sources(Path::new("/etc/cron.d"), Kind::System));
    for spool in ["/var/spool/cron/crontabs", "/var/spool/cron"] {
        // Debian, RHEL
        srcs.extend(dir_sources(Path::new(spool), Kind::User));
    }
    srcs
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
    let cur = current_account().name;
    let mut read = 0;
    for src in srcs {
        let data = match src.read(app) {
            Ok(d) => d,
            Err(e) => {
                warns.push(format!("{}: {e}", src.path));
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
                src.owner.clone()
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
                if lj.err.is_none() {
                    match app.crontab.compile(&lj.entry.schedule, tz.as_ref()) {
                        Ok(Compiled::Reboot) => lj.reboot = true,
                        Ok(Compiled::Schedule(s)) => lj.schedule = Some(s),
                        Err(e) => lj.err = Some(e),
                    }
                }
            }
            jobs.push(lj);
        }
    }
    // Disambiguate duplicate IDs (two entries named alike) with the source line.
    let mut seen = std::collections::HashMap::new();
    for j in &jobs {
        *seen.entry(j.id.clone()).or_insert(0) += 1;
    }
    for j in &mut jobs {
        if seen[&j.id] > 1 {
            let base = Path::new(&j.source)
                .file_name()
                .map(|b| b.to_string_lossy().into_owned())
                .unwrap_or_default();
            let new_id = format!("{}@{base}", j.id);
            warns.push(format!(
                "{}: job name {} is used more than once; using {}",
                j.source,
                go::quote(&j.id),
                go::quote(&new_id)
            ));
            j.id = new_id;
        }
    }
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
    /// Keyed by owner and the crontab's variables.
    envs: HashMap<(String, Vars), Arc<Vars>>,
}

type Vars = BTreeMap<String, String>;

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
            .entry((self.owner.clone(), self.entry.env.clone()))
            .or_insert_with(|| Arc::new(cron_env(&acct, &self.entry.env)))
            .clone();
        let s = Spec {
            job_id: self.id.clone(),
            command: self.entry.command.clone(),
            stdin: self.entry.stdin.clone(),
            env: Some(env),
            lock_dir: lock_dir.to_path_buf(),
            user: self.owner.clone(),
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
        out.push(Job {
            id: lj.id.clone(),
            schedule: lj.schedule.clone(),
            reboot: lj.reboot,
            catch_up: lj.opts.catch_up,
            spec: lj.spec_cached(lock_dir, &mut cache),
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
                limit: 5,
                ..Query::default()
            })
            .ok()?;
        runs.iter()
            .filter(|r| r.status != RunStatus::Observed)
            .filter_map(|r| r.scheduled)
            .max()
    })
}
