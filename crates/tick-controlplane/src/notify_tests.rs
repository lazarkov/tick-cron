//! Port of notify_test.go.
use super::*;
use crate::testutil::{Hook, Recorder, recording_sleep, t0};
use std::sync::atomic::Ordering;
use tick_api::AlertKind;

fn test_notification() -> Notification {
    Notification {
        event: Event::Opened,
        alert: Alert {
            id: "al_1".into(),
            job_id: "web1:backup".into(),
            kind: AlertKind::Failed,
            opened: t0(),
            resolved: None,
            message: "exit 2".into(),
        },
        job: JobSpec {
            id: "web1:backup".into(),
            host: "web1".into(),
            name: "backup".into(),
            schedule: "0 2 * * *".into(),
            ..Default::default()
        },
    }
}

fn half() -> RandFn {
    Arc::new(|| 0.5)
}

#[tokio::test]
async fn webhook_payload_and_retry() {
    let h = Hook::start(2, 502).await;
    let (sleep, sl) = recording_sleep();
    let mut w = WebhookNotifier::new(&h.url);
    w.retry = Retry {
        attempts: 4,
        base: Duration::from_millis(100),
        sleep: Some(sleep),
        rand: Some(half()),
        ..Default::default()
    };
    w.notify(&test_notification()).await.unwrap();
    assert_eq!(h.calls(), 3);
    // Full jitter at 0.5 of the doubling ceiling: 50ms, 100ms.
    assert_eq!(
        *sl.lock().unwrap(),
        [Duration::from_millis(50), Duration::from_millis(100)]
    );
    let p: serde_json::Value = h.last();
    assert_eq!(p["event"], "opened");
    assert_eq!(p["alert"]["kind"], "failed");
    assert_eq!(p["job"]["host"], "web1");
    assert!(
        p["text"]
            .as_str()
            .unwrap()
            .contains("ALERT [failed] backup on web1: exit 2"),
        "{p}"
    );
    assert!(!h.bad_content_type.load(Ordering::SeqCst));
    let decoded: WebhookPayload = h.last();
    assert_eq!(decoded.notification, test_notification());
}

#[tokio::test]
async fn webhook_permanent_and_exhausted() {
    let h = Hook::start(100, 400).await;
    let (sleep, _) = recording_sleep();
    let mut w = WebhookNotifier::new(&h.url);
    w.retry = Retry {
        attempts: 5,
        sleep: Some(sleep.clone()),
        ..Default::default()
    };
    let err = w.notify(&test_notification()).await;
    assert!(
        err.is_err() && h.calls() == 1,
        "4xx must not retry: err={err:?} calls={}",
        h.calls()
    );
    assert!(err.unwrap_err().0.contains("webhook: HTTP 400: nope"));

    let h2 = Hook::start(100, 429).await;
    let mut w2 = WebhookNotifier::new(&h2.url);
    w2.retry = Retry {
        attempts: 3,
        sleep: Some(sleep),
        ..Default::default()
    };
    let err = w2.notify(&test_notification()).await.unwrap_err();
    assert!(
        h2.calls() == 3 && err.0.contains("after 3 attempts"),
        "429 retried: err={err} calls={}",
        h2.calls()
    );
}

#[tokio::test]
async fn webhook_network_error_is_transient() {
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", ln.local_addr().unwrap());
    drop(ln); // connection refused
    let (sleep, sl) = recording_sleep();
    let mut w = WebhookNotifier::new(url);
    w.retry = Retry {
        attempts: 2,
        sleep: Some(sleep),
        ..Default::default()
    };
    let err = w.notify(&test_notification()).await.unwrap_err();
    assert!(err.0.starts_with("after 2 attempts"), "{err}");
    assert_eq!(sl.lock().unwrap().len(), 1);
    let bad = WebhookNotifier::new("not a url");
    assert!(bad.notify(&test_notification()).await.is_err());
}

#[tokio::test]
async fn retry_stops_on_cancel() {
    let cancel = CancellationToken::new();
    let mut calls = 0;
    let err = Retry {
        attempts: 10,
        ..Default::default()
    }
    .run(&cancel, || {
        calls += 1;
        cancel.cancel();
        async { Err(Attempt::Transient("down".into())) }
    })
    .await
    .unwrap_err();
    assert!(
        err.0.contains("context canceled") && err.0.contains("down") && calls == 1,
        "err={err} calls={calls}"
    );
    // The default sleep really waits when not cancelled.
    assert_eq!(
        sleep_cancellable(Duration::from_millis(1), CancellationToken::new()).await,
        Ok(())
    );
}

#[test]
fn backoff_bounds() {
    let r = Retry {
        base: Duration::from_secs(1),
        max: Duration::from_secs(5),
        rand: Some(Arc::new(|| 0.999999)),
        ..Default::default()
    };
    for (n, want) in [1, 2, 4, 5, 5].into_iter().enumerate() {
        let want = Duration::from_secs(want);
        let got = r.backoff(n);
        assert!(
            got <= want && got >= want * 99 / 100,
            "backoff({n}) = {got:?}, want ~{want:?}"
        );
    }
    let zero = Retry {
        rand: Some(Arc::new(|| 0.0)),
        ..Default::default()
    };
    assert_eq!(
        zero.backoff(3),
        Duration::ZERO,
        "jitter floor should be zero"
    );
    // Defaults: 500ms base, 30s cap; the default RNG stays within the ceiling.
    let d = Retry::default();
    assert!(d.backoff(0) <= Duration::from_millis(500) && d.backoff(20) <= Duration::from_secs(30));
    assert!(format!("{d:?}").contains("attempts: 0"));
}

