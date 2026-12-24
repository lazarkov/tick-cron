//! Named alert destinations, defined server-side in the `-destinations` TOML file so that a
//! host token can only pick among names the operator configured, never arbitrary recipients,
//! URLs or PagerDuty services.
//!
//! ```toml
//! [email.ops]                      # alert=email:ops
//! to = ["ops@example.com", "Oncall <oncall@example.com>"]
//! from = "tickd <tickd@example.com>"   # optional, default -smtp-from
//!
//! [pagerduty.db-oncall]            # alert=pagerduty:db-oncall
//! routing_key_file = "/etc/tickd/pd-db.key"   # or routing_key_env = "PD_DB_KEY"
//! url = "https://events.eu.pagerduty.com/v2/enqueue"  # optional
//!
//! [webhook.audit]                  # alert=webhook:audit
//! url = "https://hooks.example.com/tick"      # or url_file / url_env
//!
//! [slack.dba]                      # alert=slack:dba
//! channel = "#dba"                 # optional: the webhook's own channel
//! webhook_url_env = "SLACK_DBA_URL"           # optional: default -slack-webhook-url
//! ```
//!
//! TOML because it is the Rust ecosystem's configuration format, has tables that map one to
//! one onto `kind.name`, and needs no indentation discipline. Secrets (PagerDuty routing keys,
//! Slack webhook URLs) may only be references (`*_file`, `*_env`), so the file can be checked
//! into configuration management without them; relative `*_file` paths are relative to the
//! destinations file. Generic webhook URLs may be inline (`url`) or referenced.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Route kinds that take a destination name (`kind:name`).
pub const KINDS: [&str; 4] = ["email", "pagerduty", "webhook", "slack"];

/// Longest accepted destination name.
pub const MAX_NAME: usize = 64;

/// A named email list; sent through the `-smtp-*` server.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EmailDestination {
    pub to: Vec<String>,
    /// "" = `-smtp-from`.
    pub from: String,
}

/// A named PagerDuty service.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct PagerDutyDestination {
    /// The secret integration key.
    pub routing_key: String,
    /// "" = `-pagerduty-url`, else the public endpoint.
    pub url: String,
    /// Where the key came from (`file /etc/...`, `$VAR`), for logs and the UI.
    pub key_source: String,
}

impl std::fmt::Debug for PagerDutyDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PagerDutyDestination")
            .field("routing_key", &"<redacted>")
            .field("url", &self.url)
            .field("key_source", &self.key_source)
            .finish()
    }
}

/// A named generic JSON webhook.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct WebhookDestination {
    /// May carry a token, so only [`url_origin`] of it is ever shown.
    pub url: String,
}

impl std::fmt::Debug for WebhookDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookDestination")
            .field("url", &url_origin(&self.url))
            .finish()
    }
}

/// A named Slack channel (and optionally its own incoming webhook).
#[derive(Clone, PartialEq, Eq, Default)]
pub struct SlackDestination {
    /// "" = the webhook's own channel.
    pub channel: String,
    /// The secret incoming-webhook URL; "" = `-slack-webhook-url`.
    pub webhook_url: String,
}

impl std::fmt::Debug for SlackDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackDestination")
            .field("channel", &self.channel)
            .field(
                "webhook_url",
                &if self.webhook_url.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .finish()
    }
}

/// The parsed destinations file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Destinations {
    pub email: BTreeMap<String, EmailDestination>,
    pub pagerduty: BTreeMap<String, PagerDutyDestination>,
    pub webhook: BTreeMap<String, WebhookDestination>,
    pub slack: BTreeMap<String, SlackDestination>,
}

impl Destinations {
    /// Every `kind:name` route, sorted by kind then name.
    pub fn routes(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut add = |kind: &str, names: Vec<&String>| {
            out.extend(names.into_iter().map(|n| format!("{kind}:{n}")));
        };
        add("email", self.email.keys().collect());
        add("pagerduty", self.pagerduty.keys().collect());
        add("webhook", self.webhook.keys().collect());
        add("slack", self.slack.keys().collect());
        out
    }
}

/// `scheme://host[:port]` of a URL, without user info, path or query (which may hold tokens).
pub fn url_origin(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    if scheme.is_empty() {
        host.to_string()
    } else {
        format!("{scheme}://{host}")
    }
}

