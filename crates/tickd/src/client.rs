//! `tickd jobs|runs|alerts|audit`: a command-line client for a running tickd, and the queries
//! `tickd mcp` shares. It only reads (GET), so the read-only token is enough.
//!
//! Server and token: `--server URL` or `TICKD_URL` (default `http://127.0.0.1:8080`, tickd on
//! this machine); `--token-file FILE` or `TICKD_TOKEN_FILE`, else `TICKD_TOKEN`, else
//! `TICKD_READ_TOKEN` or `TICKD_ADMIN_TOKEN` (as set for tickd itself). Plain `http://` is
//! refused except to this machine, so a token never crosses the network in the clear.
use jiff::Timestamp;
use serde_json::Value;
use std::io::Write;
use std::time::Duration;
use tick_api::{Alert, AuditEntry, JobStatus, Run, RunStatus};

pub const USAGE: &str = "\
Usage: tickd <command> [options]   (without a command: run the server, see tickd -h)

Commands (they read from a running tickd):
  jobs   [--host H] [--problems]          every job with its last run, next run and alerts
  runs   JOB [--limit N] [--failed] [--output]
                                          a job's runs, newest first (JOB: name or ID)
  alerts [--all] [--job JOB]              open alerts (--all: resolved ones too)
  audit  [--host H] [--limit N]           schedule changes and token events
  mcp                                     serve these queries to an AI assistant (MCP, stdio)

Options for every command:
  --server URL        tickd's address ($TICKD_URL; default http://127.0.0.1:8080)
  --token-file FILE   file holding the token ($TICKD_TOKEN_FILE; or $TICKD_TOKEN,
                      $TICKD_READ_TOKEN, $TICKD_ADMIN_TOKEN). The read-only token is enough.
  --json              print tickd's JSON instead of a table
";

/// The commands this module handles (`tickd <command>`).
pub const COMMANDS: &[&str] = &["jobs", "runs", "alerts", "audit", "mcp", "help"];

/// A connection to tickd's query API.
pub struct Client {
    base: String,
    token: String,
    http: reqwest::Client,
}

/// Connection settings: flags over environment.
#[derive(Default, Debug)]
pub struct Conn {
    pub server: Option<String>,
    pub token_file: Option<String>,
}

fn is_local(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

impl Client {
    pub fn new(conn: &Conn, getenv: &dyn Fn(&str) -> Option<String>) -> Result<Client, String> {
        let nonempty = |k: &str| getenv(k).filter(|v| !v.trim().is_empty());
        let base = conn
            .server
            .clone()
            .or_else(|| nonempty("TICKD_URL"))
            .unwrap_or_else(|| "http://127.0.0.1:8080".into());
        let base = base.trim().trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&base).map_err(|e| format!("server {base:?}: {e}"))?;
        match url.scheme() {
            "https" => {}
            "http" if url.host_str().is_some_and(is_local) => {}
            "http" => {
                return Err(format!(
                    "server {base:?}: plain http is allowed only to this machine; use https://"
                ));
            }
            s => return Err(format!("server {base:?}: unsupported scheme {s:?}")),
        }
        let token = match conn
            .token_file
            .clone()
            .or_else(|| nonempty("TICKD_TOKEN_FILE"))
        {
            Some(f) => std::fs::read_to_string(&f)
                .map_err(|e| format!("token file {f:?}: {e}"))?
                .trim()
                .to_string(),
            None => ["TICKD_TOKEN", "TICKD_READ_TOKEN", "TICKD_ADMIN_TOKEN"]
                .iter()
                .find_map(|k| nonempty(k))
                .unwrap_or_default()
                .trim()
                .to_string(),
        };
        if token.is_empty() {
            return Err(
                "no token: set TICKD_TOKEN_FILE (or --token-file) to a file holding \
                        tickd's read-only or admin token"
                    .into(),
            );
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Client { base, token, http })
    }

    /// GET `path` (starting with `/v1/`) as JSON.
    pub async fn get(&self, path: &str) -> Result<Value, String> {
        let r = self
            .http
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("{}: {e}", self.base))?;
        let status = r.status();
        let body = r.text().await.map_err(|e| format!("{}: {e}", self.base))?;
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(v);
        }
        let msg = v
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| status.to_string());
        Err(match status.as_u16() {
            401 => format!("tickd refused the token: {msg}"),
            403 => format!("tickd: {msg}"),
            _ => format!("tickd: {msg} (HTTP {})", status.as_u16()),
        })
    }

    pub async fn jobs(&self) -> Result<Vec<JobStatus>, String> {
        typed(self.get("/v1/jobs").await?)
    }

    /// The job a user named: its ID, or a name (with `host` to pick among several hosts).
    pub async fn resolve(&self, job: &str, host: Option<&str>) -> Result<JobStatus, String> {
        let jobs = self.jobs().await?;
        if let Some(j) = jobs.iter().find(|j| j.spec.id == job) {
            return Ok(j.clone());
        }
        let hits: Vec<&JobStatus> = jobs
            .iter()
            .filter(|j| j.spec.name == job && host.is_none_or(|h| j.spec.host == h))
            .collect();
        match hits.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!(
                "no job named {job:?}{}",
                host.map(|h| format!(" on {h}")).unwrap_or_default()
            )),
            many => Err(format!(
                "{job:?} is on several hosts ({}): add --host, or give the job ID",
                many.iter()
                    .map(|j| j.spec.host.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    pub async fn runs(&self, id: &str, limit: usize) -> Result<Vec<Run>, String> {
        typed(
            self.get(&format!("/v1/jobs/{}/runs?limit={limit}", enc(id)))
                .await?,
        )
    }

    pub async fn alerts(&self, all: bool, job: Option<&str>) -> Result<Vec<Alert>, String> {
        let mut q = vec![];
        if !all {
            q.push("open=true".to_string());
        }
        if let Some(j) = job {
            q.push(format!("job={}", enc(j)));
        }
        let path = if q.is_empty() {
            "/v1/alerts".into()
        } else {
            format!("/v1/alerts?{}", q.join("&"))
        };
        typed(self.get(&path).await?)
    }

    pub async fn audit(&self, host: Option<&str>, limit: usize) -> Result<Vec<AuditEntry>, String> {
        let mut path = format!("/v1/audit?limit={limit}");
        if let Some(h) = host {
            path += &format!("&host={}", enc(h));
        }
        typed(self.get(&path).await?)
    }

    pub async fn routes(&self, id: &str) -> Result<Value, String> {
        self.get(&format!("/v1/jobs/{}/routes", enc(id))).await
    }
}

fn typed<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, String> {
    serde_json::from_value(v).map_err(|e| format!("unexpected answer from tickd: {e}"))
}

/// Percent-encodes a path segment or query value.
pub fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o += &format!("%{b:02X}");
        }
    }
    o
}

