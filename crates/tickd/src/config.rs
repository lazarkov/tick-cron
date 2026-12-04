//! Command-line flags in Go `flag` syntax (`-name value`, `-name=value`, `--name`), each with a
//! `TICKD_*` environment fallback.
use jiff::SignedDuration;
use std::time::Duration;
use tick_controlplane::duration::parse_go_duration;

/// tickd's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub listen: String,
    pub db: String,
    pub admin_token: String,
    pub webhook_url: String,
    pub slack_url: String,
    pub slack_channel: String,
    pub alert_default: String,
    pub eval_interval: Duration,
    pub grace: SignedDuration,
    pub default_tz: String,
    pub max_body_bytes: usize,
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
    s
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
        if matches!(f.name, "eval-interval" | "grace") && parse_go_duration(&vals[i]).is_err() {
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
    let max_body = get("max-body");
    let max_body_bytes: usize = max_body.parse().map_err(|e| {
        invalid(format!(
            "invalid value {max_body:?} for flag -max-body: {e}"
        ))
    })?;
    let mut c = Config {
        listen: get("listen"),
        db: get("db"),
        admin_token: get("admin-token"),
        webhook_url: get("webhook-url"),
        slack_url: get("slack-webhook-url"),
        slack_channel: get("slack-channel"),
        alert_default: get("alert-default"),
        eval_interval: eval.unsigned_abs(),
        grace,
        default_tz: get("default-tz"),
        max_body_bytes,
    };
    if c.alert_default.is_empty() {
        let mut routes = Vec::new();
        if !c.webhook_url.is_empty() {
            routes.push("webhook");
        }
        if !c.slack_url.is_empty() {
            routes.push("slack");
        }
        c.alert_default = routes.join(",");
    }
    Ok(c)
}
