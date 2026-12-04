//! The human-readable report.
use crate::{Report, Resolution, Severity};
use std::io::{self, Write};
use tick_api::{Run, RunStatus};
use tick_assert::go;

/// The wire name of a status ("timed_out").
pub(crate) fn status_name(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Started => "started",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::TimedOut => "timed_out",
        RunStatus::Skipped => "skipped",
        RunStatus::Observed => "observed",
    }
}

fn run_duration(r: &Run) -> String {
    let fin = r.finished.unwrap_or(r.started);
    go::format_nanos(go::round_nanos(
        go::nanos_between(r.started, fin),
        go::MILLISECOND,
    ))
}

impl Report {
    /// Prints the report for humans.
    pub fn write(&self, w: &mut dyn Write) -> io::Result<()> {
        writeln!(w, "tick doctor: {}\n", self.command)?;
        for (name, e) in [("cron", &self.cron), ("you", &self.shell)] {
            writeln!(
                w,
                "  {name:<6} shell={}  dir={}\n         PATH={}",
                e.shell,
                e.dir,
                e.path()
            )?;
        }
        if !self.binaries.is_empty() {
            writeln!(w, "\ncommands:")?;
            for b in &self.binaries {
                writeln!(
                    w,
                    "  {:<14} cron: {:<32} you: {}",
                    b.word,
                    describe(&b.cron),
                    describe(&b.shell)
                )?;
            }
        }
        if let (Some(c), Some(s)) = (&self.cron_run, &self.shell_run) {
            writeln!(w, "\nruns:")?;
            for (name, r) in [("cron", c), ("you", s)] {
                writeln!(
                    w,
                    "  {name:<6} {:<10} exit {:<4} {}",
                    status_name(r.status),
                    r.exit_code,
                    run_duration(r)
                )?;
            }
        }
        writeln!(w)?;
        if self.findings.is_empty() {
            writeln!(
                w,
                "No differences found that would break this command under cron."
            )?;
            return Ok(());
        }
        for f in &self.findings {
            let mark = match f.severity {
                Severity::Problem => "PROBLEM",
                Severity::Warning => "WARNING",
                Severity::Info => "info",
            };
            writeln!(w, "{mark:<8} {}", f.title)?;
            if !f.detail.is_empty() {
                writeln!(w, "{}", indent(&f.detail, "         "))?;
            }
            if !f.fix.is_empty() {
                writeln!(w, "{}", indent(&format!("fix: {}", f.fix), "         "))?;
            }
        }
        let n = self.problems();
        if n > 0 {
            writeln!(w, "\n{n} problem(s) found.")
        } else {
            writeln!(w, "\nNo blocking problems found.")
        }
    }
}

fn describe(r: &Resolution) -> String {
    let mut s = if r.path.is_empty() {
        "-".to_string()
    } else {
        r.path.clone()
    };
    if !r.problem.is_empty() {
        s += &format!(" ({})", r.problem);
    }
    if !r.shebang.is_empty() && !r.interp_ok {
        s += " (interpreter missing)";
    }
    s
}

fn indent(s: &str, prefix: &str) -> String {
    s.trim_end_matches('\n')
        .split('\n')
        .map(|l| format!("{prefix}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}