#[tokio::test]
async fn slack_payload() {
    let h = Hook::start(0, 0).await;
    let s = SlackNotifier::new(&h.url, "#default");
    let mut n = test_notification();
    n.event = Event::Resolved;
    s.notify(&n).await.unwrap();
    let p: SlackPayload = h.last();
    assert!(
        p.channel == "#default"
            && p.text
                .starts_with(":white_check_mark: RESOLVED [failed] backup on web1"),
        "payload = {p:?}"
    );
    s.notify(&test_notification()).await.unwrap();
    let p: SlackPayload = h.last();
    assert!(
        p.text.starts_with(":rotating_light: ALERT [failed]"),
        "{p:?}"
    );
}

#[tokio::test]
async fn router() {
    let slack = Hook::start(0, 0).await;
    let web = Arc::new(Recorder::default());
    let r = Router {
        webhook: Some(web.clone()),
        slack: Some(SlackNotifier::new(&slack.url, "")),
        default: "webhook".into(),
    };

    let mut n = test_notification();
    r.notify(&n).await.unwrap();
    assert!(
        web.all().len() == 1 && slack.calls() == 0,
        "default route not webhook-only"
    );

    n.job.annotations = [("alert".to_string(), "slack:#ops".to_string())].into();
    web.reset();
    r.notify(&n).await.unwrap();
    let p: SlackPayload = slack.last();
    assert!(
        p.channel == "#ops" && web.all().is_empty(),
        "slack route: payload={p:?} webhook={}",
        web.all().len()
    );

    n.job.annotations = [("alert".to_string(), "slack, webhook".to_string())].into();
    r.notify(&n).await.unwrap();
    let p: SlackPayload = slack.last();
    assert!(
        p.channel.is_empty() && web.all().len() == 1,
        "multi route: payload={p:?} webhook={}",
        web.all().len()
    );

    n.job.annotations = [("alert".to_string(), "none".to_string())].into();
    let before = slack.calls();
    r.notify(&n).await.unwrap();
    assert_eq!(slack.calls(), before, "none route delivered");

    n.job.annotations = [("alert".to_string(), "pagerduty:svc".to_string())].into();
    let err = r.notify(&n).await.unwrap_err();
    assert!(
        err.0.contains("unknown alert route \"pagerduty:svc\""),
        "unknown route err = {err}"
    );
    let unconfigured = Router {
        default: "slack".into(),
        ..Default::default()
    };
    assert!(
        unconfigured
            .notify(&test_notification())
            .await
            .unwrap_err()
            .0
            .contains("no slack webhook configured")
    );
    let unconfigured = Router {
        default: "webhook".into(),
        ..Default::default()
    };
    assert!(
        unconfigured
            .notify(&test_notification())
            .await
            .unwrap_err()
            .0
            .contains("no webhook configured")
    );
    assert!(Router::default().routes(&n.job) == ["pagerduty:svc"]);
    assert!(Router::default().routes(&JobSpec::default()).is_empty());
}

#[tokio::test]
async fn async_notifier() {
    let rec = Arc::new(Recorder::default());
    let a = AsyncNotifier::new(rec.clone(), 10);
    for _ in 0..5 {
        a.notify(&test_notification()).await.unwrap();
    }
    a.close(Duration::from_secs(5)).await.unwrap();
    assert_eq!(rec.all().len(), 5);
    assert!(
        a.notify(&test_notification()).await.is_err(),
        "Notify after Close succeeded"
    );
    a.close(Duration::from_secs(5)).await.expect("second Close");
}

struct Blocking;

impl Notifier for Blocking {
    fn notify<'a>(&'a self, _n: &'a Notification) -> BoxFuture<'a, Result<(), NotifyError>> {
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn async_notifier_queue_full_and_close_timeout() {
    let failing = Arc::new(Recorder::default());
    *failing.err.lock().unwrap() = Some("boom".into());
    let logged = AsyncNotifier::new(failing, 1);
    logged.notify(&test_notification()).await.unwrap();
    logged.close(Duration::from_secs(5)).await.unwrap(); // delivery error is logged, not returned

    let a = AsyncNotifier::new(Arc::new(Blocking), 1);
    let mut full = false;
    for _ in 0..5 {
        tokio::task::yield_now().await;
        if let Err(e) = a.notify(&test_notification()).await {
            assert_eq!(e.0, "notification queue full");
            full = true;
        }
    }
    assert!(full, "queue never reported full");
    assert_eq!(
        a.close(Duration::from_millis(20)).await,
        Err(CloseTimeout),
        "in-flight delivery cancelled"
    );
}

#[tokio::test]
async fn nop_and_text() {
    assert!(NopNotifier.notify(&test_notification()).await.is_ok());
    let mut n = test_notification();
    (n.job.name, n.job.host) = (String::new(), String::new());
    assert_eq!(n.text(), "ALERT [failed] web1:backup: exit 2");
    n.event = Event::Resolved;
    assert_eq!(n.text(), "RESOLVED [failed] web1:backup");
}
