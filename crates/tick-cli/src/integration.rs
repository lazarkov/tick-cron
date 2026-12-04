//! The links from the agent commands to `tick-crontab`, `tick-cronexpr` and `tick-uplink`:
//! the real [`CrontabParser`], `tick validate` / `tick next`, and the control-plane client
//! behind the [`Uplink`] trait.
use crate::crontab::{Compiled, CrontabFile, CrontabParser, Diagnostic, Entry, Kind, Severity};
use crate::uplink::{Uplink, UplinkConfig, UplinkError};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;
use tick_api::{JobSpec, RunEvent};
use tick_executor::Context;
use tick_uplink::{BlockingClient, CancellationToken};

/// The crontab parser the commands use: `tick_crontab::parse` and `tick_cronexpr::parse`.
pub fn crontab_parser() -> Arc<dyn CrontabParser> {
    Arc::new(RealParser)
}

struct RealParser;

impl CrontabParser for RealParser {
    fn parse(&self, data: &[u8], path: &str, kind: Kind) -> Result<CrontabFile, String> {
        let kind = match kind {
            Kind::User => tick_crontab::Kind::User,
            Kind::System => tick_crontab::Kind::System,
        };
        let f = tick_crontab::parse(data, path, kind);
        if let Some(e) = f.read_error {
            return Err(format!("read {path}: {e}"));
        }
        Ok(CrontabFile {
            entries: f
                .entries
                .into_iter()
                .map(|e| Entry {
                    line: e.line,
                    raw: e.raw,
                    schedule: e.schedule,
                    user: e.user,
                    command: e.command,
                    stdin: e.stdin,
                    env: e.env,
                    timezone: e.timezone,
                    annotations: e.annotations.unwrap_or_default(),
                    reboot: e.reboot,
                })
                .collect(),
            env: f.env,
            diagnostics: f
                .diagnostics
                .into_iter()
                .map(|d| Diagnostic {
                    line: d.line,
                    severity: match d.severity {
                        tick_crontab::Severity::Warning => Severity::Warning,
                        tick_crontab::Severity::Error => Severity::Error,
                    },
                    message: d.message,
                })
                .collect(),
        })
    }