// ---- formatting ----

/// "12m ago", "in 3h", "2d ago".
pub fn rel(t: Timestamp, now: Timestamp) -> String {
    let secs = now.as_second() - t.as_second();
    let a = secs.unsigned_abs();
    let s = if a < 60 {
        format!("{a}s")
    } else if a < 3600 {
        format!("{}m", a / 60)
    } else if a < 48 * 3600 {
        format!("{}h", a / 3600)
    } else {
        format!("{}d", a / 86400)
    };
    if secs >= 0 {
        format!("{s} ago")
    } else {
        format!("in {s}")
    }
}

pub fn status_word(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Started => "running",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::TimedOut => "timed out",
        RunStatus::Skipped => "skipped",
        RunStatus::Observed => "observed",
    }
}

fn duration(r: &Run) -> String {
    let Some(f) = r.finished else {
        return "-".into();
    };
    let ms = (f.as_millisecond() - r.started.as_millisecond()).max(0);
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else if ms < 3_600_000 {
        format!("{}m{:02}s", ms / 60_000, (ms / 1000) % 60)
    } else {
        format!("{}h{:02}m", ms / 3_600_000, (ms / 60_000) % 60)
    }
}

/// A job needs attention: an open alert, or its last run did not succeed.
pub fn is_problem(j: &JobStatus) -> bool {
    !j.open_alerts.is_empty()
        || j.last_run
            .as_ref()
            .is_some_and(|r| matches!(r.status, RunStatus::Failed | RunStatus::TimedOut))
}

