//! Port of cmd/tickd/main_test.go. The server binds 127.0.0.1:0 only and is shut down by
//! every test that starts it.
use super::*;
use std::collections::HashMap;
use std::sync::Mutex;
use tick_api::{HostToken, JobSpec, JobStatus};

fn env(m: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: HashMap<String, String> = m
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |k: &str| m.get(k).cloned()
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

#[test]
fn parse_config_defaults_env_and_flags() {
    let c = parse_config(&[], &env(&[])).unwrap();
    assert!(
        c.listen == ":8080"
            && c.db == "tickd.db"
            && c.eval_interval == Duration::from_secs(30)
            && c.grace == jiff::SignedDuration::from_mins(5)
            && c.alert_default.is_empty()
            && c.default_tz == "UTC"
            && c.max_body_bytes == tick_controlplane::server::DEFAULT_MAX_BODY_BYTES,
        "defaults = {c:?}"
    );
    let e = env(&[
        ("TICKD_ADMIN_TOKEN", "env-admin"),
        ("TICKD_DB", "/var/lib/tickd/db"),
        ("TICKD_WEBHOOK_URL", "https://hooks.example/x"),
        ("TICKD_SLACK_WEBHOOK_URL", "https://hooks.slack.example/y"),
        ("TICKD_GRACE", "10m"),
        ("TICKD_EVAL_INTERVAL", "not-a-duration"),
    ]);
    let c = parse_config(&args(&["-db", "/tmp/flag.db", "-eval-interval", "1m"]), &e).unwrap();
    assert!(
        c.admin_token == "env-admin"
            && c.db == "/tmp/flag.db"
            && c.eval_interval == Duration::from_secs(60)
            && c.grace == jiff::SignedDuration::from_mins(10)
            && c.alert_default == "webhook,slack",
        "env+flags = {c:?}"
    );
    let c = parse_config(&[], &e).unwrap();
    assert_eq!(
        c.eval_interval,
        Duration::from_secs(30),
        "an invalid env duration falls back to the default"
    );
    let c = parse_config(
        &args(&["--listen=127.0.0.1:9", "-alert-default", "none", "--"]),
        &env(&[]),
    )
    .unwrap();
    assert!(
        c.listen == "127.0.0.1:9" && c.alert_default == "none",
        "{c:?}"
    );
    for bad in [
        &["-grace", "0s"][..],
        &["extra"],
        &["-nope"],
        &["-db"],
        &["-grace", "soon"],
        &["-max-body", "big"],
        &["--", "x"],
        &["-"],
    ] {
        assert!(
            matches!(
                parse_config(&args(bad), &env(&[])),
                Err(ConfigError::Invalid(_))
            ),
            "parse_config({bad:?}) accepted"
        );
    }
    for h in ["-h", "-help", "--help"] {
        let Err(ConfigError::Help(u)) = parse_config(&args(&[h]), &env(&[])) else {
            panic!("{h}: no help")
        };
        assert!(
            u.contains("-admin-token value") && u.contains("$TICKD_ADMIN_TOKEN"),
            "{u}"
        );
    }
    assert_eq!(listen_addr(":8080"), "0.0.0.0:8080");
    assert_eq!(listen_addr("127.0.0.1:0"), "127.0.0.1:0");
}

/// Captures `tracing` output of the current thread (the test runtime is single-threaded, so
/// every task tickd spawns logs here).
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        let w = self.clone();
        let g = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || w.clone())
                .with_ansi(false)
                .finish(),
        );
        // Tests without a subscriber run the same callsites in parallel; one cached as
        // "never" before this subscriber existed would otherwise stay silent here.
        tracing::callsite::rebuild_interest_cache();
        g
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

// Starts tickd on an ephemeral loopback port, exercises the API with a real SQLite file, and
// checks graceful shutdown. It never binds a fixed port.
#[tokio::test]
async fn run_serves_and_shuts_down() {
    let logs = Logs::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tickd.db").to_string_lossy().into_owned();
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let a = args(&[
        "-listen",
        "127.0.0.1:0",
        "-db",
        &db,
        "-eval-interval",
        "1ms",
    ]);
    let server = tokio::spawn(async move {
        let e = env(&[
            ("TICKD_ADMIN_TOKEN", "adm"),
            ("TICKD_WEBHOOK_URL", "http://127.0.0.1:1/hook"),
            ("TICKD_SLACK_WEBHOOK_URL", "http://127.0.0.1:1/slack"),
        ]);
        let on_listen: Box<dyn FnOnce(SocketAddr) + Send> = Box::new(move |a| {
            let _ = addr_tx.send(a);
        });
        run(
            &a,
            &e,
            async { stop_rx.await.unwrap_or(()) },
            Some(on_listen),
        )
        .await
    });
    let addr = tokio::time::timeout(Duration::from_secs(10), addr_rx)
        .await
        .expect("tickd did not start")
        .unwrap();
    let base = format!("http://{addr}");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let call = |method: reqwest::Method, path: &str, tok: &str, body: Option<serde_json::Value>| {
        let mut req = client.request(method, format!("{base}{path}"));
        if !tok.is_empty() {
            req = req.bearer_auth(tok);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        req.send()
    };
    let r = call(reqwest::Method::GET, "/healthz", "", None)
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "healthz");
    let r = call(reqwest::Method::POST, "/v1/hosts/web1/token", "adm", None)
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "mint token");
    let ht: HostToken = r.json().await.unwrap();
    let jobs = vec![JobSpec {
        id: "web1:a".into(),
        schedule: "*/5 * * * *".into(),
        ..Default::default()
    }];
    let r = call(
        reqwest::Method::PUT,
        "/v1/hosts/web1/jobs",
        &ht.token,
        Some(serde_json::to_value(&jobs).unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 200, "push");
    let r = call(reqwest::Method::GET, "/v1/jobs", "adm", None)
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let got: Vec<JobStatus> = r.json().await.unwrap();
    assert_eq!(got.len(), 1, "jobs = {got:?}");
    tokio::time::sleep(Duration::from_millis(5)).await; // let the eval loop tick

    drop(client); // close keep-alive connections first
    stop_tx.send(()).unwrap();
    let res = tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("tickd did not shut down")
        .unwrap();
    res.unwrap();
    let text = logs.text();
    assert!(
        text.contains("tickd listening") && text.contains("tickd shutting down"),
        "logs:\n{text}"
    );
}

