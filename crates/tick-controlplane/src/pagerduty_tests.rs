use super::*;
use crate::notify::RandFn;
use crate::testutil::{Hook, recording_sleep, t0};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tick_api::{Alert, JobSpec};

fn note(event: Event, kind: AlertKind) -> Notification {
    Notification {
        event,
        alert: Alert {
            id: "al_42".into(),
            job_id: "web1:backup".into(),
            kind,
            opened: t0(),
            resolved: None,
            message: "exit 2".into(),
        },
        job: JobSpec {
            id: "web1:backup".into(),
            host: "web1".into(),
            name: "backup".into(),
            schedule: "0 2 * * *".into(),
            command: "backup.sh".into(),
            ..Default::default()
        },
    }
}

fn fast(p: &mut PagerDutyNotifier, attempts: usize) {
    let (sleep, _) = recording_sleep();
    let half: RandFn = Arc::new(|| 0.5);
    p.retry = Retry {
        attempts,
        base: Duration::from_millis(10),
        sleep: Some(sleep),
        rand: Some(half),
        ..Default::default()
    };
}

#[tokio::test]
async fn trigger_then_resolve_share_the_dedup_key() {
    let h = Hook::start(1, 503).await;
    let mut p = PagerDutyNotifier::new("R0UTING", &h.url, "https://tickd.example.com/");
    fast(&mut p, 3);
    p.notify(&note(Event::Opened, AlertKind::Failed))
        .await
        .unwrap();
    assert_eq!(h.calls(), 2, "503 retried");
    let v: serde_json::Value = h.last();
    assert_eq!(v["routing_key"], "R0UTING");
    assert_eq!(v["event_action"], "trigger");
    assert_eq!(v["dedup_key"], "tickd:al_42");
    assert_eq!(v["client"], "tickd");
    assert_eq!(v["client_url"], "https://tickd.example.com");
    assert_eq!(
        v["links"][0]["href"],
        "https://tickd.example.com/#job=web1%3Abackup"
    );
    let pl = &v["payload"];
    assert_eq!(pl["summary"], "ALERT [failed] backup on web1: exit 2");
    assert_eq!(pl["source"], "web1");
    assert_eq!(pl["severity"], "error");
    assert_eq!(pl["timestamp"], "2026-03-01T03:00:00Z");
    assert_eq!(pl["component"], "backup");
    assert_eq!(pl["group"], "web1");
    assert_eq!(pl["class"], "failed");
    assert_eq!(pl["custom_details"]["command"], "backup.sh");
    assert_eq!(pl["custom_details"]["alert_id"], "al_42");
    assert!(!h.bad_content_type.load(Ordering::SeqCst));

    p.notify(&note(Event::Resolved, AlertKind::Failed))
        .await
        .unwrap();
    let ev: PagerDutyEvent = h.last();
    assert_eq!(ev.event_action, "resolve");
    assert_eq!(ev.dedup_key, "tickd:al_42");
    assert!(ev.payload.is_none());
}

#[tokio::test]
async fn bad_request_is_permanent() {
    let h = Hook::start(10, 400).await;
    let mut p = PagerDutyNotifier::new("bad", &h.url, "");
    fast(&mut p, 5);
    let err = p
        .notify(&note(Event::Opened, AlertKind::Late))
        .await
        .unwrap_err();
    assert_eq!(h.calls(), 1);
    assert!(err.0.contains("pagerduty: HTTP 400"), "{err}");
}

#[test]
fn event_details() {
    let p = PagerDutyNotifier::new("k", "", "");
    assert_eq!(p.url, DEFAULT_EVENTS_URL);
    assert!(!format!("{p:?}").contains("\"k\""));
    let mut n = note(Event::Opened, AlertKind::TooLong);
    n.job.host.clear();
    n.job.name.clear();
    n.alert.message = "é".repeat(800);
    let ev = p.event(&n);
    let pl = ev.payload.unwrap();
    assert!(pl.summary.len() <= 1024 && pl.summary.ends_with("..."));
    assert_eq!(pl.source, "tickd");
    assert_eq!(pl.component, "web1:backup");
    assert_eq!(pl.severity, "warning");
    assert!(ev.links.is_empty() && ev.client_url.is_empty());
    for (k, s) in [
        (AlertKind::Failed, "error"),
        (AlertKind::Missed, "error"),
        (AlertKind::Late, "warning"),
        (AlertKind::TooLong, "warning"),
    ] {
        assert_eq!(severity(k), s);
    }
}