fn alert_kinds(j: &JobStatus) -> String {
    j.open_alerts
        .iter()
        .map(|k| match serde_json::to_value(k) {
            Ok(Value::String(s)) => s.replace('_', " "),
            _ => "?".into(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One line of terminal text: control characters (from job output or names) are escaped.
fn clean(s: &str, max: usize) -> String {
    let mut o = String::new();
    for c in s.trim().chars() {
        if o.chars().count() >= max {
            o.push('…');
            break;
        }
        match c {
            '\n' | '\r' | '\t' => o.push(' '),
            c if c.is_control() => o += &c.escape_default().to_string(),
            c => o.push(c),
        }
    }
    o
}

/// Left-aligned columns, two spaces apart; the last column is not padded.
fn table(out: &mut dyn Write, head: &[&str], rows: &[Vec<String>]) -> std::io::Result<()> {
    let n = head.len();
    let mut w: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<String>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            if i + 1 < n {
                s += &format!("{c:<width$}  ", width = w[i]);
            } else {
                s += c;
            }
        }
        s.trim_end().to_string()
    };
    writeln!(
        out,
        "{}",
        line(head.iter().map(|s| s.to_string()).collect())
    )?;
    for r in rows {
        writeln!(out, "{}", line(r.clone()))?;
    }
    Ok(())
}

// ---- commands ----

#[derive(Default, Debug)]
pub struct Opts {
    pub conn: Conn,
    pub json: bool,
    pub host: Option<String>,
    pub job: Option<String>,
    pub limit: Option<usize>,
    pub problems: bool,
    pub failed: bool,
    pub output: bool,
    pub all: bool,
    pub positional: Vec<String>,
}

pub fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) if a.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (a.clone(), None),
        };
        let mut val = || -> Result<String, String> {
            inline
                .clone()
                .or_else(|| it.next().cloned())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match name.trim_start_matches('-') {
            _ if !a.starts_with('-') => o.positional.push(a.clone()),
            "server" => o.conn.server = Some(val()?),
            "token-file" => o.conn.token_file = Some(val()?),
            "host" => o.host = Some(val()?),
            "job" => o.job = Some(val()?),
            "limit" | "n" => {
                let v = val()?;
                o.limit = Some(
                    v.parse()
                        .map_err(|_| format!("--limit {v:?}: not a number"))?,
                );
            }
            "json" => o.json = true,
            "problems" => o.problems = true,
            "failed" => o.failed = true,
            "output" => o.output = true,
            "all" => o.all = true,
            _ => return Err(format!("unknown option {a}")),
        }
    }
    Ok(o)
}

fn json_out(out: &mut dyn Write, v: &impl serde::Serialize) -> Result<(), String> {
    let s = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    writeln!(out, "{s}").map_err(|e| e.to_string())
}

