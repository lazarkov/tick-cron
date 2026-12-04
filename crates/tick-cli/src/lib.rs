//! The Tick agent CLI (`tick`): a crontab-compatible cron with a reliability layer.
//! Port of the Go `cmd/tick`.
//!
//! Every subcommand takes an [`App`], which carries the process's I/O, environment lookups, the
//! signal context, the crontab parser and the uplink factory, so tests drive commands without
//! touching the real process state. [`App::system`] wires the real ones; the crates that live
//! outside this worktree are reached only through [`integration`].
#![forbid(unsafe_code)]

pub mod cmd_doctor;
pub mod cmd_exec;
pub mod cmd_logs;
pub mod cmd_run;
pub mod cmd_shadow;
pub mod cmd_status;
pub mod crond;
pub mod crontab;
pub mod flags;
pub mod integration;
pub mod jobs;
pub mod uplink;

#[cfg(test)]
mod testsupport;

use crossbeam_channel::Receiver;
use flags::{FlagError, FlagSet};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tick_executor::{Context, Output};

/// A subcommand implemented outside this crate (`validate`, `next`).
pub type ExternalMain =
    Arc<dyn Fn(&[String], &mut dyn Write, &mut dyn Write, &mut dyn Read) -> i32 + Send + Sync>;

/// Looks up an environment variable.
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Cancellation and reload signals for one command.
pub struct SignalScope {
    /// Canceled on SIGINT or SIGTERM.
    pub ctx: Context,
    /// Receives on SIGHUP (only when asked for).
    pub hup: Receiver<()>,
    handle: Option<signal_hook::iterator::Handle>,
}

impl SignalScope {
    /// A scope driven by the caller (tests): `ctx` and `hup` are used as given.
    pub fn manual(ctx: Context, hup: Receiver<()>) -> SignalScope {
        SignalScope {
            ctx,
            hup,
            handle: None,
        }
    }

    /// Real signal handling: SIGINT/SIGTERM cancel the context; with `hup`, SIGHUP is delivered
    /// on the channel. Handlers are removed when the scope drops.
    pub fn system(hup: bool) -> SignalScope {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let ctx = Context::new();
        let (htx, hrx) = crossbeam_channel::bounded(1);
        let mut sigs = vec![SIGINT, SIGTERM];
        if hup {
            sigs.push(SIGHUP);
        }
        let Ok(mut signals) = signal_hook::iterator::Signals::new(&sigs) else {
            return SignalScope::manual(ctx, hrx);
        };
        let handle = signals.handle();
        let c = ctx.clone();
        std::thread::spawn(move || {
            for sig in signals.forever() {
                if sig == SIGHUP {
                    let _ = htx.try_send(());
                } else {
                    c.cancel();
                }
            }
        });
        SignalScope {
            ctx,
            hup: hrx,
            handle: Some(handle),
        }
    }
}

impl Drop for SignalScope {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            h.close();
        }
    }
}

/// Everything a command needs from the outside world.
#[derive(Clone)]
pub struct App {
    pub stdout: Output,
    pub stderr: Output,
    pub stdin: Arc<Mutex<dyn Read + Send>>,
    /// Environment lookup (defaults of `--journal`, `--server`, ...).
    pub env: EnvFn,
    /// The signal scope of a command; the flag says whether SIGHUP is wanted.
    pub signals: Arc<dyn Fn(bool) -> SignalScope + Send + Sync>,
    pub crontab: Arc<dyn crontab::CrontabParser>,
    pub uplink: uplink::UplinkFactory,
    pub validate: ExternalMain,
    pub next: ExternalMain,
}

impl App {
    /// The real process: stdio, the process environment, OS signals and the linked crates.
    pub fn system() -> App {
        App {
            stdout: Output::new(std::io::stdout()),
            stderr: Output::new(std::io::stderr()),
            stdin: Arc::new(Mutex::new(std::io::stdin())),
            env: Arc::new(|k| std::env::var(k).ok()),
            signals: Arc::new(SignalScope::system),
            crontab: integration::crontab_parser(),
            uplink: Arc::new(integration::new_uplink),
            validate: Arc::new(integration::validate_main),
            next: Arc::new(integration::next_main),
        }
    }