#[tokio::test]
async fn run_rejects_bad_config() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("x.db").to_string_lossy().into_owned();
    let err = run(
        &args(&["-default-tz", "Nowhere/Land", "-db", &db]),
        &env(&[]),
        async {},
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Timezone(_)),
        "bad timezone accepted: {err}"
    );
    assert!(err.to_string().starts_with("-default-tz:"));
    let err = run(&args(&["-nope"]), &env(&[]), async {}, None)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err}");
    let err = run(
        &args(&["-db", "/nonexistent/dir/x.db"]),
        &env(&[]),
        async {},
        None,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Store(_)), "{err}");
    let err = run(
        &args(&["-db", &db, "-listen", "256.0.0.1:0"]),
        &env(&[]),
        async {},
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Listen(..)) && err.to_string().contains("256.0.0.1:0"),
        "{err}"
    );
}

#[tokio::test]
async fn run_without_admin_token_warns_and_stops_at_once() {
    let logs = Logs::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("x.db").to_string_lossy().into_owned();
    run(
        &args(&["-db", &db, "-listen", "127.0.0.1:0"]),
        &env(&[]),
        async {},
        None,
    )
    .await
    .unwrap();
    assert!(
        logs.text().contains("no admin token configured"),
        "{}",
        logs.text()
    );
}

#[test]
fn parse_config_alerting_flags_env_and_secret_files() {
    let dir = tempfile::tempdir().unwrap();
    let pw = dir.path().join("smtp-pass");
    std::fs::write(&pw, "from-file\n").unwrap();
    let rk = dir.path().join("pd-key");
    std::fs::write(&rk, " key-from-file \n").unwrap();
    let e = env(&[
        ("TICKD_SMTP_HOST", "smtp.example.com"),
        ("TICKD_SMTP_FROM", "tickd <tickd@example.com>"),
        ("TICKD_SMTP_TO", "ops@example.com, ,oncall@example.com"),
        ("TICKD_SMTP_USERNAME", "tickd"),
        ("TICKD_SMTP_PASSWORD", "from-env"),
        ("TICKD_PAGERDUTY_ROUTING_KEY", "key-from-env"),
        ("TICKD_PUBLIC_URL", "https://tickd.example.com/"),
    ]);
    let c = parse_config(&[], &e).unwrap();
    assert_eq!(c.smtp.host, "smtp.example.com");
    assert_eq!(c.smtp.to, ["ops@example.com", "oncall@example.com"]);
    assert_eq!(c.smtp.password.0, "from-env");
    assert_eq!(c.smtp.security, tick_controlplane::SmtpSecurity::StartTls);
    assert_eq!(c.smtp.port, 0);
    assert_eq!(c.pagerduty.routing_key.0, "key-from-env");
    assert_eq!(c.public_url, "https://tickd.example.com");
    assert_eq!(c.alert_default, "email,pagerduty");
    let dbg = format!("{c:?}");
    assert!(
        !dbg.contains("from-env") && !dbg.contains("key-from-env") && dbg.contains("<redacted>"),
        "{dbg}"
    );

    let pwf = pw.to_string_lossy().into_owned();
    let rkf = rk.to_string_lossy().into_owned();
    let c = parse_config(
        &args(&[
            "-smtp-password-file",
            &pwf,
            "-pagerduty-routing-key-file",
            &rkf,
            "-smtp-tls",
            "tls",
            "-smtp-port",
            "2465",
            "-pagerduty-url",
            "http://127.0.0.1:9/enqueue",
        ]),
        &e,
    )
    .unwrap();
    assert_eq!(c.smtp.password.0, "from-file");
    assert_eq!(c.pagerduty.routing_key.0, "key-from-file");
    assert_eq!(c.smtp.security, tick_controlplane::SmtpSecurity::Tls);
    assert_eq!(c.smtp.port, 2465);
    assert_eq!(c.pagerduty.url, "http://127.0.0.1:9/enqueue");
    assert_eq!(format!("{:?}", config::Secret::default()), "\"\"");

    let c = parse_config(&[], &env(&[])).unwrap();
    assert!(
        c.smtp.host.is_empty() && c.pagerduty.routing_key.is_empty() && c.public_url.is_empty()
    );

    for (bad, extra, want) in [
        (&["-smtp-tls", "maybe"][..], &[][..], "-smtp-tls"),
        (&["-smtp-port", "0"], &[], "-smtp-port"),
        (&["-smtp-port", "70000"], &[], "-smtp-port"),
        (
            &["-smtp-password-file", "/nonexistent/pw"],
            &[],
            "-smtp-password-file",
        ),
        (
            &["-pagerduty-routing-key-file", "/nonexistent/k"],
            &[],
            "-pagerduty-routing-key-file",
        ),
        (&["-public-url", "tickd.example.com"], &[], "-public-url"),
        (&["-smtp-host", "mx"], &[], "needs -smtp-from and -smtp-to"),
        (
            &[
                "-smtp-host",
                "mx",
                "-smtp-from",
                "a@b.c",
                "-smtp-to",
                "d@e.f",
                "-smtp-username",
                "u",
            ],
            &[],
            "set together",
        ),
        (
            &[
                "-smtp-host",
                "mx",
                "-smtp-from",
                "a@b.c",
                "-smtp-to",
                "d@e.f",
            ],
            &[("TICKD_SMTP_PASSWORD", "p")][..],
            "set together",
        ),
    ] {
        match parse_config(&args(bad), &env(extra)) {
            Err(ConfigError::Invalid(m)) => assert!(m.contains(want), "{bad:?}: {m}"),
            other => panic!("{bad:?}: {other:?}"),
        }
    }
    let u = config::usage();
    for want in [
        "-smtp-host value",
        "$TICKD_SMTP_TO",
        "$TICKD_SMTP_PASSWORD\n",
        "$TICKD_PAGERDUTY_ROUTING_KEY\n",
        "-pagerduty-url value",
        "-public-url value",
    ] {
        assert!(u.contains(want), "usage lacks {want:?}:\n{u}");
    }
    assert!(!u.contains("-smtp-password value") && !u.contains("-pagerduty-routing-key value"));
}

