//! Detecting a cron daemon running next to `tick run` (every job would run twice).
use std::path::Path;

/// One entry of the process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: i64,
    /// Executable name (basename).
    pub name: String,
}

/// Process names of the cron implementations `tick run` replaces.
const CRON_DAEMONS: &[&str] = &["cron", "crond", "cronie", "fcron", "dcron"];

/// The running cron daemons, ignoring this process.
pub fn find_cron_daemons(procs: &[Process], self_pid: i64) -> Vec<Process> {
    procs
        .iter()
        .filter(|p| p.pid != self_pid && CRON_DAEMONS.contains(&p.name.as_str()))
        .cloned()
        .collect()
}

/// Lists the process table.
pub type ProcessLister = std::sync::Arc<dyn Fn() -> Result<Vec<Process>, String> + Send + Sync>;

/// Warns (best effort) when crond runs next to `tick run`.
pub fn warn_if_cron_running(list: Option<&ProcessLister>, logf: &dyn Fn(&str)) {
    let Some(list) = list else { return };
    let Ok(procs) = list() else { return }; // best effort: no process table, no warning
    let found = find_cron_daemons(&procs, i64::from(std::process::id()));
    if found.is_empty() {
        return;
    }
    let desc: Vec<String> = found
        .iter()
        .map(|p| format!("{} (pid {})", p.name, p.pid))
        .collect();
    logf(&format!(
        "warning: {} is running: every job in a crontab both read will run twice. Stop and disable it \
         (e.g. systemctl disable --now cron), or keep crond and use \"tick exec\" / \"tick shadow\" instead",
        desc.join(", ")
    ));
}

/// Reads /proc where it exists, else asks ps.
pub fn list_processes() -> Result<Vec<Process>, String> {
    if let Ok(p) = proc_processes(Path::new("/proc")) {
        return Ok(p);
    }
    let out = tick_executor::supervise::output(
        std::process::Command::new("ps")
            .args(["-A", "-o", "pid=", "-o", "comm="])
            .stdin(std::process::Stdio::null()),
    )
    .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("ps: {}", out.status));
    }
    Ok(parse_ps(&out.stdout))
}

/// Lists processes from a Linux-style /proc.
pub fn proc_processes(root: &Path) -> Result<Vec<Process>, String> {
    let ents = std::fs::read_dir(root).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut seen = false;
    for e in ents.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i64>().ok()) else {
            continue;
        };
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        seen = true;
        let Ok(comm) = std::fs::read_to_string(e.path().join("comm")) else {
            continue;
        };
        out.push(Process {
            pid,
            name: comm.trim().to_string(),
        });
    }
    if !seen {
        return Err("no process directories".to_string());
    }
    out.sort_by_key(|p| p.pid);
    Ok(out)
}

/// Parses `ps -o pid= -o comm=` output; comm may be a full path (macOS, BSD).
pub fn parse_ps(out: &[u8]) -> Vec<Process> {
    let text = String::from_utf8_lossy(out);
    let mut procs = Vec::new();
    for line in text.split('\n') {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 2 {
            continue;
        }
        let Ok(pid) = f[0].parse::<i64>() else {
            continue;
        };
        let comm = f[1..].join(" ");
        let name = comm.rsplit('/').next().unwrap_or(&comm).to_string();
        procs.push(Process { pid, name });
    }
    procs
}
