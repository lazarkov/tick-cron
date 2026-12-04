//! Crontab annotations to job settings, job names, and @reboot bookkeeping.
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use tick_api::annotations as ann;
use tick_assert::go;
use tick_executor::Spec;

/// The agent-side settings from a job's `# tick:` annotations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub name: String,
    pub retries: u32,
    pub backoff: Duration,
    pub timeout: Duration,
    /// Default true: no overlapping runs unless `lock=false`.
    pub lock: bool,
    /// Default false.
    pub catch_up: bool,
    pub expect: BTreeMap<String, String>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            name: String::new(),
            retries: 0,
            backoff: Duration::ZERO,
            timeout: Duration::ZERO,
            lock: true,
            catch_up: false,
            expect: BTreeMap::new(),
        }
    }
}

/// Parses a boolean like Go's `strconv.ParseBool`.
pub fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Reads annotations. Bad values fall back to the default and produce a warning; unknown keys
/// are warned about and otherwise ignored (never fatal).
pub fn parse_options(annotations: &BTreeMap<String, String>) -> (Options, Vec<String>) {
    let mut o = Options::default();
    let mut warns = Vec::new();
    for (k, v) in annotations {
        let v = v.trim();
        let q = go::quote(v);
        match k.as_str() {
            ann::NAME => o.name = v.to_string(),
            ann::RETRIES => match tick_assert::parse_go_int(v) {
                Some(n) if (0..=100).contains(&n) => o.retries = n as u32,
                _ => warns.push(format!("retries={q}: want a number 0-100; using 0")),
            },
            ann::BACKOFF | ann::TIMEOUT => match tick_assert::parse_duration(v) {
                Err(e) => warns.push(format!("{k}={q}: {e}; ignored")),
                Ok(d) if k == ann::BACKOFF => o.backoff = d,
                Ok(d) => o.timeout = d,
            },
            ann::LOCK | ann::CATCHUP => match parse_bool(v) {
                None => warns.push(format!("{k}={q}: want true or false; ignored")),
                Some(b) if k == ann::LOCK => o.lock = b,
                Some(b) => o.catch_up = b,
            },
            k if k.starts_with(tick_assert::PREFIX) => {} // collected below
            k if ann::CONTROL_PLANE.contains(&k) => {}
            k => warns.push(format!("unknown annotation {} ignored", go::quote(k))),
        }
    }
    o.expect = tick_assert::extract(annotations);
    warns.extend(tick_assert::validate(&o.expect));
    (o, warns)
}

impl Options {
    /// Copies the options into an executor spec.
    pub fn apply(&self, mut s: Spec) -> Spec {
        s.retries = self.retries;
        s.backoff = self.backoff;
        s.timeout = self.timeout;
        s.lock = self.lock;
        s.expect = self.expect.clone();
        s
    }
}

/// Gives an unnamed job a stable, readable name: the command's program name plus a short hash of
/// user, schedule and command (`backup.sh-3f9a1c`).
pub fn derive_name(user: &str, schedule: &str, command: &str) -> String {
    let sum = Sha1::digest(format!("{user}\0{schedule}\0{command}").as_bytes());
    format!("{}-{}", program(command), tick_executor::hex(&sum[..3]))
}

/// Go's `filepath.Base`.
fn base(p: &str) -> &str {
    if p.is_empty() {
        return ".";
    }
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return "/";
    }
    t.rsplit('/').next().unwrap_or(t)
}

/// The basename of the first real word of a shell command, skipping env assignments and common
/// wrappers (`cd /x && ./run.sh` → `run.sh`). It returns `job` if none.
pub fn program(command: &str) -> String {
    let fields = command
        .split([' ', '\t', ';', '&', '|', '(', ')'])
        .filter(|f| !f.is_empty());
    let mut skip_next = false;
    for f in fields {
        if skip_next {
            skip_next = false;
            continue;
        }
        if f.contains('=') && !f.starts_with('=') {
            continue;
        }
        if matches!(f, "cd" | "-u" | "-g") {
            skip_next = true;
            continue;
        }
        if matches!(
            f,
            "sudo"
                | "env"
                | "nice"
                | "nohup"
                | "exec"
                | "time"
                | "ionice"
                | "flock"
                | "timeout"
                | "bash"
                | "sh"
                | "-c"
                | "["
                | "test"
                | "true"
        ) || f.starts_with('-')
        {
            continue;
        }
        if f.parse::<f64>().is_ok() {
            continue; // "timeout 60 cmd", "nice -n 10"
        }
        let name: String = base(f.trim_matches(['"', '\'']))
            .chars()
            .filter(|r| r.is_ascii_alphanumeric() || matches!(r, '.' | '-' | '_'))
            .collect();
        if !name.is_empty() && name != "." {
            return name;
        }
    }
    "job".to_string()
}

/// A `run_reboot` function implementing cron's "@reboot runs once per boot": it compares the
/// current boot ID with the one stored in `state_file` and records it. If `boot_id` fails
/// (unsupported platform) @reboot jobs run on every scheduler start.
pub fn reboot_once<F>(state_file: impl AsRef<Path>, boot_id: F) -> crate::RebootFn
where
    F: Fn() -> Result<String, String> + Send + Sync + 'static,
{
    let state_file = state_file.as_ref().to_path_buf();
    std::sync::Arc::new(move || {
        let id = match boot_id() {
            Ok(id) if !id.is_empty() => id,
            _ => return true,
        };
        if let Ok(b) = std::fs::read_to_string(&state_file)
            && b.trim() == id
        {
            return false;
        }
        if let Some(dir) = state_file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = write_private(&state_file, format!("{id}\n").as_bytes());
        true
    })
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

/// Reads the kernel's per-boot random ID.
pub fn linux_boot_id() -> Result<String, String> {
    linux_boot_id_from(Path::new("/proc/sys/kernel/random/boot_id"))
}

/// Reads a boot ID file (see [`linux_boot_id`]).
pub fn linux_boot_id_from(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| e.to_string())
}