/// A minimal SMTP sink on 127.0.0.1:0: answers every command and collects each message.
async fn fake_smtp() -> (u16, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = ln.local_addr().unwrap().port();
    let mails = Arc::new(Mutex::new(Vec::new()));
    let m = mails.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = ln.accept().await {
            let m = m.clone();
            tokio::spawn(async move {
                let (r, mut w) = sock.into_split();
                let mut r = BufReader::new(r);
                let _ = w.write_all(b"220 fake\r\n").await;
                let mut line = String::new();
                loop {
                    line.clear();
                    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let up = line.trim_end().to_ascii_uppercase();
                    let reply: &[u8] = if up.starts_with("EHLO") {
                        b"250-fake\r\n250 8BITMIME\r\n"
                    } else if up == "DATA" {
                        let _ = w.write_all(b"354 go\r\n").await;
                        let mut data = String::new();
                        loop {
                            line.clear();
                            if r.read_line(&mut line).await.unwrap_or(0) == 0 || line == ".\r\n" {
                                break;
                            }
                            data += &line;
                        }
                        m.lock().unwrap().push(data);
                        b"250 queued\r\n"
                    } else if up == "QUIT" {
                        let _ = w.write_all(b"221 bye\r\n").await;
                        return;
                    } else {
                        b"250 ok\r\n"
                    };
                    if w.write_all(reply).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, mails)
}

/// A fake PagerDuty Events API on 127.0.0.1:0 that answers 202 and keeps the bodies.
async fn fake_pagerduty() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let app = axum::Router::new().route(
        "/v2/enqueue",
        axum::routing::post(move |body: axum::body::Bytes| {
            let g = g.clone();
            async move {
                g.lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap_or_default());
                (
                    axum::http::StatusCode::ACCEPTED,
                    r#"{"status":"success","message":"Event processed"}"#,
                )
            }
        }),
    );
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v2/enqueue", ln.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ln, app).await.ok() });
    (url, got)
}

async fn wait_for(what: &str, f: impl Fn() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

// End to end: a failed run opens an alert that reaches email and PagerDuty; a later success
// resolves it in PagerDuty with the same dedup key. The web UI is served from the same port.
#[tokio::test]
async fn run_delivers_email_and_pagerduty_and_serves_ui() {
    let (smtp_port, mails) = fake_smtp().await;
    let (pd_url, events) = fake_pagerduty().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tickd.db").to_string_lossy().into_owned();
    let port = smtp_port.to_string();
    let a = args(&[
        "-listen",
        "127.0.0.1:0",
        "-db",
        &db,
        "-smtp-host",
        "127.0.0.1",
        "-smtp-port",
        &port,
        "-smtp-tls",
        "plain",
        "-smtp-from",
        "tickd@example.com",
        "-smtp-to",
        "ops@example.com",
        "-pagerduty-url",
        &pd_url,
        "-public-url",
        "http://tickd.test",
    ]);
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let e = env(&[
            ("TICKD_ADMIN_TOKEN", "adm"),
            ("TICKD_PAGERDUTY_ROUTING_KEY", "rk-test"),
        ]);
        let on_listen: Box<dyn FnOnce(SocketAddr) + Send> = Box::new(move |a| {
            let _ = addr_tx.send(a);
        });
        run(
            &a,
            &e,
            async { stop_rx.await.unwrap_or(()) },
            Some(on_listen),
        )
        .await
    });
    let addr = tokio::time::timeout(Duration::from_secs(10), addr_rx)
        .await
        .expect("tickd did not start")
        .unwrap();
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    let ui = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(ui.status(), 200);
    assert!(
        ui.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .starts_with("default-src 'none'")
    );
    assert!(ui.text().await.unwrap().contains("/ui/app.js"));

    let post = |status: &str, id: &str| {
        let body = serde_json::json!([{"run": {
            "id": id, "job_id": "web1:backup", "host": "web1",
            "started": "2026-12-24T10:00:00Z", "finished": "2026-12-24T10:00:05Z",
            "status": status, "exit_code": if status == "failed" { 3 } else { 0 },
            "reason": if status == "failed" { "exit status 3" } else { "" },
        }}]);
        client
            .post(format!("{base}/v1/runs"))
            .bearer_auth("adm")
            .json(&body)
            .send()
    };
    assert_eq!(post("failed", "r1").await.unwrap().status(), 200);
    wait_for("email", || !mails.lock().unwrap().is_empty()).await;
    wait_for("pagerduty trigger", || !events.lock().unwrap().is_empty()).await;
    // Unfold headers and undo quoted-printable soft breaks and `=3D`.
    let mail = mails.lock().unwrap()[0]
        .replace("\r\n ", " ")
        .replace("=\r\n", "")
        .replace("=3D", "=");
    assert!(
        mail.contains("Subject: [tickd] ALERT [failed] web1:backup on web1")
            && mail.contains("View in tickd: http://tickd.test/#job=web1%3Abackup"),
        "{mail}"
    );
    let trig = events.lock().unwrap()[0].clone();
    assert_eq!(trig["event_action"], "trigger");
    assert_eq!(trig["routing_key"], "rk-test");
    let key = trig["dedup_key"].as_str().unwrap().to_string();
    assert!(
        key.starts_with("tickd:al_") || key.starts_with("tickd:"),
        "{key}"
    );

    assert_eq!(post("succeeded", "r2").await.unwrap().status(), 200);
    wait_for("pagerduty resolve", || events.lock().unwrap().len() >= 2).await;
    let res = events.lock().unwrap()[1].clone();
    assert_eq!(res["event_action"], "resolve");
    assert_eq!(res["dedup_key"], key.as_str());
    wait_for("resolved email", || mails.lock().unwrap().len() >= 2).await;

    drop(client);
    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("tickd did not shut down")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn run_rejects_bad_smtp_addresses() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("x.db").to_string_lossy().into_owned();
    let err = run(
        &args(&[
            "-db",
            &db,
            "-listen",
            "127.0.0.1:0",
            "-smtp-host",
            "mx",
            "-smtp-from",
            "not an address",
            "-smtp-to",
            "ops@example.com",
        ]),
        &env(&[]),
        async {},
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Alerting(_)) && err.to_string().contains("invalid from address"),
        "{err}"
    );
    let cfg = parse_config(&args(&["-public-url", "https://x.example"]), &env(&[])).unwrap();
    let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
    assert_eq!(ui_url(&cfg, a), "https://x.example/");
    let cfg = parse_config(&[], &env(&[])).unwrap();
    assert_eq!(ui_url(&cfg, a), "http://127.0.0.1:1/");
}