/// Whether `name` is a valid destination name: 1-64 of `A-Z a-z 0-9 _ . -`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    email: BTreeMap<String, RawEmail>,
    #[serde(default)]
    pagerduty: BTreeMap<String, RawPagerDuty>,
    #[serde(default)]
    webhook: BTreeMap<String, RawWebhook>,
    #[serde(default)]
    slack: BTreeMap<String, RawSlack>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEmail {
    to: Vec<String>,
    #[serde(default)]
    from: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPagerDuty {
    /// Present only to reject it with a clear message.
    #[serde(default)]
    routing_key: Option<toml::Value>,
    #[serde(default)]
    routing_key_file: String,
    #[serde(default)]
    routing_key_env: String,
    #[serde(default)]
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWebhook {
    #[serde(default)]
    url: String,
    #[serde(default)]
    url_file: String,
    #[serde(default)]
    url_env: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSlack {
    #[serde(default)]
    channel: String,
    /// Present only to reject it with a clear message.
    #[serde(default)]
    webhook_url: Option<toml::Value>,
    #[serde(default)]
    webhook_url_file: String,
    #[serde(default)]
    webhook_url_env: String,
}

type Getenv<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Reads a `*_file` / `*_env` reference; `Ok(None)` if neither is set.
fn reference(
    what: &str,
    file: &str,
    env: &str,
    dir: &Path,
    getenv: Getenv<'_>,
) -> Result<Option<(String, String)>, String> {
    let (value, source) = match (file.is_empty(), env.is_empty()) {
        (true, true) => return Ok(None),
        (false, false) => {
            return Err(format!("set only one of {what}_file and {what}_env"));
        }
        (false, true) => {
            let p = dir.join(file);
            let v = std::fs::read_to_string(&p)
                .map_err(|e| format!("{what}_file {:?}: {e}", p.display()))?;
            (v, format!("file {}", p.display()))
        }
        (true, false) => {
            let v = getenv(env)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| format!("{what}_env: ${env} is not set"))?;
            (v, format!("${env}"))
        }
    };
    let v = value.trim().to_string();
    if v.is_empty() {
        return Err(format!("{what} from {source} is empty"));
    }
    Ok(Some((v, source)))
}

fn http_url(what: &str, url: &str) -> Result<(), String> {
    if url.starts_with("http://") || url.starts_with("https://") {
        Ok(())
    } else {
        Err(format!(
            "{what} {:?} must start with http:// or https://",
            url_origin(url)
        ))
    }
}

fn check_names<T>(kind: &str, m: &BTreeMap<String, T>) -> Result<(), String> {
    match m.keys().find(|n| !valid_name(n)) {
        Some(n) => Err(format!(
            "[{kind}.{n:?}]: names are 1-{MAX_NAME} of A-Z a-z 0-9 _ . -"
        )),
        None => Ok(()),
    }
}

/// Parses destinations file text. `dir` anchors relative `*_file` paths; `getenv` resolves
/// `*_env` references.
pub fn parse(text: &str, dir: &Path, getenv: Getenv<'_>) -> Result<Destinations, String> {
    let raw: RawFile = toml::from_str(text).map_err(|e| e.to_string().trim().to_string())?;
    check_names("email", &raw.email)?;
    check_names("pagerduty", &raw.pagerduty)?;
    check_names("webhook", &raw.webhook)?;
    check_names("slack", &raw.slack)?;
    let mut d = Destinations::default();
    for (name, e) in raw.email {
        let to: Vec<String> =
            e.to.iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        if to.is_empty() {
            return Err(format!("[email.{name}]: to needs at least one address"));
        }
        let from = e.from.trim().to_string();
        d.email.insert(name, EmailDestination { to, from });
    }
    for (name, p) in raw.pagerduty {
        let ctx = |e: String| format!("[pagerduty.{name}]: {e}");
        if p.routing_key.is_some() {
            return Err(ctx(
                "inline routing_key is not allowed (secrets stay out of the file): use routing_key_file or routing_key_env".into(),
            ));
        }
        let (routing_key, key_source) = reference(
            "routing_key",
            &p.routing_key_file,
            &p.routing_key_env,
            dir,
            getenv,
        )
        .map_err(ctx)?
        .ok_or_else(|| ctx("routing_key_file or routing_key_env is required".into()))?;
        if !p.url.is_empty() {
            http_url("url", &p.url).map_err(ctx)?;
        }
        d.pagerduty.insert(
            name.clone(),
            PagerDutyDestination {
                routing_key,
                url: p.url,
                key_source,
            },
        );
    }
    for (name, w) in raw.webhook {
        let ctx = |e: String| format!("[webhook.{name}]: {e}");
        let referenced = reference("url", &w.url_file, &w.url_env, dir, getenv).map_err(ctx)?;
        let url = match (w.url.trim(), referenced) {
            ("", Some((u, _))) => u,
            ("", None) => return Err(ctx("url, url_file or url_env is required".into())),
            (u, None) => u.to_string(),
            (_, Some(_)) => return Err(ctx("set only one of url, url_file and url_env".into())),
        };
        http_url("url", &url).map_err(ctx)?;
        d.webhook.insert(name.clone(), WebhookDestination { url });
    }
    for (name, s) in raw.slack {
        let ctx = |e: String| format!("[slack.{name}]: {e}");
        if s.webhook_url.is_some() {
            return Err(ctx(
                "inline webhook_url is not allowed (Slack webhook URLs are secrets): use webhook_url_file or webhook_url_env".into(),
            ));
        }
        let webhook_url = reference(
            "webhook_url",
            &s.webhook_url_file,
            &s.webhook_url_env,
            dir,
            getenv,
        )
        .map_err(ctx)?
        .map(|(u, _)| u)
        .unwrap_or_default();
        if !webhook_url.is_empty() {
            http_url("webhook_url", &webhook_url).map_err(ctx)?;
        }
        d.slack.insert(
            name.clone(),
            SlackDestination {
                channel: s.channel.trim().to_string(),
                webhook_url,
            },
        );
    }
    Ok(d)
}

/// Reads and parses the destinations file at `path`.
pub fn load(path: &str, getenv: Getenv<'_>) -> Result<Destinations, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path:?}: {e}"))?;
    let dir = Path::new(path).parent().unwrap_or(Path::new("."));
    parse(&text, dir, getenv).map_err(|e| format!("{path:?}: {e}"))
}

#[cfg(test)]
#[path = "destinations_tests.rs"]
mod tests;