    /// Looks up an environment variable (empty values count as unset).
    pub fn getenv(&self, k: &str) -> Option<String> {
        (self.env)(k).filter(|v| !v.is_empty())
    }

    /// Writes to stdout.
    pub fn out(&self, s: &str) {
        let mut w = self.stdout.0.lock().unwrap_or_else(|p| p.into_inner());
        let _ = w.write_all(s.as_bytes());
        let _ = w.flush();
    }

    /// Writes to stderr.
    pub fn err(&self, s: &str) {
        let mut w = self.stderr.0.lock().unwrap_or_else(|p| p.into_inner());
        let _ = w.write_all(s.as_bytes());
        let _ = w.flush();
    }

    /// Prints `tick: msg` to stderr and returns exit code 1.
    pub fn errorf(&self, msg: &str) -> i32 {
        self.err(&format!("tick: {msg}\n"));
        1
    }

    /// The default journal path (`$TICK_JOURNAL`, `$XDG_STATE_HOME/tick/journal.db`, ...).
    pub fn journal_default(&self) -> PathBuf {
        tick_journal::default_path_with(&|k| self.getenv(k))
    }

    /// Lock files live next to the journal by default.
    pub fn lock_dir_default(&self) -> PathBuf {
        self.journal_default()
            .parent()
            .map(|p| p.join("locks"))
            .unwrap_or_else(|| PathBuf::from("locks"))
    }

    /// Parses `args` into `fs` (flags may follow positional arguments); errors print to stderr.
    pub fn parse_flags(&self, fs: &mut FlagSet, args: &[String]) -> Result<Vec<String>, FlagError> {
        let mut w = self.stderr.0.lock().unwrap_or_else(|p| p.into_inner());
        flags::parse_flags(fs, args, &mut *w)
    }

    /// Prints the usage of `fs` to stderr.
    pub fn usage(&self, fs: &FlagSet) {
        let mut w = self.stderr.0.lock().unwrap_or_else(|p| p.into_inner());
        let _ = fs.print_usage(&mut *w);
    }
}

/// Defines `--journal`.
pub fn journal_flag(fs: &mut FlagSet, app: &App) {
    fs.string(
        "journal",
        &app.journal_default().to_string_lossy(),
        &format!("journal database (env {})", tick_journal::ENV_PATH),
    );
}

/// One subcommand.
struct Command {
    name: &'static str,
    summary: &'static str,
    run: fn(&App, &[String]) -> i32,
}

const COMMANDS: &[Command] = &[
    Command {
        name: "doctor",
        summary: "diagnose \"works in my shell, not in cron\" for a command or job",
        run: cmd_doctor::cmd_doctor,
    },
    Command {
        name: "exec",
        summary: "run one command with retries, timeout, lock and logging (for crond users)",
        run: cmd_exec::cmd_exec,
    },
    Command {
        name: "logs",
        summary: "show recorded runs from the local journal",
        run: cmd_logs::cmd_logs,
    },
    Command {
        name: "next",
        summary: "show the next fire times of a schedule or of every entry in a crontab",
        run: run_next,
    },
    Command {
        name: "run",
        summary: "run crontabs as the cron daemon (replace mode)",
        run: cmd_run::cmd_run,
    },
    Command {
        name: "shadow",
        summary: "observe-only: inventory jobs and find missed runs from cron's logs",
        run: cmd_shadow::cmd_shadow,
    },
    Command {
        name: "status",
        summary: "last and next run of every job",
        run: cmd_status::cmd_status,
    },
    Command {
        name: "validate",
        summary: "check crontab files and print errors and warnings",
        run: run_validate,
    },
];