fn write(dir: &std::path::Path, name: &str, text: &str) -> String {
    let p = dir.join(name);
    std::fs::write(&p, text).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn parse_config_destinations_and_smtp_ca_file() {
    let dir = tempfile::tempdir().unwrap();
    let dest = write(
        dir.path(),
        "destinations.toml",
        r##"
[email.ops]
to = ["ops@example.com"]
[pagerduty.db]
routing_key_env = "PD_DB"
[webhook.audit]
url = "https://audit.example.com/hook"
[slack.dba]
channel = "#dba"
"##,
    );
    let ca = write(dir.path(), "ca.pem", "-----BEGIN CERTIFICATE-----\n");
    let kv = [("PD_DB", "rk-db"), ("TICKD_DESTINATIONS", dest.as_str())];
    let e = env(&kv);
    let base = [
        "-smtp-host",
        "mx",
        "-smtp-from",
        "t@example.com",
        "-slack-webhook-url",
        "https://hooks.slack.com/x",
        "-smtp-ca-file",
        &ca,
    ];
    let c = parse_config(&args(&base), &e).unwrap();
    assert_eq!(c.destinations_file, dest);
    assert_eq!(
        c.destinations.routes(),
        ["email:ops", "pagerduty:db", "webhook:audit", "slack:dba"]
    );
    assert_eq!(c.destinations.pagerduty["db"].routing_key, "rk-db");
    assert!(c.smtp.to.is_empty(), "-smtp-to optional with email lists");
    assert_eq!(c.smtp.ca_pem, b"-----BEGIN CERTIFICATE-----\n");
    assert_eq!(
        c.alert_default, "slack",
        "no -smtp-to: email is not a default route"
    );
    assert!(!format!("{c:?}").contains("rk-db"));

    for (bad, want) in [
        (
            vec!["-destinations", "/nonexistent/d.toml"],
            "-destinations \"/nonexistent/d.toml\": ",
        ),
        (
            vec!["-smtp-tls", "plain"],
            "-smtp-ca-file needs -smtp-tls starttls or tls",
        ),
        (
            vec!["-smtp-ca-file", "/nonexistent/ca.pem"],
            "-smtp-ca-file \"/nonexistent/ca.pem\"",
        ),
    ] {
        let a: Vec<&str> = base.iter().copied().chain(bad.iter().copied()).collect();
        match parse_config(&args(&a), &e) {
            Err(ConfigError::Invalid(m)) => assert!(m.contains(want), "{bad:?}: {m}"),
            other => panic!("{bad:?}: {other:?}"),
        }
    }
    // Email lists need an SMTP server; Slack names need some webhook.
    match parse_config(&[], &e) {
        Err(ConfigError::Invalid(m)) => {
            assert_eq!(m, "-destinations: email lists (ops) need -smtp-host")
        }
        other => panic!("{other:?}"),
    }
    let only_slack = write(dir.path(), "s.toml", "[slack.dba]\nchannel = \"#dba\"\n");
    match parse_config(&args(&["-destinations", &only_slack]), &env(&[])) {
        Err(ConfigError::Invalid(m)) => assert!(
            m.contains("[slack.dba] has no webhook_url_file or webhook_url_env"),
            "{m}"
        ),
        other => panic!("{other:?}"),
    }
    // Without email lists -smtp-to stays required.
    match parse_config(
        &args(&["-smtp-host", "mx", "-smtp-from", "a@b.c"]),
        &env(&[]),
    ) {
        Err(ConfigError::Invalid(m)) => assert!(m.contains("needs -smtp-from and -smtp-to"), "{m}"),
        other => panic!("{other:?}"),
    }
    let u = config::usage();
    for want in [
        "-destinations value",
        "$TICKD_DESTINATIONS",
        "-smtp-ca-file value",
        "$TICKD_SMTP_CA_FILE",
    ] {
        assert!(u.contains(want), "usage lacks {want:?}");
    }
}

#[test]
fn alert_router_builds_named_destinations_and_checks_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let dest = write(
        dir.path(),
        "d.toml",
        r##"
[email.ops]
to = ["ops@example.com", "oncall@example.com"]
[email.one]
to = ["one@example.com"]
from = "other <other@example.com>"
[pagerduty.db]
routing_key_env = "PD_DB"
url = "http://127.0.0.1:9/enqueue"
[pagerduty.web]
routing_key_env = "PD_DB"
[webhook.audit]
url = "https://user:pw@audit.example.com/hook?token=t"
[slack.dba]
channel = "#dba"
webhook_url_env = "SLACK_DBA"
[slack.room]
"##,
    );
    let kv = [
        ("PD_DB", "rk-db"),
        ("SLACK_DBA", "https://hooks.slack.com/dba"),
        ("TICKD_DESTINATIONS", dest.as_str()),
        ("TICKD_SLACK_WEBHOOK_URL", "https://hooks.slack.com/main"),
        ("TICKD_SMTP_HOST", "mx"),
        ("TICKD_SMTP_FROM", "t@example.com"),
    ];
    let e = env(&kv);
    let cfg = parse_config(&args(&["-alert-default", "email:ops,slack:dba"]), &e).unwrap();
    let r = alert_router(&cfg).unwrap();
    assert!(r.email.is_none() && r.slack.is_some());
    let got: Vec<(String, String)> = r
        .destinations()
        .destinations
        .into_iter()
        .map(|i| (i.route, i.description))
        .collect();
    let want = [
        ("slack", "Slack, the webhook's channel"),
        ("email:one", "1 recipient: one@example.com"),
        (
            "email:ops",
            "2 recipients: ops@example.com, oncall@example.com",
        ),
        (
            "pagerduty:db",
            "PagerDuty service (routing key from $PD_DB)",
        ),
        (
            "pagerduty:web",
            "PagerDuty service (routing key from $PD_DB)",
        ),
        ("slack:dba", "Slack, #dba via its own webhook"),
        (
            "slack:room",
            "Slack, the webhook's channel via the -slack-webhook-url webhook",
        ),
        ("webhook:audit", "webhook at https://audit.example.com"),
    ];
    let want: Vec<(String, String)> = want
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
    assert_eq!(got, want);
    let all = format!("{:?}", r.destinations());
    assert!(!all.contains("rk-db") && !all.contains("token=t") && !all.contains("pw@"));

    for (default, want) in [
        (
            "webhook",
            "-alert-default \"webhook\": route webhook: no webhook configured",
        ),
        (
            "email:nope",
            "unknown email destination \"nope\" (configured: one, ops)",
        ),
    ] {
        let cfg = parse_config(&args(&["-alert-default", default]), &e).unwrap();
        match alert_router(&cfg) {
            Err(Error::Alerting(m)) => assert!(m.contains(want), "{default}: {m}"),
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("{default}: accepted"),
        }
    }
    let bad = write(dir.path(), "bad.toml", "[email.ops]\nto = [\"@@\"]\n");
    let cfg = parse_config(&args(&["-destinations", &bad]), &e).unwrap();
    match alert_router(&cfg) {
        Err(Error::Alerting(m)) => assert!(
            m.starts_with("[email.ops]: smtp: invalid to address"),
            "{m}"
        ),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("bad address accepted"),
    }
}

