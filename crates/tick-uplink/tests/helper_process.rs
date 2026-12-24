//! The `tick-uplink` binary as the agent runs it: settings and requests on stdin, replies on
//! stdout, and everything buffered spooled when stdin ends.
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use tick_api::helper::{HelperConfig, Reply, Request};
use tick_api::{Run, RunEvent};

fn line<T: serde::Serialize>(v: &T) -> Vec<u8> {
    let mut l = serde_json::to_vec(v).unwrap();
    l.push(b'\n');
    l
}

fn helper() -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_tick-uplink"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn rejects_bad_settings() {
    let mut h = helper();
    let mut tx = h.stdin.take().unwrap();
    tx.write_all(&line(&HelperConfig {
        url: "ftp://x".into(),
        ..HelperConfig::default()
    }))
    .unwrap();
    let mut rx = BufReader::new(h.stdout.take().unwrap());
    let mut l = String::new();
    rx.read_line(&mut l).unwrap();
    let r: Reply = serde_json::from_str(&l).unwrap();
    assert!(!r.err.is_empty(), "{r:?}");
    assert_eq!(h.wait().unwrap().code(), Some(1));
}

#[test]
fn serves_requests_and_spools_at_end_of_input() {
    let dir = tempfile::tempdir().unwrap();
    // A port that was just free: nothing listens there.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut h = helper();
    let mut tx = h.stdin.take().unwrap();
    let mut rx = BufReader::new(h.stdout.take().unwrap());
    let mut read = || {
        let mut l = String::new();
        rx.read_line(&mut l).unwrap();
        serde_json::from_str::<Reply>(&l).unwrap()
    };
    tx.write_all(&line(&HelperConfig {
        url: format!("http://{addr}"),
        host: "h".into(),
        token: "t".into(),
        spool_dir: dir.path().join("spool").to_string_lossy().into_owned(),
        attempts: 1,
        base_backoff_ms: 1,
        max_backoff_ms: 1,
    }))
    .unwrap();
    assert_eq!(read(), Reply::default());

    let run: Run =
        serde_json::from_str(r#"{"id":"r1","job_id":"h:a","host":"h","status":"started"}"#)
            .unwrap();
    tx.write_all(&line(&Request::Enqueue(Box::new(RunEvent {
        run: run.clone(),
    }))))
    .unwrap();
    tx.write_all(&line(&Request::Flush { id: 7 })).unwrap();
    let r = read();
    assert_eq!(r.id, 7);
    assert!(r.spooled && !r.err.is_empty(), "{r:?}");
    tx.write_all(&line(&Request::Pending { id: 8 })).unwrap();
    assert_eq!(
        read(),
        Reply {
            id: 8,
            pending: 1,
            ..Reply::default()
        }
    );

    // A delivery loop runs until canceled, then replies.
    tx.write_all(&line(&Request::Run { id: 9, every_ms: 5 }))
        .unwrap();
    tx.write_all(&line(&Request::Cancel { id: 9 })).unwrap();
    assert_eq!(read().id, 9);

    // Buffered at the end of input: spooled, not lost.
    let mut r2 = run;
    r2.id = "r2".into();
    tx.write_all(&line(&Request::Enqueue(Box::new(RunEvent { run: r2 }))))
        .unwrap();
    drop(tx);
    assert_eq!(h.wait().unwrap().code(), Some(0));
    let spooled: usize = std::fs::read_dir(dir.path().join("spool"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .map(|s| s.matches("\"id\":\"r").count())
        .sum();
    assert_eq!(spooled, 2, "both runs are in the spool");
}
