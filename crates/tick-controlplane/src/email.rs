//! Email alerts over SMTP (lettre, rustls): STARTTLS, implicit TLS or plain, optional auth.
use crate::notify::{Attempt, BoxFuture, Event, Notification, Notifier, NotifyError, Retry};
use lettre::message::{Mailbox, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Certificate, Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How the SMTP connection is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SmtpSecurity {
    /// Plain connection upgraded with STARTTLS; fails if the server does not offer it (port 587).
    #[default]
    StartTls,
    /// Implicit TLS from the first byte, "SMTPS" (port 465).
    Tls,
    /// No encryption (port 25). Only for a trusted local relay.
    Plain,
}

impl SmtpSecurity {
    /// Parses `starttls`, `tls` (or `ssl`, `smtps`) and `plain` (or `none`), case-insensitively.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "starttls" | "" => Some(SmtpSecurity::StartTls),
            "tls" | "ssl" | "smtps" => Some(SmtpSecurity::Tls),
            "plain" | "none" => Some(SmtpSecurity::Plain),
            _ => None,
        }
    }

    /// The conventional port for this mode.
    pub fn default_port(self) -> u16 {
        match self {
            SmtpSecurity::StartTls => 587,
            SmtpSecurity::Tls => 465,
            SmtpSecurity::Plain => 25,
        }
    }
}

/// SMTP settings for [`EmailNotifier`].
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EmailConfig {
    pub host: String,
    /// 0 = the mode's default port.
    pub port: u16,
    pub security: SmtpSecurity,
    /// "" = no authentication.
    pub username: String,
    pub password: String,
    /// `tickd <alerts@example.com>` or a bare address.
    pub from: String,
    /// At least one recipient.
    pub to: Vec<String>,
    /// Base URL of the tickd web UI for links in the body ("" = no link).
    pub public_url: String,
    /// Per-command SMTP timeout (zero = 10 s).
    pub timeout: Duration,
    /// Extra PEM CA certificates trusted for the server certificate, in addition to the
    /// public web PKI roots (empty = none), e.g. for a private relay. Unused with `Plain`.
    pub ca_pem: Vec<u8>,
}

impl std::fmt::Debug for EmailConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmailConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("security", &self.security)
            .field("username", &self.username)
            .field(
                "password",
                &if self.password.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("from", &self.from)
            .field("to", &self.to)
            .field("public_url", &self.public_url)
            .field("ca_pem", &format_args!("{} bytes", self.ca_pem.len()))
            .finish()
    }
}

/// Sends one plain-text email per alert state change to fixed recipients.
#[derive(Clone)]
pub struct EmailNotifier {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
    to: Vec<Mailbox>,
    public_url: String,
    pub retry: Retry,
}

impl std::fmt::Debug for EmailNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmailNotifier")
            .field("from", &self.from)
            .field("to", &self.to)
            .finish_non_exhaustive()
    }
}

fn parse_mailbox(what: &str, s: &str) -> Result<Mailbox, NotifyError> {
    s.trim()
        .parse::<Mailbox>()
        .map_err(|e| NotifyError(format!("smtp: invalid {what} address {:?}: {e}", s.trim())))
}

