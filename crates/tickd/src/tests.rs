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
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || w.clone())
                .with_ansi(false)
                .finish(),
        )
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
