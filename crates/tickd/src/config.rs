//! Command-line flags in Go `flag` syntax (`-name value`, `-name=value`, `--name`), each with a
//! `TICKD_*` environment fallback. Secrets (SMTP password, PagerDuty routing key) have no flag:
//! they come from an environment variable or a file, so they never appear in `ps`. The same
//! holds for the `-destinations` file: it names secrets by `*_file` / `*_env` reference only
//! (see [`tick_controlplane::destinations`]).
use jiff::SignedDuration;
use std::time::Duration;
use tick_controlplane::duration::parse_go_duration;
use tick_controlplane::{Destinations, SmtpSecurity};

/// A secret value; `Debug` does not print it.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "\"\""
        } else {
            "<redacted>"
        })
    }
}

impl Secret {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// SMTP settings (`host` empty = email alerts off).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Smtp {
    pub host: String,
    /// 0 = the default port of `security`.
    pub port: u16,
    pub security: SmtpSecurity,
    pub username: String,
    pub password: Secret,
    pub from: String,
    pub to: Vec<String>,
    /// `-smtp-ca-file`: extra trusted CA certificates (PEM).
    pub ca_file: String,
    pub ca_pem: Vec<u8>,
}

/// PagerDuty settings (`routing_key` empty = PagerDuty off).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PagerDuty {
    pub routing_key: Secret,
    /// "" = the public Events API v2 endpoint.
    pub url: String,
}

/// tickd's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub listen: String,
    pub db: String,
    pub admin_token: String,
    pub read_token: String,
    pub webhook_url: String,
    pub slack_url: String,
    pub slack_channel: String,
    pub alert_default: String,
    pub eval_interval: Duration,
    pub grace: SignedDuration,
    pub default_tz: String,
    pub max_body_bytes: usize,
    /// Base URL of this tickd as users reach it, for links in alerts ("" = no links).
    pub public_url: String,
    pub smtp: Smtp,
    pub pagerduty: PagerDuty,
    /// `-destinations`: the file, and the named destinations it defines.
    pub destinations_file: String,
    pub destinations: Destinations,
    /// `-header-timeout`: time a client has to send a request's headers (also bounds idle
    /// keep-alive connections).
    pub header_timeout: Duration,
    /// `-request-timeout`: time to read the body and answer one request.
    pub request_timeout: Duration,
    /// `-max-connections`: open client connections; more wait to be accepted.
    pub max_connections: usize,
    /// `-max-connections-per-ip`: open connections per client address (IPv6 per /64);
    /// more are closed at once (`usize::MAX` when the flag is 0: unlimited).
    pub max_connections_per_ip: usize,
    /// `-run-retention`: runs older than this are deleted, except each job's newest
    /// (`Duration::ZERO`: kept forever).
    pub run_retention: Duration,
    /// `-max-runs-per-job` (`usize::MAX` when the flag is 0: unlimited).
    pub max_runs_per_job: usize,
    /// `-max-runs-per-host`: runs kept per host namespace, oldest deleted first but never a
    /// job's newest (`usize::MAX` when the flag is 0: unlimited).
    pub max_runs_per_host: usize,
    /// `-max-unregistered-jobs`: job IDs per host with runs but not in its inventory.
    pub max_unregistered_jobs: usize,
}

/// A flag problem, or a request for help.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// `-h` / `-help`: the usage text.
    #[error("help requested")]
    Help(String),
    #[error("{0}")]
    Invalid(String),
}

struct Flag {
    name: &'static str,
    env: &'static str,
    default: &'static str,
    help: &'static str,
}