impl EmailNotifier {
    /// Validates the configuration and builds the transport (no connection is made yet).
    pub fn new(c: &EmailConfig) -> Result<Self, NotifyError> {
        if c.host.is_empty() {
            return Err(NotifyError("smtp: host is required".into()));
        }
        let from = parse_mailbox("from", &c.from)?;
        let to =
            c.to.iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| parse_mailbox("to", s))
                .collect::<Result<Vec<_>, _>>()?;
        if to.is_empty() {
            return Err(NotifyError(
                "smtp: at least one recipient is required".into(),
            ));
        }
        if c.username.is_empty() != c.password.is_empty() {
            return Err(NotifyError(
                "smtp: username and password must be set together".into(),
            ));
        }
        let tls_err = |e: lettre::transport::smtp::Error| NotifyError(format!("smtp: {e}"));
        let tls = |wrap: fn(TlsParameters) -> Tls| -> Result<Tls, NotifyError> {
            let mut b = TlsParameters::builder(c.host.clone());
            if !c.ca_pem.is_empty() {
                let cert = Certificate::from_pem(&c.ca_pem)
                    .map_err(|e| NotifyError(format!("smtp: CA certificates: {e}")))?;
                b = b.add_root_certificate(cert);
            }
            Ok(wrap(b.build_rustls().map_err(tls_err)?))
        };
        let builder = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&c.host);
        let builder = match c.security {
            SmtpSecurity::StartTls => builder.tls(tls(Tls::Required)?),
            SmtpSecurity::Tls => builder.tls(tls(Tls::Wrapper)?),
            SmtpSecurity::Plain => builder,
        };
        let port = if c.port == 0 {
            c.security.default_port()
        } else {
            c.port
        };
        let timeout = if c.timeout.is_zero() {
            Duration::from_secs(10)
        } else {
            c.timeout
        };
        let mut builder = builder.port(port).timeout(Some(timeout));
        if !c.username.is_empty() {
            builder = builder.credentials(Credentials::new(c.username.clone(), c.password.clone()));
        }
        Ok(EmailNotifier {
            transport: builder.build(),
            from,
            to,
            public_url: c.public_url.trim_end_matches('/').to_string(),
            retry: Retry::default(),
        })
    }

    /// The message for `n` (exposed for tests and previews).
    pub fn message(&self, n: &Notification) -> Result<Message, NotifyError> {
        let mut b = Message::builder()
            .from(self.from.clone())
            .subject(subject(n))
            .header(ContentType::TEXT_PLAIN);
        for t in &self.to {
            b = b.to(t.clone());
        }
        b.body(body(n, &self.public_url))
            .map_err(|e| NotifyError(format!("smtp: building message: {e}")))
    }

    async fn send_once(&self, m: Message) -> Result<(), Attempt> {
        match self.transport.send(m).await {
            Ok(_) => Ok(()),
            Err(e) => {
                let msg = format!("smtp: {e}");
                // A certificate that fails verification will fail again: lettre reports it as
                // a connection error, so match rustls' message.
                let bad_cert = msg.contains("invalid peer certificate");
                if e.is_permanent() || e.is_client() || e.is_tls() || bad_cert {
                    Err(Attempt::Permanent(msg))
                } else {
                    Err(Attempt::Transient(msg))
                }
            }
        }
    }
}

impl Notifier for EmailNotifier {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(async move {
            let m = self.message(n)?;
            let never = CancellationToken::new();
            self.retry.run(&never, || self.send_once(m.clone())).await
        })
    }
}

/// One line, no control characters: the subject is a header.
pub(crate) fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn subject(n: &Notification) -> String {
    let mut s = format!("[tickd] {}", one_line(&n.text()));
    if s.chars().count() > 200 {
        s = s.chars().take(199).collect::<String>() + "…";
    }
    s
}

/// The UI link for a job (`{base}/#job=<id>`), or "" without a public URL.
pub fn job_link(public_url: &str, job_id: &str) -> String {
    let base = public_url.trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    let mut enc = String::new();
    for b in job_id.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            enc.push(b as char);
        } else {
            enc += &format!("%{b:02X}");
        }
    }
    format!("{base}/#job={enc}")
}

fn body(n: &Notification, public_url: &str) -> String {
    let j = &n.job;
    let a = &n.alert;
    let mut s = n.text();
    s += "\n\n";
    let mut row = |k: &str, v: &str| {
        if !v.is_empty() {
            s += &format!("{k:<10}{v}\n");
        }
    };
    row(
        "Event:",
        match n.event {
            Event::Opened => "opened",
            Event::Resolved => "resolved",
        },
    );
    row("Kind:", crate::kind_str(a.kind));
    let name = if j.name.is_empty() { &j.id } else { &j.name };
    row("Job:", &format!("{name} ({})", j.id));
    row("Host:", &j.host);
    let sched = match (j.schedule.as_str(), j.timezone.as_str()) {
        ("", _) => String::new(),
        (s, "") => s.to_string(),
        (s, tz) => format!("{s} ({tz})"),
    };
    row("Schedule:", &sched);
    row("Command:", &j.command);
    row("Source:", &j.source);
    row("Opened:", &crate::rfc3339(a.opened));
    if let Some(r) = a.resolved {
        row("Resolved:", &crate::rfc3339(r));
    }
    row("Alert:", &a.id);
    row("Message:", &a.message);
    let link = job_link(public_url, &j.id);
    if !link.is_empty() {
        s += &format!("\nView in tickd: {link}\n");
    }
    s += "\n-- \nSent by tickd. Route alerts per job with the `alert=` annotation.\n";
    s
}

#[cfg(test)]
#[path = "email_tests.rs"]
mod tests;
