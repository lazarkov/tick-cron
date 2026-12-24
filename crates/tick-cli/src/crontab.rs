//! The crontab model the agent commands work with, and the parser interface that
//! `tick-crontab` / `tick-cronexpr` implement (see [`crate::integration`]).
use jiff::tz::TimeZone;
use std::collections::BTreeMap;
use std::sync::Arc;
use tick_scheduler::Schedule;

/// Crontab flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A user crontab (`crontab -l`, `/var/spool/cron/...`): no user column.
    User,
    /// `/etc/crontab` and `/etc/cron.d/*`: a user column after the schedule.
    System,
}

/// Diagnostic severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Warning,
    Error,
}

/// One problem found while parsing a crontab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: usize,
    pub severity: Severity,
    pub message: String,
}

/// One job line, mirroring `tick_crontab::Entry`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub line: usize,
    pub raw: String,
    /// The schedule as written (`*/5 * * * *`, `@daily`).
    pub schedule: String,
    /// The user column of system crontabs; empty otherwise.
    pub user: String,
    /// The command before the first unescaped `%`, with `\%` unescaped.
    pub command: String,
    /// The text after it, with `%` turned into newlines.
    pub stdin: String,
    /// The crontab's env lines in effect for this entry (shared by the entries that see the
    /// same lines).
    pub env: std::sync::Arc<BTreeMap<String, String>>,
    /// `CRON_TZ`/`TZ` in effect; empty = host local.
    pub timezone: String,
    /// `# tick:` annotations for this entry.
    pub annotations: BTreeMap<String, String>,
    /// The schedule is `@reboot`.
    pub reboot: bool,
}

/// A parsed crontab file, mirroring `tick_crontab::File`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrontabFile {
    pub entries: Vec<Entry>,
    pub env: BTreeMap<String, String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// A compiled schedule expression.
#[derive(Clone)]
pub enum Compiled {
    /// `@reboot`: no periodic fire times.
    Reboot,
    Schedule(Arc<dyn Schedule>),
}

/// Parses crontabs and schedule expressions. The real implementation wraps `tick_crontab::parse`
/// and `tick_cronexpr::parse`; tests use a small stand-in.
pub trait CrontabParser: Send + Sync {
    /// Parses one crontab file's bytes. `Err` means the file could not be parsed at all;
    /// per-line problems are diagnostics.
    fn parse(&self, data: &[u8], path: &str, kind: Kind) -> Result<CrontabFile, String>;
    /// Compiles a schedule expression in `tz` (`None` = host local).
    fn compile(&self, schedule: &str, tz: Option<&TimeZone>) -> Result<Compiled, String>;
}