/// A JSON webhook receiver on 127.0.0.1:0.
async fn fake_hook() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let app = axum::Router::new().fallback(move |body: axum::body::Bytes| {
        let g = g.clone();
        async move {
            g.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap_or_default());
            "ok"
        }
    });
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", ln.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(ln, app).await.ok() });
    (url, got)
}

// Named destinations end to end: an inventory push with a typo is accepted with a warning and
// an audit entry, the alert reaches the named email list and PagerDuty service plus the default
// route (a named webhook, whose JSON carries the UI link), and a restart with the email list
// removed logs the job whose route no longer resolves.
#[tokio::test]
async fn run_routes_alerts_to_named_destinations() {
    let (smtp_port, mails) = fake_smtp().await;
    let (pd_url, events) = fake_pagerduty().await;
    let (hook_url, hooks) = fake_hook().await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tickd.db").to_string_lossy().into_owned();
    let dest = write(
        dir.path(),
        "d.toml",
        &format!(
            "[email.ops]\nto = [\"ops@example.com\"]\n[pagerduty.db]\nrouting_key_env = \"PD_DB\"\nurl = \"{pd_url}\"\n[webhook.audit]\nurl = \"{hook_url}\"\n"
        ),
    );
    let port = smtp_port.to_string();
    let a = args(&[
        "-listen",
        "127.0.0.1:0",
        "-db",
        &db,
        "-smtp-host",
        "127.0.0.1",
        "-smtp-port",
        &port,
        "-smtp-tls",
        "plain",
        "-smtp-from",
        "tickd@example.com",
        "-destinations",
        &dest,
        "-alert-default",
        "webhook:audit",
        "-public-url",
        "http://tickd.test",
    ]);
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let a2 = a.clone();
    let server = tokio::spawn(async move {
        let e = env(&[("TICKD_ADMIN_TOKEN", "adm"), ("PD_DB", "rk-db")]);
        let on_listen: Box<dyn FnOnce(SocketAddr) + Send> = Box::new(move |a| {
            let _ = addr_tx.send(a);
        });
        run(
            &a2,
            &e,
            async { stop_rx.await.unwrap_or(()) },
            Some(on_listen),
        )
        .await
    });
    let addr = tokio::time::timeout(Duration::from_secs(10), addr_rx)
        .await
        .expect("tickd did not start")
        .unwrap();
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let tok: HostToken = client
        .post(format!("{base}/v1/hosts/web1/token"))
        .bearer_auth("adm")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job = JobSpec {
        id: "web1:backup".into(),
        host: "web1".into(),
        name: "backup".into(),
        annotations: [(
            "alert".to_string(),
            "email:ops,pagerduty:db,email:typo".to_string(),
        )]
        .into(),
        ..Default::default()
    };
    let res: serde_json::Value = client
        .put(format!("{base}/v1/hosts/web1/jobs"))
        .bearer_auth(&tok.token)
        .json(&[job])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(res["added"], 1);
    let warning = res["warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("unknown email destination \"typo\" (configured: ops)")
            && warning.contains("default route \"webhook:audit\""),
        "{res}"
    );

    let dests: serde_json::Value = client
        .get(format!("{base}/v1/destinations"))
        .bearer_auth("adm")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let text = dests.to_string();
    assert!(
        text.contains("\"email:ops\"") && text.contains("pagerduty:db"),
        "{text}"
    );
    assert!(!text.contains("rk-db"), "secret leaked: {text}");
    let plan: serde_json::Value = client
        .get(format!("{base}/v1/jobs/web1%3Abackup/routes"))
        .bearer_auth("adm")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(plan["fallback"], true, "{plan}");
    assert_eq!(plan["routes"].as_array().unwrap().len(), 3, "{plan}");

    let run_body = serde_json::json!([{"run": {
        "id": "r1", "job_id": "web1:backup", "host": "web1",
        "started": "2026-12-24T10:00:00Z", "finished": "2026-12-24T10:00:05Z",
        "status": "failed", "exit_code": 3, "reason": "exit status 3",
    }}]);
    let st = client
        .post(format!("{base}/v1/runs"))
        .bearer_auth(&tok.token)
        .json(&run_body)
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(st, 200);
    wait_for("email", || !mails.lock().unwrap().is_empty()).await;
    wait_for("pagerduty", || !events.lock().unwrap().is_empty()).await;
    wait_for("webhook", || !hooks.lock().unwrap().is_empty()).await;
    assert!(mails.lock().unwrap()[0].contains("To: ops@example.com"));
    assert_eq!(events.lock().unwrap()[0]["routing_key"], "rk-db");
    let hook = hooks.lock().unwrap()[0].clone();
    assert_eq!(
        hook["url"], "http://tickd.test/#job=web1%3Abackup",
        "{hook}"
    );
    assert_eq!(hook["event"], "opened");

    drop(client);
    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("tickd did not shut down")
        .unwrap()
        .unwrap();

    // Restart without the email list: the stored job's route is reported at startup.
    write(
        dir.path(),
        "d.toml",
        &format!(
            "[email.dev]\nto = [\"dev@example.com\"]\n[pagerduty.db]\nrouting_key_env = \"PD_DB\"\n[webhook.audit]\nurl = \"{hook_url}\"\n"
        ),
    );
    let logs = Logs::default();
    let _g = logs.install();
    run(&a, &env(&[("PD_DB", "rk-db")]), async {}, None)
        .await
        .unwrap();
    let text = logs.text();
    assert!(
        text.contains("WARN")
            && text.contains("unknown email destination \"ops\" (configured: dev)"),
        "{text}"
    );
}

