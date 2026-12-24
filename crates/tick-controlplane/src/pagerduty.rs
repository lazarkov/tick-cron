//! PagerDuty Events API v2: `trigger` when an alert opens, `resolve` when it resolves, with one
//! `dedup_key` per tickd alert so PagerDuty folds repeats into one incident.
use crate::email::job_link;
use crate::notify::{
    BoxFuture, Event, Notification, Notifier, NotifyError, Retry, default_client, post_json_as,
};
use serde::{Deserialize, Serialize};
use tick_api::AlertKind;
use tokio_util::sync::CancellationToken;

/// The public Events API v2 endpoint.
pub const DEFAULT_EVENTS_URL: &str = "https://events.pagerduty.com/v2/enqueue";
/// PagerDuty rejects longer summaries.
const MAX_SUMMARY: usize = 1024;

/// An Events API v2 request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagerDutyEvent {
    pub routing_key: String,
    /// `trigger` or `resolve`.
    pub event_action: String,
    pub dedup_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<PagerDutyPayload>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<PagerDutyLink>,
}

/// The `payload` of a trigger event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagerDutyPayload {
    pub summary: String,
    pub source: String,
    /// `critical`, `error`, `warning` or `info`.
    pub severity: String,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub component: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub class: String,
    pub custom_details: serde_json::Value,
}

/// A link shown on the incident.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagerDutyLink {
    pub href: String,
    pub text: String,
}

/// Sends Events API v2 events for one routing (integration) key.
#[derive(Clone)]
pub struct PagerDutyNotifier {
    pub routing_key: String,
    /// The events endpoint ([`DEFAULT_EVENTS_URL`]; overridable for tests and proxies).
    pub url: String,
    /// Base URL of the tickd web UI for incident links ("" = none).
    pub public_url: String,
    pub client: reqwest::Client,
    pub retry: Retry,
}

impl std::fmt::Debug for PagerDutyNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PagerDutyNotifier")
            .field("url", &self.url)
            .field("routing_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// The severity PagerDuty shows for an alert kind.
pub fn severity(k: AlertKind) -> &'static str {
    match k {
        AlertKind::Failed | AlertKind::Missed => "error",
        AlertKind::Late | AlertKind::TooLong => "warning",
    }
}

/// The dedup key of a tickd alert: stable from trigger to resolve.
pub fn dedup_key(n: &Notification) -> String {
    format!("tickd:{}", n.alert.id)
}

impl PagerDutyNotifier {
    /// A notifier for `routing_key` posting to [`DEFAULT_EVENTS_URL`] ("" url) or `url`.
    pub fn new(routing_key: impl Into<String>, url: &str, public_url: &str) -> Self {
        PagerDutyNotifier {
            routing_key: routing_key.into(),
            url: if url.is_empty() {
                DEFAULT_EVENTS_URL.into()
            } else {
                url.into()
            },
            public_url: public_url.trim_end_matches('/').into(),
            client: default_client(),
            retry: Retry::default(),
        }
    }

    /// The event for `n`.
    pub fn event(&self, n: &Notification) -> PagerDutyEvent {
        let mut ev = PagerDutyEvent {
            routing_key: self.routing_key.clone(),
            event_action: "resolve".into(),
            dedup_key: dedup_key(n),
            payload: None,
            client: "tickd".into(),
            client_url: String::new(),
            links: vec![],
        };
        let link = job_link(&self.public_url, &n.job.id);
        if !link.is_empty() {
            ev.client_url = self.public_url.clone();
            ev.links.push(PagerDutyLink {
                href: link,
                text: "Job in tickd".into(),
            });
        }
        if n.event == Event::Resolved {
            return ev;
        }
        ev.event_action = "trigger".into();
        let j = &n.job;
        let mut summary = n.text();
        if summary.len() > MAX_SUMMARY {
            let mut i = MAX_SUMMARY - 3;
            while !summary.is_char_boundary(i) {
                i -= 1;
            }
            summary.truncate(i);
            summary += "...";
        }
        ev.payload = Some(PagerDutyPayload {
            summary,
            source: if j.host.is_empty() {
                "tickd".into()
            } else {
                j.host.clone()
            },
            severity: severity(n.alert.kind).into(),
            timestamp: crate::rfc3339(n.alert.opened),
            component: if j.name.is_empty() {
                j.id.clone()
            } else {
                j.name.clone()
            },
            group: j.host.clone(),
            class: crate::kind_str(n.alert.kind).into(),
            custom_details: serde_json::json!({
                "alert_id": n.alert.id,
                "job_id": j.id,
                "schedule": j.schedule,
                "timezone": j.timezone,
                "command": j.command,
                "source": j.source,
                "message": n.alert.message,
            }),
        });
        ev
    }
}

impl Notifier for PagerDutyNotifier {
    fn notify<'a>(&'a self, n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(async move {
            let ev = self.event(n);
            let never = CancellationToken::new();
            self.retry
                .run(&never, || {
                    post_json_as(&self.client, &self.url, &ev, "pagerduty")
                })
                .await
        })
    }
}

#[cfg(test)]
#[path = "pagerduty_tests.rs"]
mod tests;