    fn compile(&self, schedule: &str, tz: Option<&TimeZone>) -> Result<Compiled, String> {
        let opts = tick_cronexpr::Options {
            location: tz.cloned().unwrap_or_else(tick_cronexpr::local),
            ..tick_cronexpr::Options::default()
        };
        match tick_cronexpr::parse(schedule, &opts) {
            Ok(expr) => Ok(Compiled::Schedule(Arc::new(CronSchedule(expr)))),
            Err(e) if e.is_reboot() => Ok(Compiled::Reboot),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// A `tick_cronexpr::Expression` as a scheduler schedule.
struct CronSchedule(tick_cronexpr::Expression);

impl tick_scheduler::Schedule for CronSchedule {
    fn next(&self, after: Timestamp) -> Option<Timestamp> {
        self.0.next(after)
    }
}

/// `tick validate [args]`.
pub fn validate_main(
    args: &[String],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stdin: &mut dyn Read,
) -> i32 {
    tick_crontab::validate_main(args, stdout, stderr, stdin)
}

/// `tick next [args]`, starting now unless `--from` is given.
pub fn next_main(
    args: &[String],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    _stdin: &mut dyn Read,
) -> i32 {
    tick_crontab::next_main(args, stdout, stderr, Timestamp::now())
}

/// Creates the control-plane client for `--server`.
pub fn new_uplink(cfg: &UplinkConfig) -> Result<Arc<dyn Uplink>, String> {
    let c = BlockingClient::new(tick_uplink::Config {
        url: cfg.url.clone(),
        host: cfg.host.clone(),
        token: cfg.token.clone(),
        spool_dir: cfg.spool_dir.clone(),
        attempts: cfg.attempts as usize,
        base_backoff: cfg.base_backoff,
        max_backoff: cfg.max_backoff,
        ..tick_uplink::Config::default()
    })
    .map_err(|e| e.to_string())?;
    Ok(Arc::new(ClientUplink(c)))
}

/// [`Uplink`] over the blocking `tick-uplink` client.
struct ClientUplink(BlockingClient);

fn map_err(e: tick_uplink::Error) -> UplinkError {
    if e.is_spooled() {
        UplinkError::Spooled(e.to_string())
    } else {
        UplinkError::Other(e.to_string())
    }
}

/// A token canceled when `ctx` ends, for as long as the returned guard lives.
fn token_for(ctx: &Context) -> (CancellationToken, crossbeam_channel::Sender<()>) {
    let token = CancellationToken::new();
    let (guard, stop) = crossbeam_channel::bounded::<()>(0);
    if ctx.is_done() {
        token.cancel();
    } else {
        let (done, t) = (ctx.done(), token.clone());
        std::thread::spawn(move || {
            crossbeam_channel::select! {
                recv(done) -> _ => t.cancel(),
                recv(stop) -> _ => {}
            }
        });
    }
    (token, guard)
}

impl Uplink for ClientUplink {
    fn enqueue(&self, ev: RunEvent) {
        self.0.enqueue(ev);
    }

    fn push_inventory(&self, ctx: &Context, jobs: &[JobSpec]) -> Result<(), UplinkError> {
        let (token, _guard) = token_for(ctx);
        self.0
            .push_inventory_cancellable(jobs.to_vec(), &token)
            .map_err(map_err)
    }

    fn run(&self, ctx: &Context, every: Duration) {
        let (token, _guard) = token_for(ctx);
        self.0.run(every, token);
    }

    fn flush(&self, ctx: &Context) -> Result<(), UplinkError> {
        let (token, _guard) = token_for(ctx);
        self.0.flush_cancellable(&token).map_err(map_err)
    }

    fn pending(&self) -> Result<usize, String> {
        self.0.pending().map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn parser_maps_entries_and_diagnostics() {
        let p = crontab_parser();
        let f = p
            .parse(
                b"MAILTO=ops\nCRON_TZ=UTC\n# tick: name=nightly retries=2\n0 3 * * * backup %in%put\n@reboot boot\nbogus line\n",
                "/tmp/x",
                Kind::User,
            )
            .unwrap();
        assert_eq!(f.env.get("MAILTO").map(String::as_str), Some("ops"));
        assert_eq!(f.entries.len(), 2);
        let e = &f.entries[0];
        assert_eq!(
            (
                e.line,
                e.schedule.as_str(),
                e.command.as_str(),
                e.stdin.as_str()
            ),
            (4, "0 3 * * *", "backup ", "in\nput")
        );
        assert_eq!(e.timezone, "UTC");
        assert_eq!(e.annotations["name"], "nightly");
        assert!(f.entries[1].reboot && f.entries[1].annotations.is_empty());
        assert!(
            f.diagnostics
                .iter()
                .any(|d| d.line == 6 && d.severity == Severity::Error),
            "{:?}",
            f.diagnostics
        );
        let f = p
            .parse(b"0 3 * * * root run\n", "/etc/crontab", Kind::System)
            .unwrap();
        assert_eq!(f.entries[0].user, "root");
        let f = p
            .parse(b"# tick: frobnicate=1\n* * * * * x\n", "x", Kind::User)
            .unwrap();
        assert_eq!(f.diagnostics[0].severity, Severity::Warning);
    }

    #[test]
    fn compile_uses_cronexpr() {
        let p = crontab_parser();
        let Compiled::Schedule(s) = p.compile("0 2 * * *", Some(&TimeZone::UTC)).unwrap() else {
            panic!("not a schedule")
        };
        assert_eq!(
            s.next(ts("2026-03-01T03:00:00Z")),
            Some(ts("2026-03-02T02:00:00Z"))
        );
        let berlin = TimeZone::get("Europe/Berlin").unwrap();
        let Compiled::Schedule(s) = p.compile("0 2 * * *", Some(&berlin)).unwrap() else {
            panic!("not a schedule")
        };
        assert_eq!(
            s.next(ts("2026-03-01T03:00:00Z")),
            Some(ts("2026-03-02T01:00:00Z"))
        );
        assert!(matches!(p.compile("@reboot", None), Ok(Compiled::Reboot)));
        assert!(p.compile("0 2 * * *", None).is_ok());
        let err = p.compile("61 * * * *", None).err().unwrap();
        assert!(err.contains("61"), "{err}");
    }

    #[test]
    fn validate_and_next_are_linked() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut stdin = std::io::Cursor::new(b"* * * * * true\n".to_vec());
        assert_eq!(validate_main(&[], &mut out, &mut err, &mut stdin), 0);
        let args: Vec<String> = ["-n", "2", "--tz", "UTC", "--from", "2026-03-01T00:00:00Z"]
            .iter()
            .map(|s| s.to_string())
            .chain(["0 * * * *".to_string()])
            .collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            next_main(&args, &mut out, &mut err, &mut std::io::empty()),
            0,
            "{}",
            String::from_utf8_lossy(&err)
        );
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out,
            "2026-03-01 01:00:00 +00:00 UTC Sun\n2026-03-01 02:00:00 +00:00 UTC Sun\n"
        );
    }

    #[test]
    fn uplink_rejects_bad_config_and_spools_when_unreachable() {
        let err = new_uplink(&UplinkConfig::default()).err().unwrap();
        assert!(err.contains("uplink"), "{err}");

        let dir = tempfile::tempdir().unwrap();
        // A port that was just free: nothing listens there.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let up = new_uplink(&UplinkConfig {
            url: format!("http://{addr}"),
            host: "web1".into(),
            token: "tkh_x".into(),
            spool_dir: dir.path().join("spool"),
            attempts: 1,
            base_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(1),
        })
        .unwrap();
        let ctx = Context::new();
        let job = JobSpec {
            id: "web1:a".into(),
            host: "web1".into(),
            schedule: "* * * * *".into(),
            ..JobSpec::default()
        };
        assert!(matches!(
            up.push_inventory(&ctx, std::slice::from_ref(&job)),
            Err(UplinkError::Spooled(_))
        ));
        assert!(dir.path().join("spool/inventory.json").exists());
        up.enqueue(RunEvent {
            run: serde_json::from_str(
                r#"{"id":"r1","job_id":"web1:a","host":"web1","status":"started"}"#,
            )
            .unwrap(),
        });
        assert!(matches!(up.flush(&ctx), Err(UplinkError::Spooled(_))));
        assert_eq!(up.pending().unwrap(), 1);

        // A canceled context ends the loop and gives up on delivery right away.
        let done = Context::canceled();
        up.run(&done, Duration::from_millis(5));
        assert!(up.flush(&done).is_err());
        let ctx = Context::new();
        let c2 = ctx.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            c2.cancel();
        });
        up.run(&ctx, Duration::from_millis(5));
        h.join().unwrap();
        assert_eq!(up.pending().unwrap(), 1);
    }
}