#[test]
fn parse_config_dos_and_retention_flags() {
    let c = parse_config(&[], &env(&[])).unwrap();
    assert!(
        c.header_timeout == Duration::from_secs(10)
            && c.request_timeout == Duration::from_secs(60)
            && c.max_connections == 1024
            && c.run_retention == Duration::from_secs(90 * 24 * 3600)
            && c.max_runs_per_job == 1000
            && c.max_unregistered_jobs == 100
            && c.max_runs_per_host == 100_000
            && c.max_connections_per_ip == 64,
        "defaults = {c:?}"
    );
    let e = env(&[
        ("TICKD_MAX_CONNECTIONS", "64"),
        ("TICKD_HEADER_TIMEOUT", "bogus"),
        ("TICKD_MAX_RUNS_PER_HOST", "5000"),
        ("TICKD_MAX_CONNECTIONS_PER_IP", "0"),
    ]);
    let c = parse_config(
        &args(&[
            "-request-timeout",
            "5s",
            "-run-retention",
            "0",
            "-max-runs-per-job",
            "0",
            "-max-unregistered-jobs",
            "0",
        ]),
        &e,
    )
    .unwrap();
    assert!(
        c.max_connections == 64
            && c.header_timeout == Duration::from_secs(10)
            && c.request_timeout == Duration::from_secs(5)
            && c.run_retention.is_zero()
            && c.max_runs_per_job == usize::MAX
            && c.max_unregistered_jobs == 0
            && c.max_runs_per_host == 5000
            && c.max_connections_per_ip == usize::MAX,
        "{c:?}"
    );
    let c = parse_config(
        &args(&["-max-runs-per-host=0", "-max-connections-per-ip", "8"]),
        &env(&[("TICKD_MAX_RUNS_PER_HOST", "5000")]),
    )
    .unwrap();
    assert!(
        c.max_runs_per_host == usize::MAX && c.max_connections_per_ip == 8,
        "{c:?}"
    );
    for bad in [
        &["-header-timeout", "0s"][..],
        &["-request-timeout", "-1s"],
        &["-max-connections", "0"],
        &["-max-connections", "many"],
        &["-run-retention", "-1h"],
        &["-max-runs-per-job", "-1"],
        &["-max-runs-per-host", "-1"],
        &["-max-runs-per-host", "lots"],
        &["-max-connections-per-ip", "-1"],
    ] {
        assert!(
            matches!(
                parse_config(&args(bad), &env(&[])),
                Err(ConfigError::Invalid(_))
            ),
            "parse_config({bad:?}) accepted"
        );
    }
}

/// Starts [`http::serve`] on 127.0.0.1:0 with a handler that reads the body and echoes the
/// client address.
async fn limited_server(
    limits: http::Limits,
) -> (
    SocketAddr,
    CancellationToken,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    use axum::extract::ConnectInfo;
    let app = axum::Router::new().fallback(
        |ConnectInfo(peer): ConnectInfo<SocketAddr>, body: axum::body::Bytes| async move {
            format!("{} {}", peer.ip(), body.len())
        },
    );
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let stop = CancellationToken::new();
    let h = tokio::spawn(http::serve(ln, app, limits, stop.clone()));
    (addr, stop, h)
}