const FLAGS: &[Flag] = &[
    Flag {
        name: "listen",
        env: "TICKD_LISTEN",
        default: ":8080",
        help: "listen address",
    },
    Flag {
        name: "db",
        env: "TICKD_DB",
        default: "tickd.db",
        help: "SQLite database path",
    },
    Flag {
        name: "admin-token",
        env: "TICKD_ADMIN_TOKEN",
        default: "",
        help: "admin bearer token; empty disables admin endpoints",
    },
    Flag {
        name: "read-token",
        env: "TICKD_READ_TOKEN",
        default: "",
        help: "read-only bearer token for the queries (web UI, tickd jobs, tickd mcp); it cannot report runs or manage tokens; empty disables it",
    },
    Flag {
        name: "webhook-url",
        env: "TICKD_WEBHOOK_URL",
        default: "",
        help: "generic JSON webhook for alerts",
    },
    Flag {
        name: "slack-webhook-url",
        env: "TICKD_SLACK_WEBHOOK_URL",
        default: "",
        help: "Slack-compatible incoming webhook",
    },
    Flag {
        name: "slack-channel",
        env: "TICKD_SLACK_CHANNEL",
        default: "",
        help: "default Slack channel, e.g. #ops",
    },
    Flag {
        name: "alert-default",
        env: "TICKD_ALERT_DEFAULT",
        default: "",
        help: "routes for jobs without alert=, e.g. \"webhook,slack\"; default: every configured destination",
    },
    Flag {
        name: "eval-interval",
        env: "TICKD_EVAL_INTERVAL",
        default: "30s",
        help: "how often to check for missed and too-long runs",
    },
    Flag {
        name: "grace",
        env: "TICKD_GRACE",
        default: "5m",
        help: "default missed-run grace period",
    },
    Flag {
        name: "default-tz",
        env: "TICKD_DEFAULT_TZ",
        default: "UTC",
        help: "IANA zone for jobs that report no timezone",
    },
    Flag {
        name: "max-body",
        env: "TICKD_MAX_BODY",
        default: "4194304",
        help: "maximum request body in bytes",
    },
    Flag {
        name: "public-url",
        env: "TICKD_PUBLIC_URL",
        default: "",
        help: "URL users reach tickd at, e.g. https://tickd.example.com; adds web UI links to alerts",
    },
    Flag {
        name: "smtp-host",
        env: "TICKD_SMTP_HOST",
        default: "",
        help: "SMTP server for email alerts; empty disables email",
    },
    Flag {
        name: "smtp-port",
        env: "TICKD_SMTP_PORT",
        default: "",
        help: "SMTP port; default 587 (starttls), 465 (tls) or 25 (plain)",
    },
    Flag {
        name: "smtp-tls",
        env: "TICKD_SMTP_TLS",
        default: "starttls",
        help: "SMTP security: starttls (required, never falls back), tls (implicit, port 465) or plain",
    },
    Flag {
        name: "smtp-username",
        env: "TICKD_SMTP_USERNAME",
        default: "",
        help: "SMTP auth user; the password comes from $TICKD_SMTP_PASSWORD or -smtp-password-file",
    },
    Flag {
        name: "smtp-password-file",
        env: "TICKD_SMTP_PASSWORD_FILE",
        default: "",
        help: "file holding the SMTP password (overrides $TICKD_SMTP_PASSWORD)",
    },
    Flag {
        name: "smtp-from",
        env: "TICKD_SMTP_FROM",
        default: "",
        help: "sender, e.g. \"tickd <tickd@example.com>\"",
    },
    Flag {
        name: "smtp-to",
        env: "TICKD_SMTP_TO",
        default: "",
        help: "comma-separated recipients of the `email` route (optional when -destinations defines email lists)",
    },
    Flag {
        name: "smtp-ca-file",
        env: "TICKD_SMTP_CA_FILE",
        default: "",
        help: "PEM CA certificates trusted for the SMTP server in addition to the public roots, e.g. for a private relay",
    },
    Flag {
        name: "pagerduty-routing-key-file",
        env: "TICKD_PAGERDUTY_ROUTING_KEY_FILE",
        default: "",
        help: "file holding the PagerDuty Events API v2 routing key (overrides $TICKD_PAGERDUTY_ROUTING_KEY)",
    },
    Flag {
        name: "pagerduty-url",
        env: "TICKD_PAGERDUTY_URL",
        default: "",
        help: "PagerDuty events endpoint; default https://events.pagerduty.com/v2/enqueue",
    },
    Flag {
        name: "destinations",
        env: "TICKD_DESTINATIONS",
        default: "",
        help: "TOML file of named alert destinations ([email.NAME], [pagerduty.NAME], [webhook.NAME], [slack.NAME]) for alert=KIND:NAME",
    },
    Flag {
        name: "header-timeout",
        env: "TICKD_HEADER_TIMEOUT",
        default: "10s",
        help: "time a client has to send request headers; also closes idle keep-alive connections",
    },
    Flag {
        name: "request-timeout",
        env: "TICKD_REQUEST_TIMEOUT",
        default: "60s",
        help: "time to receive a request body and answer it (408 after that)",
    },
    Flag {
        name: "max-connections",
        env: "TICKD_MAX_CONNECTIONS",
        default: "1024",
        help: "open client connections at most; further clients wait to be accepted",
    },
    Flag {
        name: "max-connections-per-ip",
        env: "TICKD_MAX_CONNECTIONS_PER_IP",
        default: "64",
        help: "open connections per client address (IPv6: per /64); more are closed at once. Behind a reverse proxy every client has the proxy's address: raise this or set 0 and limit at the proxy; 0 means no limit",
    },
    Flag {
        name: "run-retention",
        env: "TICKD_RUN_RETENTION",
        default: "2160h",
        help: "delete runs older than this (checked hourly; each job's newest run is kept); 0 keeps them forever",
    },
    Flag {
        name: "max-runs-per-job",
        env: "TICKD_MAX_RUNS_PER_JOB",
        default: "1000",
        help: "runs kept per job, the oldest are deleted; 0 means no limit",
    },
    Flag {
        name: "max-runs-per-host",
        env: "TICKD_MAX_RUNS_PER_HOST",
        default: "100000",
        help: "runs kept per host (all its jobs); past it the oldest are deleted, down to 99%, never a job's newest; 0 means no limit",
    },
    Flag {
        name: "max-unregistered-jobs",
        env: "TICKD_MAX_UNREGISTERED_JOBS",
        default: "100",
        help: "job IDs per host that may have runs without being in its inventory (tick exec); runs for more are ignored",
    },
];