/// Runs `tickd <cmd>` (except `mcp`), writing to `out`. `now` drives the relative times.
pub async fn command(
    cmd: &str,
    o: &Opts,
    c: &Client,
    now: Timestamp,
    out: &mut dyn Write,
) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    match cmd {
        "jobs" => {
            let mut jobs = c.jobs().await?;
            jobs.retain(|j| o.host.as_deref().is_none_or(|h| j.spec.host == h));
            if o.problems {
                jobs.retain(is_problem);
            }
            jobs.sort_by(|a, b| (&a.spec.host, &a.spec.name).cmp(&(&b.spec.host, &b.spec.name)));
            if o.json {
                return json_out(out, &jobs);
            }
            if jobs.is_empty() {
                writeln!(
                    out,
                    "{}",
                    if o.problems { "no problems" } else { "no jobs" }
                )
                .map_err(io)?;
                return Ok(());
            }
            let rows: Vec<Vec<String>> = jobs
                .iter()
                .map(|j| {
                    let last = j.last_run.as_ref().map_or("never".into(), |r| {
                        format!("{} {}", rel(r.started, now), status_word(r.status))
                    });
                    vec![
                        j.spec.host.clone(),
                        clean(&j.spec.name, 40),
                        clean(&j.spec.schedule, 20),
                        last,
                        j.next_expected.map_or("-".into(), |t| rel(t, now)),
                        if j.open_alerts.is_empty() {
                            "-".into()
                        } else {
                            alert_kinds(j)
                        },
                    ]
                })
                .collect();
            table(
                out,
                &["HOST", "JOB", "SCHEDULE", "LAST RUN", "NEXT", "OPEN ALERTS"],
                &rows,
            )
            .map_err(io)?;
            let p = jobs.iter().filter(|j| is_problem(j)).count();
            if !o.problems && p > 0 {
                writeln!(
                    out,
                    "\n{p} of {} jobs need attention (tickd jobs --problems)",
                    jobs.len()
                )
                .map_err(io)?;
            }
            Ok(())
        }
        "runs" => {
            let name = match (o.positional.first(), &o.job) {
                (Some(n), _) | (None, Some(n)) => n.clone(),
                _ => return Err("runs needs a job: tickd runs JOB".into()),
            };
            let job = c.resolve(&name, o.host.as_deref()).await?;
            let mut runs = c
                .runs(&job.spec.id, o.limit.unwrap_or(20).clamp(1, 1000))
                .await?;
            if o.failed {
                runs.retain(|r| matches!(r.status, RunStatus::Failed | RunStatus::TimedOut));
            }
            if o.json {
                return json_out(out, &runs);
            }
            writeln!(
                out,
                "{} on {}  ({}  {})\n",
                job.spec.name,
                job.spec.host,
                job.spec.schedule,
                clean(&job.spec.command, 80)
            )
            .map_err(io)?;
            if runs.is_empty() {
                writeln!(out, "no runs").map_err(io)?;
                return Ok(());
            }
            let rows: Vec<Vec<String>> = runs
                .iter()
                .map(|r| {
                    let mut st = status_word(r.status).to_string();
                    if r.attempt > 1 {
                        st += &format!(" (attempt {})", r.attempt);
                    }
                    let started = r
                        .started
                        .to_zoned(jiff::tz::TimeZone::UTC)
                        .strftime("%Y-%m-%d %H:%M:%S")
                        .to_string();
                    vec![
                        started,
                        st,
                        if r.finished.is_some() {
                            r.exit_code.to_string()
                        } else {
                            "-".into()
                        },
                        duration(r),
                        clean(&r.reason, 70),
                    ]
                })
                .collect();
            table(
                out,
                &["STARTED (UTC)", "STATUS", "EXIT", "DURATION", "DETAIL"],
                &rows,
            )
            .map_err(io)?;
            if o.output {
                for r in &runs {
                    for (label, text) in [("stdout", &r.stdout_tail), ("stderr", &r.stderr_tail)] {
                        if !text.trim().is_empty() {
                            writeln!(
                                out,
                                "\n{} {label}:",
                                r.started
                                    .to_zoned(jiff::tz::TimeZone::UTC)
                                    .strftime("%Y-%m-%d %H:%M:%S")
                            )
                            .map_err(io)?;
                            for l in text.trim_end().lines() {
                                writeln!(out, "  {}", clean(l, 500)).map_err(io)?;
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        "alerts" => {
            let job = match &o.job {
                Some(j) => Some(c.resolve(j, o.host.as_deref()).await?.spec.id),
                None => None,
            };
            let alerts = c.alerts(o.all, job.as_deref()).await?;
            if o.json {
                return json_out(out, &alerts);
            }
            if alerts.is_empty() {
                writeln!(
                    out,
                    "{}",
                    if o.all { "no alerts" } else { "no open alerts" }
                )
                .map_err(io)?;
                return Ok(());
            }
            let names: std::collections::HashMap<String, (String, String)> = c
                .jobs()
                .await?
                .into_iter()
                .map(|j| (j.spec.id.clone(), (j.spec.host, j.spec.name)))
                .collect();
            let rows: Vec<Vec<String>> = alerts
                .iter()
                .map(|a| {
                    let (h, n) = names
                        .get(&a.job_id)
                        .cloned()
                        .unwrap_or_else(|| ("-".into(), a.job_id.clone()));
                    let kind = match serde_json::to_value(a.kind) {
                        Ok(Value::String(s)) => s.replace('_', " "),
                        _ => "?".into(),
                    };
                    vec![
                        rel(a.opened, now),
                        h,
                        clean(&n, 40),
                        kind,
                        a.resolved
                            .map_or("open".into(), |t| format!("resolved {}", rel(t, now))),
                        clean(&a.message, 90),
                    ]
                })
                .collect();
            table(
                out,
                &["OPENED", "HOST", "JOB", "KIND", "STATE", "MESSAGE"],
                &rows,
            )
            .map_err(io)
        }
        "audit" => {
            let entries = c
                .audit(o.host.as_deref(), o.limit.unwrap_or(50).clamp(1, 1000))
                .await?;
            if o.json {
                return json_out(out, &entries);
            }
            if entries.is_empty() {
                writeln!(out, "no audit entries").map_err(io)?;
                return Ok(());
            }
            let rows: Vec<Vec<String>> = entries
                .iter()
                .map(|e| {
                    vec![
                        rel(e.at, now),
                        e.host.clone(),
                        e.actor.clone(),
                        e.action.clone(),
                        clean(&e.message, 100),
                    ]
                })
                .collect();
            table(out, &["WHEN", "HOST", "BY", "ACTION", "MESSAGE"], &rows).map_err(io)
        }
        _ => Err(format!("unknown command {cmd:?}")),
    }
}

/// `tickd <cmd> ...` from `main`: the process exit code.
pub fn main(cmd: &str, args: &[String]) -> i32 {
    if cmd == "help" || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return 0;
    }
    let o = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("tickd {cmd}: {e}\n\n{USAGE}");
            return 2;
        }
    };
    let getenv = |k: &str| std::env::var(k).ok();
    let c = match Client::new(&o.conn, &getenv) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tickd {cmd}: {e}");
            return 2;
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("tickd: runtime: {e}");
            return 1;
        }
    };
    let res = if cmd == "mcp" {
        rt.block_on(crate::mcp::serve(
            &c,
            tokio::io::stdin(),
            tokio::io::stdout(),
        ))
    } else {
        let mut out = std::io::stdout().lock();
        rt.block_on(command(cmd, &o, &c, Timestamp::now(), &mut out))
    };
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("tickd {cmd}: {e}");
            1
        }
    }
}