/// Reads until EOF (or `limit`); returns what arrived and whether the peer closed.
async fn read_until_closed(s: &mut tokio::net::TcpStream, limit: Duration) -> (String, bool) {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    let closed = tokio::time::timeout(limit, async {
        loop {
            match s.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
    })
    .await
    .is_ok();
    (String::from_utf8_lossy(&out).into_owned(), closed)
}

/// Finding 7 (slowloris): partial headers, idle keep-alive connections and slow bodies are
/// cut off, and connections beyond the cap wait.
#[tokio::test]
async fn http_limits_cut_off_slow_clients() {
    use tokio::io::AsyncWriteExt;
    let limits = http::Limits {
        header_timeout: Duration::from_millis(300),
        request_timeout: Duration::from_millis(300),
        max_connections: 2,
        max_connections_per_ip: 0,
    };
    let (addr, stop, server) = limited_server(limits).await;

    // A normal request works and carries the client address.
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc")
        .await
        .unwrap();
    let (resp, closed) = read_until_closed(&mut s, Duration::from_secs(5)).await;
    assert!(
        closed && resp.starts_with("HTTP/1.1 200") && resp.ends_with("127.0.0.1 3"),
        "{resp}"
    );

    // Slowloris: headers that never end. The connection is closed after the header timeout.
    let t = tokio::time::Instant::now();
    let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
    slow.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    slow.write_all(b"X-a: b\r\n").await.unwrap();
    let (_, closed) = read_until_closed(&mut slow, Duration::from_secs(5)).await;
    assert!(closed, "slowloris connection still open");
    let took = t.elapsed();
    assert!(
        took >= Duration::from_millis(250) && took < Duration::from_secs(3),
        "closed after {took:?}"
    );

    // An idle keep-alive connection is closed too.
    let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
    idle.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let (resp, closed) = read_until_closed(&mut idle, Duration::from_secs(5)).await;
    assert!(closed && resp.starts_with("HTTP/1.1 200"), "{resp}");

    // A body that never completes: 408 once the request deadline passes.
    let mut body = tokio::net::TcpStream::connect(addr).await.unwrap();
    body.write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nonly-some")
        .await
        .unwrap();
    let (resp, closed) = read_until_closed(&mut body, Duration::from_secs(5)).await;
    assert!(
        closed && resp.starts_with("HTTP/1.1 408") && resp.contains("request timed out"),
        "{resp}"
    );

    // The cap: two stuck connections hold both slots; a third client is only served once
    // one of them is cut off.
    let mut hold1 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut hold2 = tokio::net::TcpStream::connect(addr).await.unwrap();
    hold1.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    hold2.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let t = tokio::time::Instant::now();
    let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
    third
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let (resp, closed) = read_until_closed(&mut third, Duration::from_secs(5)).await;
    let took = t.elapsed();
    assert!(closed && resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(
        took >= Duration::from_millis(150),
        "third connection served after {took:?} despite the cap of 2"
    );
    drop((hold1, hold2));

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("serve did not stop")
        .unwrap()
        .unwrap();
}

/// The per-address counter: one address at its cap is refused while others connect, slots
/// come back when connections close, IPv6 counts per /64, and refusals are logged at most
/// once a minute per address.
#[test]
fn per_ip_connection_counting() {
    use std::net::IpAddr;
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    let p = http::PerIp::new(2);
    let a1 = p.acquire(ip("10.0.0.1")).expect("first");
    let a2 = p.acquire(ip("10.0.0.1")).expect("second");
    assert!(
        p.acquire(ip("10.0.0.1")).is_none(),
        "third from one address"
    );
    let b = p
        .acquire(ip("10.0.0.2"))
        .expect("another address is refused");
    assert_eq!((p.open(ip("10.0.0.1")), p.open(ip("10.0.0.2"))), (2, 1));
    drop(a1);
    let a3 = p.acquire(ip("10.0.0.1")).expect("slot not freed on close");
    // IPv4-mapped IPv6 is the IPv4 address.
    assert!(p.acquire(ip("::ffff:10.0.0.1")).is_none());
    // One /64 is one client; the next /64 is another.
    let v6: Vec<_> = ["2001:db8:1:2::1", "2001:db8:1:2:ffff::9"]
        .iter()
        .map(|s| p.acquire(ip(s)).expect("v6"))
        .collect();
    assert!(p.acquire(ip("2001:db8:1:2:abcd::1")).is_none(), "same /64");
    let other = p.acquire(ip("2001:db8:1:3::1")).expect("another /64");
    drop((a2, a3, b, v6, other));
    assert_eq!(p.open(ip("10.0.0.1")) + p.open(ip("2001:db8:1:2::1")), 0);
    // 0 means no limit.
    let unlimited = http::PerIp::new(0);
    let many: Vec<_> = (0..1000)
        .map(|_| unlimited.acquire(ip("10.0.0.1")).expect("unlimited"))
        .collect();
    drop(many);

    let t = std::time::Instant::now();
    assert!(p.should_log(ip("10.0.0.1"), t));
    assert!(!p.should_log(ip("10.0.0.1"), t + Duration::from_secs(30)));
    assert!(p.should_log(ip("10.0.0.2"), t + Duration::from_secs(30)));
    assert!(p.should_log(ip("2001:db8:1:2::1"), t));
    assert!(
        !p.should_log(ip("2001:db8:1:2::2"), t),
        "same /64 logged twice"
    );
    assert!(p.should_log(ip("10.0.0.1"), t + http::PER_IP_LOG_INTERVAL));
}

/// Past -max-connections-per-ip a client's new connections are closed at once, while its
/// open ones keep working and its slot comes back when one closes. A second loopback
/// address (127.0.0.2, if this OS lets a socket bind to it) still connects meanwhile.
#[tokio::test]
async fn http_limits_cap_connections_per_address() {
    use tokio::io::AsyncWriteExt;
    let limits = http::Limits {
        header_timeout: Duration::from_secs(10),
        request_timeout: Duration::from_secs(10),
        max_connections: 16,
        max_connections_per_ip: 2,
    };
    let (addr, stop, server) = limited_server(limits).await;
    let get = b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let mut hold1 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut hold2 = tokio::net::TcpStream::connect(addr).await.unwrap();
    hold1.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    hold2.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    // The listener accepts in arrival order, so both holders are counted before this one.
    let t = tokio::time::Instant::now();
    let mut third = tokio::net::TcpStream::connect(addr).await.unwrap();
    let _ = third.write_all(get).await;
    let (resp, closed) = read_until_closed(&mut third, Duration::from_secs(5)).await;
    assert!(
        closed && resp.is_empty() && t.elapsed() < Duration::from_secs(3),
        "third connection from one address: closed={closed} after {:?}: {resp:?}",
        t.elapsed()
    );

    // Another address is not affected.
    let second: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    if sock.bind(SocketAddr::new(second, 0)).is_ok() {
        let mut other = sock.connect(addr).await.unwrap();
        other.write_all(get).await.unwrap();
        let (resp, closed) = read_until_closed(&mut other, Duration::from_secs(5)).await;
        assert!(
            closed && resp.starts_with("HTTP/1.1 200") && resp.ends_with("127.0.0.2 0"),
            "{resp}"
        );
    }

    // The held connections still work; once they close the address may connect again.
    hold1
        .write_all(b"Host: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let (resp, closed) = read_until_closed(&mut hold1, Duration::from_secs(5)).await;
    assert!(closed && resp.starts_with("HTTP/1.1 200"), "{resp}");
    drop(hold2);
    let mut served = String::new();
    for _ in 0..50 {
        let mut again = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _ = again.write_all(get).await;
        let (resp, _) = read_until_closed(&mut again, Duration::from_secs(5)).await;
        if !resp.is_empty() {
            served = resp;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        served.starts_with("HTTP/1.1 200"),
        "slot not freed: {served:?}"
    );

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("serve did not stop")
        .unwrap()
        .unwrap();
}

/// tickd's own listener applies -header-timeout.
#[tokio::test]
async fn run_closes_slowloris_connections() {
    use tokio::io::AsyncWriteExt;
    // A thread without a subscriber running tickd's callsites makes the log assertions of
    // the other run tests flaky (tracing's interest cache), so capture here too.
    let logs = Logs::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tickd.db").to_string_lossy().into_owned();
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let a = args(&[
        "-listen",
        "127.0.0.1:0",
        "-db",
        &db,
        "-header-timeout",
        "200ms",
    ]);
    let server = tokio::spawn(async move {
        let on_listen: Box<dyn FnOnce(SocketAddr) + Send> = Box::new(move |a| {
            let _ = addr_tx.send(a);
        });
        run(
            &a,
            &env(&[]),
            async { stop_rx.await.unwrap_or(()) },
            Some(on_listen),
        )
        .await
    });
    let addr = addr_rx.await.unwrap();
    let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
    slow.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    let (_, closed) = read_until_closed(&mut slow, Duration::from_secs(5)).await;
    assert!(closed, "tickd kept a slowloris connection open");
    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .expect("tickd did not shut down")
        .unwrap()
        .unwrap();
}

/// Finding 7 (storage): old runs are deleted, each job's newest is kept.
#[tokio::test]
async fn retention_loop_deletes_old_runs() {
    use tick_api::{Run, RunStatus};
    let store = Arc::new(tick_controlplane::MemStore::default());
    let now = jiff::Timestamp::now();
    let run = |id: &str, job: &str, ago_h: i64| Run {
        id: id.into(),
        job_id: job.into(),
        host: "h".into(),
        scheduled: None,
        started: now - jiff::SignedDuration::from_hours(ago_h),
        finished: None,
        status: RunStatus::Succeeded,
        exit_code: 0,
        attempt: 1,
        reason: String::new(),
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        assertions: vec![],
    };
    for r in [
        run("old", "h:a", 48),
        run("new", "h:a", 1),
        run("only", "h:b", 48),
    ] {
        store.put_run(&r).unwrap();
    }
    let cancel = CancellationToken::new();
    let s: Arc<dyn Store> = store.clone();
    let task = tokio::spawn(retention_loop(
        s.clone(),
        Duration::from_secs(24 * 3600),
        Duration::from_millis(10),
        cancel.clone(),
    ));
    wait_for("old run deleted", || {
        store.runs("h:a", None, 0).unwrap().len() == 1
    })
    .await;
    cancel.cancel();
    task.await.unwrap();
    assert_eq!(store.runs("h:a", None, 0).unwrap()[0].id, "new");
    assert_eq!(
        store.runs("h:b", None, 0).unwrap().len(),
        1,
        "a job's newest run is kept"
    );
    // 0 keeps everything and returns at once.
    retention_loop(
        s,
        Duration::ZERO,
        Duration::from_millis(1),
        CancellationToken::new(),
    )
    .await;
}

/// Finding 6, end to end: an agent's job name and annotations cannot forge tickd log lines
/// or carry terminal escapes.
#[tokio::test]
async fn run_escapes_agent_text_in_logs() {
    let logs = Logs::default();
    let _g = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("tickd.db").to_string_lossy().into_owned();
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let a = args(&[
        "-listen",
        "127.0.0.1:0",
        "-db",
        &db,
        "-alert-default",
        "none",
    ]);
    let server = tokio::spawn(async move {
        let on_listen: Box<dyn FnOnce(SocketAddr) + Send> = Box::new(move |a| {
            let _ = addr_tx.send(a);
        });
        let e = env(&[("TICKD_ADMIN_TOKEN", "adm")]);
        run(
            &a,
            &e,
            async { stop_rx.await.unwrap_or(()) },
            Some(on_listen),
        )
        .await
    });
    let base = format!("http://{}", addr_rx.await.unwrap());
    let client = reqwest::Client::new();
    let ht: HostToken = client
        .post(format!("{base}/v1/hosts/evil-host/token"))
        .bearer_auth("adm")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job = JobSpec {
        id: "evil-host:x".into(),
        name: "x\nFORGED-LOG-LINE-MARKER level=INFO\n\x1b[31mANSI-MARKER".into(),
        schedule: "0 * * * *".into(),
        annotations: [("alert".to_string(), "email:nope".to_string())].into(),
        ..Default::default()
    };
    let r = client
        .put(format!("{base}/v1/hosts/evil-host/jobs"))
        .bearer_auth(&ht.token)
        .json(&[job])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    drop(client);
    stop_tx.send(()).unwrap();
    server.await.unwrap().unwrap();
    let text = logs.text();
    assert!(
        text.contains(r"job x\nFORGED-LOG-LINE-MARKER level=INFO\n\x1b[31mANSI-MARKER: alert=")
            && !text.contains('\x1b')
            && !text.lines().any(|l| l.starts_with("FORGED")),
        "logs:\n{text}"
    );
}
