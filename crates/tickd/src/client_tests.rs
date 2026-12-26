//! The read-only token, `tickd jobs|runs|alerts|audit` and `tickd mcp` against a real tickd on
//! 127.0.0.1:0 (never a fixed port), seeded through the API as agents would.
use super::*;
use crate::client::{Client, Conn, Opts, command};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::collections::HashMap;
use tick_api::{AuditEntry, Run};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const ADMIN: &str = "test-admin-token";
const READ: &str = "test-read-token";

fn env(m: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let m: HashMap<String, String> = m
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |k: &str| m.get(k).cloned()
}

struct Server {
    base: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<Result<(), Error>>,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tickd.db").to_string_lossy().into_owned();
        let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let a: Vec<String> = [
            "-listen",
            "127.0.0.1:0",
            "-db",
            &db,
            "-alert-default",
            "none",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let task = tokio::spawn(async move {
            let e = env(&[("TICKD_ADMIN_TOKEN", ADMIN), ("TICKD_READ_TOKEN", READ)]);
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
        Server {
            base: format!("http://{addr}"),
            stop: Some(stop_tx),
            task,
            _dir: dir,
        }
    }

    async fn call(
        &self,
        m: reqwest::Method,
        path: &str,
        tok: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut r = reqwest::Client::new()
            .request(m, format!("{}{path}", self.base))
            .bearer_auth(tok);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let r = r.send().await.unwrap();
        let code = r.status().as_u16();
        (code, r.json().await.unwrap_or(Value::Null))
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task.await.unwrap().unwrap();
    }

    fn client(&self, tok: &str) -> Client {
        Client::new(
            &Conn {
                server: Some(self.base.clone()),
                token_file: None,
            },
            &env(&[("TICKD_TOKEN", tok)]),
        )
        .unwrap()
    }
}

/// Two hosts, a `backup` job on each (so the name is ambiguous), and runs: db-1's backup
/// failed twice after a success, web-1's succeeded.
async fn seed(s: &Server) -> Timestamp {
    use reqwest::Method;
    let now = Timestamp::now();
    for (host, jobs) in [
        (
            "db-1",
            vec![
                ("backup", "0 2 * * *", "/usr/local/bin/backup.sh"),
                ("vacuum", "30 4 * * *", "vacuumdb --all"),
            ],
        ),
        (
            "web-1",
            vec![("backup", "0 3 * * *", "tar czf /b/site.tgz /srv")],
        ),
    ] {
        let (code, tok) = s
            .call(
                Method::POST,
                &format!("/v1/hosts/{host}/token"),
                ADMIN,
                None,
            )
            .await;
        assert!((200..300).contains(&code), "{code}: {tok}");
        let tok = tok["token"].as_str().unwrap().to_string();
        let specs: Vec<Value> = jobs
            .iter()
            .map(|(n, sch, cmd)| {
                json!({"id": format!("{host}:/etc/cron.d/{n}:{n}"), "host": host, "name": n,
                "schedule": sch, "timezone": "UTC", "command": cmd, "user": "root",
                "source": format!("/etc/cron.d/{n}:1"), "annotations": {"retries": "2"}})
            })
            .collect();
        let (code, b) = s
            .call(
                Method::PUT,
                &format!("/v1/hosts/{host}/jobs"),
                &tok,
                Some(json!(specs)),
            )
            .await;
        assert!((200..300).contains(&code), "{code}: {b}");
        let t = |mins: i64| (now - jiff::SignedDuration::from_mins(mins)).to_string();
        let mut runs = vec![
            json!({"run": {"id": format!("{host}-1"), "job_id": format!("{host}:/etc/cron.d/backup:backup"), "host": host,
            "started": t(1500), "finished": t(1499), "status": "succeeded", "exit_code": 0, "attempt": 1, "stdout_tail": "ok"}}),
        ];
        if host == "db-1" {
            for (i, att) in [(2, 1), (3, 2)] {
                runs.push(json!({"run": {"id": format!("{host}-{i}"), "job_id": "db-1:/etc/cron.d/backup:backup", "host": host,
                    "started": t(60 - i), "finished": t(59 - i), "status": "failed", "exit_code": 2, "attempt": att,
                    "reason": "exit status 2", "stderr_tail": "pg_dump: connection refused\n\u{1b}[31mred\u{1b}[0m"}}));
            }
        }
        let (code, b) = s
            .call(Method::POST, "/v1/runs", &tok, Some(json!(runs)))
            .await;
        assert!((200..300).contains(&code), "{code}: {b}");
    }
    now
}

#[tokio::test]
async fn the_read_token_only_reads() {
    let s = Server::start().await;
    seed(&s).await;
    use reqwest::Method;
    for path in [
        "/v1/jobs",
        "/v1/alerts",
        "/v1/audit",
        "/v1/destinations",
        "/v1/jobs/db-1%3A%2Fetc%2Fcron.d%2Fbackup%3Abackup/runs",
    ] {
        let (code, b) = s.call(Method::GET, path, READ, None).await;
        assert_eq!(code, 200, "GET {path} with the read token: {b}");
    }
    let job = json!([{"id": "db-1:x:y", "host": "db-1", "name": "y", "schedule": "* * * * *"}]);
    let run =
        json!([{"run": {"id": "r9", "job_id": "db-1:x:y", "host": "db-1", "status": "succeeded"}}]);
    for (m, path, body) in [
        (Method::POST, "/v1/hosts/db-1/token", None),
        (Method::DELETE, "/v1/hosts/db-1/token", None),
        (Method::PUT, "/v1/hosts/db-1/jobs", Some(job)),
        (Method::POST, "/v1/runs", Some(run)),
    ] {
        let (code, b) = s.call(m.clone(), path, READ, body).await;
        assert_eq!(code, 403, "{m} {path} with the read token: {b}");
    }
    let (code, _) = s.call(Method::GET, "/v1/jobs", "wrong", None).await;
    assert_eq!(code, 401);
    s.stop().await;

    let e = env(&[("TICKD_ADMIN_TOKEN", "same"), ("TICKD_READ_TOKEN", "same")]);
    assert!(
        matches!(parse_config(&[], &e), Err(ConfigError::Invalid(_))),
        "read token equal to admin token accepted"
    );
}

async fn out(cmd: &str, args: &[&str], c: &Client, now: Timestamp) -> Result<String, String> {
    let o: Opts = client::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())?;
    let mut buf = Vec::new();
    command(cmd, &o, c, now, &mut buf).await?;
    Ok(String::from_utf8(buf).unwrap())
}

#[tokio::test]
async fn cli_lists_jobs_runs_alerts_and_audit() {
    let s = Server::start().await;
    let now = seed(&s).await;
    let c = s.client(READ);

    let jobs = out("jobs", &[], &c, now).await.unwrap();
    let lines: Vec<&str> = jobs.lines().collect();
    assert!(
        lines[0].starts_with("HOST")
            && lines[0].contains("LAST RUN")
            && lines[0].contains("OPEN ALERTS"),
        "{jobs}"
    );
    let db = lines
        .iter()
        .find(|l| l.starts_with("db-1") && l.contains("backup"))
        .expect(&jobs);
    assert!(
        db.contains("57m ago failed") && db.contains("failed"),
        "db-1 backup row: {db}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("web-1") && l.contains("succeeded")),
        "{jobs}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("vacuum") && l.contains("never")),
        "{jobs}"
    );
    assert!(jobs.contains("1 of 3 jobs need attention"), "{jobs}");

    let p = out("jobs", &["--problems"], &c, now).await.unwrap();
    assert_eq!(p.lines().count(), 2, "only db-1's backup: {p}");
    let h = out("jobs", &["--host", "web-1"], &c, now).await.unwrap();
    assert!(h.lines().skip(1).all(|l| l.starts_with("web-1")), "{h}");

    let err = out("runs", &["backup"], &c, now).await.unwrap_err();
    assert!(
        err.contains("several hosts") && err.contains("db-1") && err.contains("web-1"),
        "{err}"
    );
    let runs = out("runs", &["backup", "--host", "db-1", "--output"], &c, now)
        .await
        .unwrap();
    assert!(runs.starts_with("backup on db-1"), "{runs}");
    assert!(
        runs.contains("failed (attempt 2)")
            && runs.contains("exit status 2")
            && runs.contains("succeeded"),
        "{runs}"
    );
    assert!(
        runs.contains("pg_dump: connection refused"),
        "--output shows stderr: {runs}"
    );
    assert!(
        !runs.contains('\u{1b}'),
        "control characters from job output are escaped: {runs:?}"
    );
    let failed = out(
        "runs",
        &["db-1:/etc/cron.d/backup:backup", "--failed"],
        &c,
        now,
    )
    .await
    .unwrap();
    assert!(
        !failed.contains("succeeded") && failed.matches("failed").count() >= 2,
        "{failed}"
    );
    let j = out(
        "runs",
        &["backup", "--host", "db-1", "--json", "--limit", "1"],
        &c,
        now,
    )
    .await
    .unwrap();
    let v: Vec<Run> = serde_json::from_str(&j).unwrap();
    assert!(v.len() == 1 && v[0].attempt == 2, "newest first: {j}");
    assert!(
        out("runs", &["nope"], &c, now)
            .await
            .unwrap_err()
            .contains("no job named")
    );

    let a = out("alerts", &[], &c, now).await.unwrap();
    assert!(
        a.contains("db-1") && a.contains("backup") && a.contains("failed") && a.contains("open"),
        "{a}"
    );
    let a = out("alerts", &["--job", "backup", "--host", "web-1"], &c, now)
        .await
        .unwrap();
    assert_eq!(a.trim(), "no open alerts");

    let au = out("audit", &[], &c, now).await.unwrap();
    assert!(
        au.lines().next().unwrap().starts_with("WHEN") && au.contains("added"),
        "{au}"
    );
    let au = out("audit", &["--host", "web-1", "--json"], &c, now)
        .await
        .unwrap();
    let v: Vec<AuditEntry> = serde_json::from_str(&au).unwrap();
    assert!(!v.is_empty() && v.iter().all(|e| e.host == "web-1"), "{au}");

    let bad = s.client("wrong");
    assert!(
        out("jobs", &[], &bad, now)
            .await
            .unwrap_err()
            .contains("refused the token")
    );
    s.stop().await;
}

#[test]
fn client_settings() {
    let no = |k: &str| -> Option<String> {
        let _ = k;
        None
    };
    let conn = |u: &str| Conn {
        server: Some(u.into()),
        token_file: None,
    };
    let tok = env(&[("TICKD_TOKEN", "t")]);
    assert!(Client::new(&conn("https://tickd.example.com"), &tok).is_ok());
    for ok in [
        "http://127.0.0.1:8080",
        "http://localhost:9",
        "http://[::1]:8080/",
    ] {
        assert!(Client::new(&conn(ok), &tok).is_ok(), "{ok}");
    }
    let e = Client::new(&conn("http://tickd.example.com"), &tok)
        .err()
        .unwrap();
    assert!(e.contains("plain http"), "{e}");
    assert!(Client::new(&conn("ftp://x"), &tok).is_err());
    let e = Client::new(&Conn::default(), &no).err().unwrap();
    assert!(e.contains("no token"), "{e}");
    assert!(
        Client::new(&Conn::default(), &env(&[("TICKD_READ_TOKEN", "r")])).is_ok(),
        "tickd's own env works"
    );
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("tok");
    std::fs::write(&f, "from-file\n").unwrap();
    let c = Conn {
        server: None,
        token_file: Some(f.to_string_lossy().into()),
    };
    assert!(Client::new(&c, &no).is_ok());
    let c = Conn {
        server: None,
        token_file: Some("/nonexistent/tok".into()),
    };
    assert!(Client::new(&c, &no).err().unwrap().contains("token file"));
    assert!(client::parse(&["--limit".into(), "x".into()]).is_err());
    assert!(client::parse(&["--bogus".into()]).is_err());
    assert_eq!(client::enc("db-1:/etc/a b"), "db-1%3A%2Fetc%2Fa%20b");
}

#[tokio::test]
async fn mcp_answers_an_assistant() {
    let s = Server::start().await;
    seed(&s).await;
    let c = s.client(READ);
    let (mut to_server, server_in) = tokio::io::duplex(1 << 16);
    let (server_out, from_server) = tokio::io::duplex(1 << 20);
    let msgs = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_jobs", "arguments": {"problems_only": true}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "get_job", "arguments": {"job": "backup", "host": "db-1"}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "list_runs", "arguments": {"job": "backup"}}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "list_alerts", "arguments": {"host": "web-1"}}}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "get_audit_log", "arguments": {"limit": 2}}}),
        json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "delete_everything", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 9, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 10, "method": "resources/list"}),
    ];
    let mut input = String::new();
    for m in &msgs {
        input += &(serde_json::to_string(m).unwrap() + "\n");
    }
    input += "{not json\n";
    to_server.write_all(input.as_bytes()).await.unwrap();
    drop(to_server);
    crate::mcp::serve(&c, server_in, server_out).await.unwrap();
    let mut lines = BufReader::new(from_server).lines();
    let mut got: Vec<Value> = vec![];
    while let Some(l) = lines.next_line().await.unwrap() {
        got.push(serde_json::from_str(&l).unwrap());
    }
    assert_eq!(
        got.len(),
        11,
        "one answer per request, none for the notification: {got:#?}"
    );
    let by_id = |id: i64| {
        got.iter()
            .find(|g| g["id"] == id)
            .unwrap_or_else(|| panic!("no answer {id}"))
    };
    let text = |id: i64| -> Value {
        let r = &by_id(id)["result"];
        assert_eq!(r["isError"], false, "{r}");
        serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    let init = &by_id(1)["result"];
    assert!(
        init["protocolVersion"] == "2025-06-18"
            && init["serverInfo"]["name"] == "tickd"
            && init["capabilities"]["tools"].is_object(),
        "{init}"
    );
    let tools = by_id(2)["result"]["tools"].as_array().unwrap().clone();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "list_jobs",
            "get_job",
            "list_runs",
            "list_alerts",
            "get_audit_log"
        ]
    );
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true
                && t["inputSchema"]["type"] == "object")
    );

    let jobs = text(3);
    assert_eq!(jobs["count"], 1, "{jobs}");
    assert!(
        jobs["jobs"][0]["host"] == "db-1" && jobs["jobs"][0]["needs_attention"] == true,
        "{jobs}"
    );
    assert!(
        jobs["jobs"][0]["last_run"].get("stderr_tail").is_none(),
        "lists leave output out"
    );

    let job = text(4);
    assert!(
        job["job"]["annotations"]["retries"] == "2" && job["alerts"].as_array().unwrap().len() == 1,
        "{job}"
    );
    let runs = job["recent_runs"].as_array().unwrap();
    assert!(
        runs.len() == 3 && runs[0]["status"] == "failed" && runs[0]["duration_ms"] == 60000,
        "{job}"
    );
    assert!(
        runs[0]["stderr_tail"]
            .as_str()
            .unwrap()
            .contains("connection refused")
    );

    let r5 = &by_id(5)["result"];
    assert_eq!(
        r5["isError"], true,
        "an ambiguous name is a tool error the assistant can fix: {r5}"
    );
    assert!(
        r5["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("several hosts")
    );
    assert_eq!(text(6)["count"], 0, "web-1 has no open alerts");
    assert_eq!(text(7)["entries"].as_array().unwrap().len(), 2);
    assert_eq!(by_id(8)["error"]["code"], -32602);
    assert_eq!(by_id(9)["result"], json!({}));
    assert_eq!(by_id(10)["error"]["code"], -32601);
    assert!(
        got.iter()
            .any(|g| g["id"].is_null() && g["error"]["code"] == -32700),
        "parse error answered"
    );
    s.stop().await;
}
