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
    let mail = Arc::new(Recorder::default());
    let pd = Arc::new(Recorder::default());
    let r = Router {
        webhook: Some(web.clone()),
        slack: Some(SlackNotifier::new(&slack.url, "")),
        email: Some(mail.clone()),
        pagerduty: Some(pd.clone()),
        default: "webhook".into(),
        ..Default::default()
    };

    let mut n = test_notification();
    r.notify(&n).await.unwrap();
    assert!(
        web.all().len() == 1 && slack.calls() == 0,
        "default route not webhook-only"
    );

    // A job's alert= (written by the host's agent) may not pick a Slack channel or user: the
    // route is rejected and the default route applies. The operator's default route may.
    for literal in ["slack:#ops", "slack:@ceo", "slack:C0123"] {
        n.job.annotations = [("alert".to_string(), literal.to_string())].into();
        web.reset();
        r.notify(&n).await.unwrap();
        assert!(
            slack.calls() == 0 && web.all().len() == 1,
            "{literal}: slack calls={} webhook={}",
            slack.calls(),
            web.all().len()
        );
        let plan = r.plan(&n.job);
        assert!(
            plan.fallback
                && plan.rejected.len() == 1
                && plan.rejected[0].contains("is not allowed in alert="),
            "{literal}: {plan:?}"
        );
    }
    let operator = Router {
        default: "slack:#ops".into(),
        ..r.clone()
    };
    assert!(operator.check(&operator.default).is_empty());
    web.reset();
    operator.notify(&test_notification()).await.unwrap();
    let p: SlackPayload = slack.last();
    assert!(
        p.channel == "#ops" && web.all().is_empty(),
        "operator slack route: payload={p:?} webhook={}",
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

    n.job.annotations = [("alert".to_string(), "email, pagerduty".to_string())].into();
    web.reset();
    r.notify(&n).await.unwrap();
    assert!(
        mail.all().len() == 1 && pd.all().len() == 1 && web.all().is_empty(),
        "email+pagerduty route: email={} pagerduty={}",
        mail.all().len(),
        pd.all().len()
    );

    for (arg, want) in [
        (
            "email:boss@example.com",
            "unknown email destination \"boss@example.com\" (none are configured)",
        ),
        (
            "pagerduty:svc",
            "unknown pagerduty destination \"svc\" (none are configured)",
        ),
        (
            "webhook:x",
            "unknown webhook destination \"x\" (none are configured)",
        ),
        ("sms:svc", "unknown alert route \"sms:svc\""),
        ("none:x", "unknown alert route \"none:x\""),
    ] {
        n.job.annotations = [("alert".to_string(), arg.to_string())].into();
        web.reset();
        // Rejected routes fall back to the default route, so the alert is not lost.
        r.notify(&n).await.unwrap();
        assert_eq!(web.all().len(), 1, "{arg}: no fallback delivery");
        let plan = r.plan(&n.job);
        assert!(plan.fallback, "{arg}");
        assert_eq!(plan.rejected, [format!("route {arg}: {want}")]);
        assert_eq!(plan.routes.len(), 1);
        assert_eq!(plan.routes[0].route, "webhook");
    }
    assert_eq!(mail.all().len(), 1, "an agent cannot pick recipients");
    for (route, want) in [
        ("email", "no smtp server or -smtp-to recipients configured"),
        ("pagerduty", "no pagerduty routing key configured"),
    ] {
        let unconfigured = Router {
            default: route.into(),
            ..Default::default()
        };
        let err = unconfigured.notify(&test_notification()).await.unwrap_err();
        assert!(err.0.contains(want), "{route}: {err}");
    }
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
    assert!(Router::default().routes(&n.job) == ["none:x"]);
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

fn named(n: &Arc<Recorder>, description: &str) -> NamedDestination {
    NamedDestination {
        notifier: n.clone(),
        description: description.into(),
    }
}

fn with_alert(spec: &str) -> Notification {
    let mut n = test_notification();
    n.job.annotations = [("alert".to_string(), spec.to_string())].into();
    n
}

#[tokio::test]
async fn named_destinations() {
    let slack = Hook::start(0, 0).await;
    let (ops, db, audit, dba) = (
        Arc::new(Recorder::default()),
        Arc::new(Recorder::default()),
        Arc::new(Recorder::default()),
        Arc::new(Recorder::default()),
    );
    let web = Arc::new(Recorder::default());
    let r = Router {
        webhook: Some(web.clone()),
        slack: Some(SlackNotifier::new(&slack.url, "#general")),
        named: [
            ("email:ops".to_string(), named(&ops, "2 recipients")),
            ("pagerduty:db-oncall".to_string(), named(&db, "PagerDuty")),
            ("webhook:audit".to_string(), named(&audit, "webhook at x")),
            ("slack:dba".to_string(), named(&dba, "Slack, #dba")),
        ]
        .into(),
        default: "webhook".into(),
        ..Default::default()
    };

    // Each name reaches its own destination, and only it.
    r.notify(&with_alert(
        "email:ops, pagerduty:db-oncall,webhook:audit,slack:dba",
    ))
    .await
    .unwrap();
    assert!(
        ops.all().len() == 1
            && db.all().len() == 1
            && audit.all().len() == 1
            && dba.all().len() == 1
            && web.all().is_empty()
            && slack.calls() == 0
    );

    // Duplicates are delivered once; a channel literal is rejected next to names (the
    // default webhook route is added), the bare slack route still works.
    r.notify(&with_alert("email:ops,email:ops,slack:#ops,slack"))
        .await
        .unwrap();
    assert_eq!(ops.all().len(), 2);
    assert_eq!(slack.calls(), 1);
    assert_eq!(web.all().len(), 1, "fallback to the default route");
    let p: SlackPayload = slack.last();
    assert_eq!(p.channel, "#general", "bare slack uses the default channel");
    web.reset();

    // With Slack names configured, a bare word must be one of them.
    let plan = r.plan(&with_alert("slack:ops,email:ops").job);
    assert_eq!(
        plan.rejected,
        [
            "route slack:ops: unknown slack destination \"ops\" (configured: dba; channels start with # or @)"
        ]
    );
    assert!(plan.fallback);
    let routes: Vec<&str> = plan.routes.iter().map(|i| i.route.as_str()).collect();
    assert_eq!(
        routes,
        ["email:ops", "webhook"],
        "valid route kept, default added"
    );
    assert_eq!(plan.annotation.as_deref(), Some("slack:ops,email:ops"));
    assert_eq!(
        plan.routes[0],
        RouteInfo {
            route: "email:ops".into(),
            kind: "email".into(),
            name: "ops".into(),
            description: "2 recipients".into(),
        }
    );
    let err = r.plan(&with_alert("email:nope").job).rejected;
    assert_eq!(
        err,
        ["route email:nope: unknown email destination \"nope\" (configured: ops)"]
    );

    // A fallback route already present is not repeated.
    let routes: Vec<String> = r
        .plan(&with_alert("webhook,sms").job)
        .routes
        .into_iter()
        .map(|i| i.route)
        .collect();
    assert_eq!(routes, ["webhook"]);

    // No annotation: the default route, no fallback flag.
    let plan = r.plan(&test_notification().job);
    assert!(plan.annotation.is_none() && !plan.fallback && plan.rejected.is_empty());
    assert_eq!(plan.routes[0].description, "the -webhook-url webhook");

    assert!(r.check("webhook,email:ops,slack:@me,none").is_empty());
    assert_eq!(
        r.check("email,pagerduty"),
        [
            "route email: no smtp server or -smtp-to recipients configured",
            "route pagerduty: no pagerduty routing key configured"
        ]
    );

    let list = r.destinations();
    assert_eq!(list.default, "webhook");
    let got: Vec<(&str, &str)> = list
        .destinations
        .iter()
        .map(|i| (i.route.as_str(), i.description.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("webhook", "the -webhook-url webhook"),
            ("slack", "Slack channel #general"),
            ("email:ops", "2 recipients"),
            ("pagerduty:db-oncall", "PagerDuty"),
            ("slack:dba", "Slack, #dba"),
            ("webhook:audit", "webhook at x"),
        ]
    );
    let v = serde_json::to_value(&list).unwrap();
    assert_eq!(
        v["destinations"][0],
        serde_json::json!({"route": "webhook", "kind": "webhook", "description": "the -webhook-url webhook"})
    );
}

#[tokio::test]
async fn rejected_routes_without_a_default_fail_and_delivery_errors_are_joined() {
    let failing = Arc::new(Recorder::default());
    *failing.err.lock().unwrap() = Some("boom".into());
    let mut r = Router {
        named: [("email:ops".to_string(), named(&failing, "x"))].into(),
        ..Default::default()
    };
    let err = r.notify(&with_alert("email:typo")).await.unwrap_err();
    assert!(
        err.0.contains("unknown email destination \"typo\""),
        "{err}"
    );
    let err = r.notify(&with_alert("email:ops")).await.unwrap_err();
    assert_eq!(err.0, "route email:ops: boom");
    // "none" is a valid route: nothing delivered and nothing to report.
    r.notify(&with_alert("none")).await.unwrap();
    r.default = "none".into();
    r.notify(&with_alert("bogus")).await.unwrap();
    let plan = r.plan(&with_alert("bogus").job);
    assert!(plan.fallback && plan.routes[0].description == "no alerts");
    // Legacy: without Slack names, slack:X is a channel literal, for the operator's default
    // route only; in alert= it is rejected.
    let slack = Hook::start(0, 0).await;
    r.slack = Some(SlackNotifier::new(&slack.url, ""));
    r.notify(&with_alert("slack:C0123,slack")).await.unwrap();
    let p: SlackPayload = slack.last();
    assert_eq!(p.channel, "");
    let plan = r.plan(&with_alert("slack:C0123,slack").job);
    assert_eq!(plan.routes[0].description, "Slack, the webhook's channel");
    assert!(plan.rejected[0].contains("\"C0123\" is not allowed in alert="));
    assert_eq!(slack.calls(), 1);
    r.default = "slack:C0123".into();
    let plan = r.plan(&test_notification().job);
    assert_eq!(plan.routes[0].description, "Slack channel C0123");
}

#[tokio::test]
async fn webhook_and_slack_links_with_public_url() {
    let mut n = test_notification();
    n.alert.message = "<!channel> & <https://evil|click>".into();
    let w = WebhookNotifier::new("http://unused").with_public_url("https://tickd.example.com/");
    let p = w.payload(&n);
    assert_eq!(p.url, "https://tickd.example.com/#job=web1%3Abackup");
    let v = serde_json::to_value(&p).unwrap();
    assert_eq!(v["url"], "https://tickd.example.com/#job=web1%3Abackup");
    assert_eq!(v["event"], "opened");
    let back: WebhookPayload = serde_json::from_value(v).unwrap();
    assert_eq!(back, p);
    // Without -public-url the field is absent, as before.
    let v = serde_json::to_value(WebhookNotifier::new("http://x").payload(&n)).unwrap();
    assert!(v.get("url").is_none(), "{v}");

    let h = Hook::start(0, 0).await;
    let s = SlackNotifier::new(&h.url, "#ops").with_public_url("https://tickd.example.com");
    s.notify(&n).await.unwrap();
    let p: SlackPayload = h.last();
    assert_eq!(
        p.text,
        ":rotating_light: ALERT [failed] backup on web1: &lt;!channel&gt; &amp; &lt;https://evil|click&gt; <https://tickd.example.com/#job=web1%3Abackup|View in tickd>"
    );
    assert_eq!(p.channel, "#ops");
    n.event = Event::Resolved;
    let p = SlackNotifier::new("http://x", "").payload(&n, "");
    assert_eq!(
        p.text,
        ":white_check_mark: RESOLVED [failed] backup on web1"
    );
    assert_eq!(slack_escape("a<b>&c"), "a&lt;b&gt;&amp;c");
}
