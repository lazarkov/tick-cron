//! INTEGRATION POINTS: the only place where `tick-cli` calls crates that live outside this
//! worktree (`tick-crontab`, `tick-cronexpr`, `tick-uplink`). Each function below is a stub that
//! returns a "not linked yet" error; the merger replaces each body with the call named in its
//! doc comment and adds the crate to `Cargo.toml`. Nothing else in `tick-cli` needs to change.
use crate::crontab::{Compiled, CrontabFile, CrontabParser, Kind};
use crate::uplink::{Uplink, UplinkConfig};
use jiff::tz::TimeZone;
use std::io::{Read, Write};
use std::sync::Arc;

/// The message every stub returns.
pub const NOT_LINKED: &str = "not linked yet";

/// The crontab parser the commands use.
///
/// MERGE: return a parser whose `parse` calls
/// `tick_crontab::parse(data, path, tick_crontab::Kind::{User,System})` and maps the returned
/// `File{entries, env, diagnostics}` field by field into [`CrontabFile`] (Entry fields line, raw,
/// schedule, user, command, stdin, env, timezone, annotations, reboot), and whose `compile`
/// calls `tick_cronexpr::parse(expr, &Options{location: tz or local, seconds: ..})`, mapping the
/// `Reboot` variant/error to [`Compiled::Reboot`] and an `Expression` to
/// [`Compiled::Schedule`] via a `tick_scheduler::Schedule` impl that forwards to
/// `Expression::next`.
pub fn crontab_parser() -> Arc<dyn CrontabParser> {
    Arc::new(Unlinked)
}

struct Unlinked;

impl CrontabParser for Unlinked {
    fn parse(&self, _: &[u8], _: &str, _: Kind) -> Result<CrontabFile, String> {
        Err(format!("crontab parser {NOT_LINKED} (tick-crontab)"))
    }

    fn compile(&self, _: &str, _: Option<&TimeZone>) -> Result<Compiled, String> {
        Err(format!("schedule parser {NOT_LINKED} (tick-cronexpr)"))
    }
}

/// `tick validate [args]`.
///
/// MERGE: `tick_crontab::validate_main(args, stdout, stderr, stdin)`.
pub fn validate_main(
    _args: &[String],
    _stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    _stdin: &mut dyn Read,
) -> i32 {
    let _ = writeln!(stderr, "tick validate: {NOT_LINKED} (tick-crontab)");
    1
}

/// `tick next [args]`.
///
/// MERGE: `tick_crontab::next_main(args, stdout, stderr, stdin)`.
pub fn next_main(
    _args: &[String],
    _stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    _stdin: &mut dyn Read,
) -> i32 {
    let _ = writeln!(stderr, "tick next: {NOT_LINKED} (tick-crontab)");
    1
}

/// Creates the control-plane client for `--server`.
///
/// MERGE: build `tick_uplink::Client::new(tick_uplink::Config{url, host, token, spool_dir})`
/// (plus attempts/backoff from `cfg` if the client supports them) and wrap it in an [`Uplink`]
/// impl: `enqueue` → `Client::enqueue(RunEvent)`, `push_inventory` → `Client::push_inventory`
/// (its "spooled" error → `UplinkError::Spooled`), `run` → `Client::run(interval)` until the
/// context ends, `flush` → `Client::flush()`, `pending` → the spool's pending count.
pub fn new_uplink(_cfg: &UplinkConfig) -> Result<Arc<dyn Uplink>, String> {
    Err(format!("control-plane uplink {NOT_LINKED} (tick-uplink)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stubs_say_not_linked() {
        let p = crontab_parser();
        assert!(
            p.parse(b"", "x", Kind::User)
                .unwrap_err()
                .contains(NOT_LINKED)
        );
        assert!(
            p.compile("* * * * *", None)
                .err()
                .unwrap()
                .contains(NOT_LINKED)
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            validate_main(&[], &mut out, &mut err, &mut std::io::empty()),
            1
        );
        assert_eq!(next_main(&[], &mut out, &mut err, &mut std::io::empty()), 1);
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("tick next: not linked yet")
        );
        assert!(
            new_uplink(&UplinkConfig::default())
                .err()
                .unwrap()
                .contains(NOT_LINKED)
        );
    }
}