/// Secrets read only from the environment (or the file flag named next to them).
const SECRET_ENV: &[(&str, &str)] = &[
    (
        "TICKD_SMTP_PASSWORD",
        "SMTP password (or -smtp-password-file)",
    ),
    (
        "TICKD_PAGERDUTY_ROUTING_KEY",
        "PagerDuty routing key (or -pagerduty-routing-key-file)",
    ),
];

/// The usage text.
pub fn usage() -> String {
    let mut s = String::from("Usage of tickd:\n");
    for f in FLAGS {
        let def = if f.default.is_empty() {
            String::new()
        } else {
            format!(" (default {:?})", f.default)
        };
        s += &format!("  -{} value\n    \t{}{def} (${})\n", f.name, f.help, f.env);
    }
    s += "Environment only (no flag, so secrets stay out of argv):\n";
    for (env, help) in SECRET_ENV {
        s += &format!("  ${env}\n    \t{help}\n");
    }
    s += "Client commands (query a running tickd): tickd jobs | runs JOB | alerts | audit | mcp; see tickd help\n";
    s
}

/// A secret from `file` (if set) or the environment variable `env`; surrounding whitespace
/// (such as the trailing newline of a file) is dropped.
fn secret(
    file_flag: &str,
    file: &str,
    env: &str,
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Result<Secret, ConfigError> {
    if !file.is_empty() {
        return std::fs::read_to_string(file)
            .map(|s| Secret(s.trim().to_string()))
            .map_err(|e| invalid(format!("-{file_flag} {file:?}: {e}")));
    }
    Ok(Secret(getenv(env).unwrap_or_default().trim().to_string()))
}

fn invalid(msg: String) -> ConfigError {
    ConfigError::Invalid(msg)
}

/// Parses flags over environment values over defaults. Invalid environment durations fall
/// back to the default (as in Go); invalid flag values are errors.
pub fn parse_config(
    args: &[String],
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Result<Config, ConfigError> {
    let mut vals: Vec<String> = FLAGS
        .iter()
        .map(|f| {
            getenv(f.env)
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| f.default.to_string())
        })
        .collect();
    // Environment durations that do not parse are ignored.
    for (i, f) in FLAGS.iter().enumerate() {
        if matches!(
            f.name,
            "eval-interval" | "grace" | "header-timeout" | "request-timeout" | "run-retention"
        ) && parse_go_duration(&vals[i]).is_err()
        {
            vals[i] = f.default.to_string();
        }
    }
    let mut it = args.iter();
    let mut rest: Vec<&String> = Vec::new();
    while let Some(a) = it.next() {
        if a == "--" {
            rest.extend(it.by_ref());
            break;
        }
        let Some(body) = a
            .strip_prefix("--")
            .or_else(|| a.strip_prefix('-'))
            .filter(|b| !b.is_empty() && a != "-")
        else {
            rest.push(a);
            rest.extend(it.by_ref());
            break;
        };
        let (name, inline) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (body, None),
        };
        if name == "h" || name == "help" {
            return Err(ConfigError::Help(usage()));
        }
        let idx = FLAGS
            .iter()
            .position(|f| f.name == name)
            .ok_or_else(|| invalid(format!("flag provided but not defined: -{name}")))?;
        let v = match inline {
            Some(v) => v,
            None => it
                .next()
                .cloned()
                .ok_or_else(|| invalid(format!("flag needs an argument: -{name}")))?,
        };
        vals[idx] = v;
    }
    if !rest.is_empty() {
        return Err(invalid(format!("unexpected arguments: {rest:?}")));
    }
    let get = |name: &str| {
        vals[FLAGS
            .iter()
            .position(|f| f.name == name)
            .unwrap_or_default()]
        .clone()
    };
    let dur = |name: &str| {
        let v = get(name);
        parse_go_duration(&v)
            .map_err(|e| invalid(format!("invalid value {v:?} for flag -{name}: {e}")))
    };
    let eval = dur("eval-interval")?;
    let grace = dur("grace")?;
    if !eval.is_positive() || !grace.is_positive() {
        return Err(invalid("-eval-interval and -grace must be positive".into()));
    }
    let header_timeout = dur("header-timeout")?;
    let request_timeout = dur("request-timeout")?;
    if !header_timeout.is_positive() || !request_timeout.is_positive() {
        return Err(invalid(
            "-header-timeout and -request-timeout must be positive".into(),
        ));
    }
    let run_retention = dur("run-retention")?;
    if run_retention.is_negative() {
        return Err(invalid("-run-retention must not be negative".into()));
    }
    let count = |name: &str, min: usize| -> Result<usize, ConfigError> {
        let v = get(name);
        v.parse::<usize>()
            .ok()
            .filter(|n| *n >= min)
            .ok_or_else(|| invalid(format!("invalid value {v:?} for flag -{name}")))
    };
    let max_connections = count("max-connections", 1)?;
    let max_runs_per_job = match count("max-runs-per-job", 0)? {
        0 => usize::MAX,
        n => n,
    };
    let max_runs_per_host = match count("max-runs-per-host", 0)? {
        0 => usize::MAX,
        n => n,
    };
    let max_connections_per_ip = match count("max-connections-per-ip", 0)? {
        0 => usize::MAX,
        n => n,
    };
    let max_unregistered_jobs = count("max-unregistered-jobs", 0)?;
    let max_body = get("max-body");
    let max_body_bytes: usize = max_body.parse().map_err(|e| {
        invalid(format!(
            "invalid value {max_body:?} for flag -max-body: {e}"
        ))
    })?;
    let destinations_file = get("destinations");
    let destinations = if destinations_file.is_empty() {
        Destinations::default()
    } else {
        tick_controlplane::destinations::load(&destinations_file, getenv)
            .map_err(|e| invalid(format!("-destinations {e}")))?
    };
    let smtp = parse_smtp(&get, getenv, !destinations.email.is_empty())?;
    if smtp.host.is_empty() && !destinations.email.is_empty() {
        return Err(invalid(format!(
            "-destinations: email lists ({}) need -smtp-host",
            destinations
                .email
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let slack_url = get("slack-webhook-url");
    if let Some((name, _)) = destinations
        .slack
        .iter()
        .find(|(_, d)| d.webhook_url.is_empty() && slack_url.is_empty())
    {
        return Err(invalid(format!(
            "-destinations: [slack.{name}] has no webhook_url_file or webhook_url_env and there is no -slack-webhook-url"
        )));
    }
    let pagerduty = PagerDuty {
        routing_key: secret(
            "pagerduty-routing-key-file",
            &get("pagerduty-routing-key-file"),
            "TICKD_PAGERDUTY_ROUTING_KEY",
            getenv,
        )?,
        url: get("pagerduty-url"),
    };
    let public_url = get("public-url").trim_end_matches('/').to_string();
    if !public_url.is_empty()
        && !(public_url.starts_with("http://") || public_url.starts_with("https://"))
    {
        return Err(invalid(format!(
            "-public-url {public_url:?}: must start with http:// or https://"
        )));
    }
    if !get("read-token").is_empty() && get("read-token") == get("admin-token") {
        return Err(invalid(
            "-read-token must differ from -admin-token".to_string(),
        ));
    }
    let mut c = Config {
        listen: get("listen"),
        db: get("db"),
        admin_token: get("admin-token"),
        read_token: get("read-token"),
        webhook_url: get("webhook-url"),
        slack_url,
        slack_channel: get("slack-channel"),
        alert_default: get("alert-default"),
        eval_interval: eval.unsigned_abs(),
        grace,
        default_tz: get("default-tz"),
        max_body_bytes,
        public_url,
        smtp,
        pagerduty,
        destinations_file,
        destinations,
        header_timeout: header_timeout.unsigned_abs(),
        request_timeout: request_timeout.unsigned_abs(),
        max_connections,
        max_connections_per_ip,
        run_retention: run_retention.unsigned_abs(),
        max_runs_per_job,
        max_runs_per_host,
        max_unregistered_jobs,
    };
    if c.alert_default.is_empty() {
        let mut routes = Vec::new();
        if !c.webhook_url.is_empty() {
            routes.push("webhook");
        }
        if !c.slack_url.is_empty() {
            routes.push("slack");
        }
        if !c.smtp.host.is_empty() && !c.smtp.to.is_empty() {
            routes.push("email");
        }
        if !c.pagerduty.routing_key.is_empty() {
            routes.push("pagerduty");
        }
        c.alert_default = routes.join(",");
    }
    Ok(c)
}

fn parse_smtp(
    get: &dyn Fn(&str) -> String,
    getenv: &dyn Fn(&str) -> Option<String>,
    named_lists: bool,
) -> Result<Smtp, ConfigError> {
    let tls = get("smtp-tls");
    let security = SmtpSecurity::parse(&tls).ok_or_else(|| {
        invalid(format!(
            "invalid value {tls:?} for flag -smtp-tls: want starttls, tls or plain"
        ))
    })?;
    let port_s = get("smtp-port");
    let port = if port_s.is_empty() {
        0
    } else {
        port_s
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| invalid(format!("invalid value {port_s:?} for flag -smtp-port")))?
    };
    let smtp = Smtp {
        host: get("smtp-host"),
        port,
        security,
        username: get("smtp-username"),
        password: secret(
            "smtp-password-file",
            &get("smtp-password-file"),
            "TICKD_SMTP_PASSWORD",
            getenv,
        )?,
        from: get("smtp-from"),
        to: get("smtp-to")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect(),
        ca_file: get("smtp-ca-file"),
        ca_pem: Vec::new(),
    };
    if smtp.host.is_empty() {
        return Ok(smtp);
    }
    if smtp.from.is_empty() || (smtp.to.is_empty() && !named_lists) {
        return Err(invalid(
            "-smtp-host needs -smtp-from and -smtp-to (or $TICKD_SMTP_FROM, $TICKD_SMTP_TO; -smtp-to may be omitted when -destinations defines email lists)".into(),
        ));
    }
    let mut smtp = smtp;
    if !smtp.ca_file.is_empty() {
        if smtp.security == SmtpSecurity::Plain {
            return Err(invalid(
                "-smtp-ca-file needs -smtp-tls starttls or tls".into(),
            ));
        }
        smtp.ca_pem = std::fs::read(&smtp.ca_file)
            .map_err(|e| invalid(format!("-smtp-ca-file {:?}: {e}", smtp.ca_file)))?;
    }
    if smtp.username.is_empty() != smtp.password.is_empty() {
        return Err(invalid(
            "-smtp-username and the SMTP password ($TICKD_SMTP_PASSWORD or -smtp-password-file) must be set together".into(),
        ));
    }
    Ok(smtp)
}