fn external(app: &App, f: &ExternalMain, args: &[String]) -> i32 {
    let (out, err, inp) = (app.stdout.clone(), app.stderr.clone(), app.stdin.clone());
    let mut o = out.0.lock().unwrap_or_else(|p| p.into_inner());
    let mut e = err.0.lock().unwrap_or_else(|p| p.into_inner());
    let mut i = inp.lock().unwrap_or_else(|p| p.into_inner());
    f(args, &mut *o, &mut *e, &mut *i)
}

fn run_validate(app: &App, args: &[String]) -> i32 {
    external(app, &app.validate, args)
}

fn run_next(app: &App, args: &[String]) -> i32 {
    external(app, &app.next, args)
}

/// Prints the command list.
pub fn usage(app: &App) {
    let mut s = String::from(
        "tick: crontab-compatible cron with retries, logs and alerts\n\nusage: tick <command> [args]\n\ncommands:\n",
    );
    for c in COMMANDS {
        s.push_str(&format!("  {:<10} {}\n", c.name, c.summary));
    }
    app.err(&s);
}

/// Dispatches to a subcommand and returns the exit code.
pub fn run_main(app: &App, args: &[String]) -> i32 {
    let Some(first) = args.first() else {
        usage(app);
        return 2;
    };
    if matches!(first.as_str(), "help" | "-h" | "-help" | "--help") {
        usage(app);
        return 0;
    }
    match COMMANDS.iter().find(|c| c.name == first) {
        Some(c) => (c.run)(app, &args[1..]),
        None => {
            app.err(&format!(
                "tick: unknown command {}\n\n",
                tick_assert::go::quote(first)
            ));
            usage(app);
            2
        }
    }
}

// ---- shared helpers ----

/// Accepts a duration back from now (`24h`, `7d`) or a local date/time.
pub fn parse_since(s: &str, now: Timestamp, tz: &TimeZone) -> Result<Option<Timestamp>, String> {
    if s.is_empty() {
        return Ok(None);
    }
    if let Ok(d) = tick_assert::parse_duration(s) {
        let n = i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
        return Ok(Some(tick_assert::go::add_nanos(now, -n)));
    }
    if let Ok(t) = s.parse::<Timestamp>()
        && s.contains('T')
    {
        return Ok(Some(t));
    }
    for fmt in ["%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(dt) = jiff::civil::DateTime::strptime(fmt, s)
            && let Ok(z) = dt.to_zoned(tz.clone())
        {
            return Ok(Some(z.timestamp()));
        }
    }
    if let Ok(d) = jiff::civil::Date::strptime("%Y-%m-%d", s)
        && let Ok(z) = d.to_zoned(tz.clone())
    {
        return Ok(Some(z.timestamp()));
    }
    Err(format!(
        "bad --since {}: use a duration (24h, 7d) or a date (2026-12-01)",
        tick_assert::go::quote(s)
    ))
}

/// Turns exec's argument vector into a command line for `sh -c`. A single argument is used as is
/// (it may be a shell snippet, as in a crontab); several are quoted.
pub fn shell_command(args: &[String]) -> String {
    if args.len() == 1 {
        return args[0].clone();
    }
    args.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Single-quotes `s` for sh unless it is made only of safe characters.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|r| r.is_ascii_alphanumeric() || "-_./=:,+@%".contains(r))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The snake_case name of a run status, as stored and printed.
pub fn status_str(s: tick_api::RunStatus) -> &'static str {
    use tick_api::RunStatus::*;
    match s {
        Started => "started",
        Succeeded => "succeeded",
        Failed => "failed",
        TimedOut => "timed_out",
        Skipped => "skipped",
        Observed => "observed",
    }
}

/// Formats `t` in the local zone with a strftime layout.
pub fn local_time(t: Timestamp, layout: &str) -> String {
    t.to_zoned(tick_cronexpr::local())
        .strftime(layout)
        .to_string()
}

#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod tests;
