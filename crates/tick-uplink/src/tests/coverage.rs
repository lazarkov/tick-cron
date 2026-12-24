//! Port of coverage_test.go (error paths), plus the blocking facade.
use super::*;

#[tokio::test]
async fn new_applies_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let spool = dir.path().join("a").join("b");
    let c = Client::new(Config {
        url: "https://tick.example.com/".into(),
        host: "h".into(),
        token: "t".into(),
        spool_dir: spool.clone(),
        ..Default::default()
    })
    .unwrap();
    let i = &c.inner;
    assert!(
        i.batch_size == DEFAULT_BATCH_SIZE
            && i.max_buffer == DEFAULT_MAX_BUFFER
            && i.max_spool_bytes == DEFAULT_MAX_SPOOL_BYTES
            && i.attempts == DEFAULT_ATTEMPTS
            && i.base_backoff == DEFAULT_BASE_BACKOFF
            && i.max_backoff == DEFAULT_MAX_BACKOFF
            && i.url == "https://tick.example.com",
        "defaults not applied"
    );
    assert!((0.0..1.0).contains(&(i.rand)()));
    assert!((i.now)() > Timestamp::UNIX_EPOCH);
    assert_eq!(
        (i.sleep)(Duration::from_millis(1), CancellationToken::new()).await,
        Ok(())
    );
    let st = fs::metadata(&spool).unwrap();
    assert!(st.is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(st.permissions().mode() & 0o777, 0o700, "spool dir mode");
    }
}

#[tokio::test]
async fn new_spool_dir_unusable() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f");
    fs::write(&file, "").unwrap();
    let err = Client::new(Config {
        url: "http://127.0.0.1:9".into(),
        host: "h".into(),
        token: "t".into(),
        spool_dir: file.join("spool"),
        ..Default::default()
    })
    .err()
    .expect("unusable spool dir accepted");
    assert!(err.to_string().contains("spool dir"), "err = {err}");
}

#[tokio::test]
async fn sleep_cancellable_honours_token() {
    assert_eq!(
        sleep_cancellable(Duration::from_millis(1), CancellationToken::new()).await,
        Ok(())
    );
    let t = CancellationToken::new();
    t.cancel();
    assert_eq!(
        sleep_cancellable(Duration::from_secs(3600), t).await,
        Err(Cancelled)
    );
}

#[tokio::test]
async fn push_inventory_permanent_rejection() {
    let f = Fake::start().await;
    f.set_code(422);
    let c = new_client(&f.url, |_| {});
    let err = c
        .push_inventory(vec![JobSpec {
            id: "j".into(),
            ..Default::default()
        }])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Rejected(_)) && !err.is_spooled(),
        "err = {err}"
    );
    assert!(
        !c.spool_dir().join(INVENTORY_FILE).exists(),
        "rejected inventory was spooled"
    );
}

#[tokio::test]
async fn push_inventory_spool_write_fails() {
    let f = Fake::start().await;
    f.set_code(503);
    let c = new_client(&f.url, |_| {});
    fs::remove_dir_all(c.spool_dir()).unwrap();
    let err = c
        .push_inventory(vec![JobSpec {
            id: "j".into(),
            ..Default::default()
        }])
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::Spool(_)),
        "err = {err} (must not claim it was spooled)"
    );
}

#[tokio::test]
async fn drain_spooled_inventory() {
    let inv = serde_json::to_string(&[JobSpec {
        id: "j".into(),
        ..Default::default()
    }])
    .unwrap();
    let inv = inv.as_str();
    let cases: &[(&str, &str, u16, bool, bool, &str)] = &[
        // name, content, code, want spooled error, want kept, want log
        (
            "corrupt is dropped",
            "{not json",
            0,
            false,
            false,
            "corrupt spooled inventory",
        ),
        (
            "rejected is dropped",
            inv,
            400,
            false,
            false,
            "spooled inventory rejected",
        ),
        ("transient keeps it", inv, 503, true, true, ""),
        ("delivered", inv, 0, false, false, ""),
    ];
    for (name, content, code, want_err, want_kept, want_log) in cases {
        let logs = Logs::default();
        let _g = logs.install();
        let f = Fake::start().await;
        f.set_code(*code);
        let c = new_client(&f.url, |_| {});
        let path = c.spool_dir().join(INVENTORY_FILE);
        fs::write(&path, content).unwrap();
        let res = c.flush().await;
        assert_eq!(
            res.as_ref().is_err_and(Error::is_spooled),
            *want_err,
            "{name}: flush = {res:?}"
        );
        if !want_err {
            assert!(res.is_ok(), "{name}: flush = {res:?}");
        }
        assert_eq!(path.exists(), *want_kept, "{name}: inventory kept");
        assert!(
            logs.text().contains(want_log),
            "{name}: log {:?} lacks {want_log:?}",
            logs.text()
        );
    }
}

#[tokio::test]
async fn drain_drops_rejected_spooled_batch() {
    let logs = Logs::default();
    let _g = logs.install();
    let f = Fake::start().await;
    let c = new_client(&f.url, |_| {});
    c.spool_events(&events("a", 3)).unwrap();
    f.set_code(413);
    c.flush().await.unwrap();
    assert!(
        c.pending_n() == 0 && logs.text().contains("spooled batch rejected"),
        "log {:?}",
        logs.text()
    );
}

#[tokio::test]
async fn flush_drops_rejected_fresh_batch() {
    let logs = Logs::default();
    let _g = logs.install();
    let f = Fake::start().await;
    f.set_code(409);
    let c = new_client(&f.url, |_| {});
    c.enqueue_all(events("a", 1));
    c.flush().await.unwrap();
    assert!(
        logs.text()
            .contains("batch rejected by control plane; dropped"),
        "{}",
        logs.text()
    );
}

#[tokio::test]
async fn flush_spools_new_events_behind_old_ones() {
    let f = Fake::start().await;
    let c = new_client(&f.url, |_| {});
    c.spool_events(&events("old", 2)).unwrap();
    c.enqueue_all(events("new", 2));
    c.flush().await.unwrap();
    assert_eq!(f.delivered(), ["old000", "old001", "new000", "new001"]);
}

#[tokio::test]
async fn spool_dir_vanished() {
    let f = Fake::start().await;
    let c = new_client(&f.url, |_| {});
    fs::remove_dir_all(c.spool_dir()).unwrap();
    assert!(c.pending().is_err(), "pending without spool dir succeeded");
    assert!(
        c.flush().await.is_err(),
        "flush without spool dir succeeded"
    );
    let err = c.spool_events(&events("a", 1)).unwrap_err();
    assert!(err.to_string().contains("spool"), "spool_events = {err}");
    assert!(
        write_atomic(&c.spool_dir().join("x"), b"y").is_err(),
        "write_atomic into a missing dir succeeded"
    );
    c.spool_events(&[]).expect("spooling nothing");
    // Enqueue overflow with nowhere to spill only logs.
    let c = new_client(&f.url, |cfg| cfg.max_buffer = 1);
    fs::remove_dir_all(c.spool_dir()).unwrap();
    c.enqueue_all(events("a", 2));
    assert!(matches!(c.flush().await, Err(Error::Spool(_))));
}

#[tokio::test]
async fn fresh_batch_spool_write_fails() {
    let c = new_client(&dead_url().await, |cfg| cfg.attempts = 1);
    c.enqueue_all(events("a", 1));
    // A transient failure with nowhere to spool is a spool error, not Spooled.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(c.spool_dir(), fs::Permissions::from_mode(0o500)).unwrap();
        if fs::write(c.spool_dir().join("probe"), b"").is_ok() {
            return; // root: permissions do not stop it
        }
        let err = c.flush().await.unwrap_err();
        fs::set_permissions(c.spool_dir(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(err, Error::Spool(_)), "err = {err}");
    }
}

#[tokio::test]
async fn spool_ignores_directories() {
    let f = Fake::start().await;
    let c = new_client(&f.url, |_| {});
    c.spool_events(&events("a", 2)).unwrap();
    // A directory with a spool-file name is not a spool file.
    fs::create_dir(c.spool_dir().join("runs-0-0.jsonl")).unwrap();
    assert_eq!(c.pending_n(), 2);
}

#[tokio::test]
async fn retry_stops_when_cancelled() {
    let f = Fake::start().await;
    f.set_code(503);
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let c = new_client(&f.url, move |cfg| {
        cfg.sleep = Some(Arc::new(move |_, _| {
            token.cancel();
            Box::pin(async { Err(Cancelled) })
        }))
    });
    c.enqueue_all(events("a", 1));
    let err = c.flush_cancellable(&cancel).await.unwrap_err();
    assert!(
        err.is_spooled() && err.to_string().contains("canceled"),
        "err = {err}"
    );
    assert!(
        f.requests().len() == 1 && c.pending_n() == 1,
        "requests {} pending {}",
        f.requests().len(),
        c.pending_n()
    );
}

#[tokio::test]
async fn cancel_during_backoff_aborts_next_attempt() {
    let f = Fake::start().await;
    f.set_code(503);
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    // The token fires during the first backoff, but the sleep itself completes: the next
    // attempt must not reach the server, and retrying stops.
    let c = new_client(&f.url, move |cfg| {
        cfg.sleep = Some(Arc::new(move |_, _| {
            token.cancel();
            Box::pin(async { Ok(()) })
        }))
    });
    c.enqueue_all(events("a", 1));
    let err = c.flush_cancellable(&cancel).await.unwrap_err();
    assert!(
        err.is_spooled() && err.to_string().contains("canceled"),
        "err = {err}"
    );
    assert_eq!(f.requests().len(), 1, "kept retrying after cancel");
    assert_eq!(c.pending_n(), 1);
}

#[tokio::test]
async fn bad_request_url() {
    let c = new_client("http://127.0.0.1:1", |_| {});
    let res = c
        .once(
            reqwest::Method::GET,
            "not a url",
            vec![],
            &CancellationToken::new(),
        )
        .await;
    assert!(res.is_err(), "invalid URL accepted");
}

#[tokio::test]
async fn run_loop_ticker_flush_logs_failures() {
    let logs = Logs::default();
    let _g = logs.install();
    let f = Fake::start().await;
    f.set_code(503);
    let c = new_client(&f.url, |cfg| cfg.attempts = 1);
    c.enqueue_all(events("a", 1));
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let (c, t) = (c.c.clone(), cancel.clone());
        async move { c.run(Duration::from_millis(1), t).await }
    });
    eventually("ticker flush failure logged", || {
        logs.text().contains("uplink: flush")
    })
    .await;
    f.set_code(0);
    // Wait until that flush has fully completed: cancelling mid-request re-spools the batch.
    eventually("spooled event delivered after recovery", || {
        !f.delivered().is_empty() && c.pending_n() == 0 && c.inner.op.try_lock().is_ok()
    })
    .await;
    cancel.cancel();
    task.await.unwrap();
    assert_eq!(c.pending_n(), 0);
}

#[test]
fn helpers() {
    assert_eq!(path_escape("web 1/a?b"), "web%201%2Fa%3Fb");
    assert_eq!(path_escape("h-1_2.3~$&+,;=:@"), "h-1_2.3~$&+,;=:@");
    assert!(Error::Spooled("x".into()).is_spooled() && !Error::Rejected("x".into()).is_spooled());
    assert_eq!(SendErr::Permanent("p".into()).to_string(), "p");
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("f.jsonl");
    write_atomic(&p, b"\n  \n").unwrap();
    assert_eq!(read_spool(&p).unwrap().0.len(), 0);
    assert!(read_spool(&dir.path().join("missing")).is_err());
}

#[test]
fn blocking_client() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let f = rt.block_on(Fake::start());
    let dir = tempfile::tempdir().unwrap();
    let sleeps = Sleeps::default();
    let cfg = base_config(&f.url, &dir, &sleeps);
    let b = BlockingClient::new(cfg.clone()).unwrap();
    b.push_inventory(vec![JobSpec {
        id: "j".into(),
        ..Default::default()
    }])
    .unwrap();
    b.enqueue(events("a", 1).remove(0));
    b.flush().unwrap();
    assert_eq!(f.delivered(), ["a000"]);

    b.start(Duration::from_millis(1));
    b.start(Duration::from_millis(1)); // idempotent
    b.client().enqueue_all(events("b", 2));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    // Wait until the flush has fully completed: stopping mid-request spools the batch.
    while f.delivered().len() < 3 || b.client().inner.op.try_lock().is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "background loop did not deliver"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    b.stop();
    b.stop();

    // Buffered events survive drop (spooled), and a new client drains them.
    f.set_code(503);
    b.enqueue(events("c", 1).remove(0));
    drop(b);
    let b = BlockingClient::new(cfg.clone()).unwrap();
    assert_eq!(b.pending().unwrap(), 1);
    f.set_code(0);
    b.flush().unwrap();
    assert_eq!(b.pending().unwrap(), 0);
    assert!(BlockingClient::new(Config::default()).is_err());
    drop(b);
    drop(rt);
}

/// What another account may have left in the spool directory (a helper that ran as it) is
/// never followed, blocked on or read without bound by a helper that now runs as root: a
/// symlinked or hard-linked inventory, a FIFO, a huge file. Each is dropped and the drain goes
/// on.
#[cfg(unix)]
#[tokio::test]
async fn planted_spool_files_are_not_read() {
    let inv = serde_json::to_string(&[JobSpec {
        id: "secret".into(),
        ..Default::default()
    }])
    .unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("root-only.json");
    fs::write(&target, &inv).unwrap();
    type Plant = fn(&Path, &Path);
    let plants: &[(&str, Plant)] = &[
        ("symlink", |t, p| std::os::unix::fs::symlink(t, p).unwrap()),
        ("hard link", |t, p| fs::hard_link(t, p).unwrap()),
        ("fifo", |_, p| {
            let st = std::process::Command::new("mkfifo")
                .arg(p)
                .status()
                .unwrap();
            assert!(st.success());
        }),
        ("huge", |_, p| {
            let f = fs::File::create(p).unwrap();
            f.set_len(MAX_SPOOL_FILE + 1).unwrap();
        }),
    ];
    for (name, plant) in plants {
        let logs = Logs::default();
        let _g = logs.install();
        let f = Fake::start().await;
        let c = new_client(&f.url, |_| {});
        let path = c.spool_dir().join(INVENTORY_FILE);
        plant(&target, &path);
        let runs = c.spool_dir().join(format!("{RUNS_PREFIX}1{RUNS_SUFFIX}"));
        plant(&target, &runs);
        let res = tokio::time::timeout(Duration::from_secs(10), c.flush())
            .await
            .unwrap_or_else(|_| panic!("{name}: flush blocked"));
        assert!(res.is_ok(), "{name}: flush = {res:?}");
        assert!(
            f.st.lock().unwrap().invs.is_empty(),
            "{name}: the planted inventory was sent"
        );
        assert!(
            f.st.lock().unwrap().runs.is_empty(),
            "{name}: planted runs were sent"
        );
        assert!(
            fs::symlink_metadata(&path).is_err(),
            "{name}: inventory kept"
        );
        assert!(
            logs.text().contains("unusable spooled inventory"),
            "{name}: {}",
            logs.text()
        );
        assert_eq!(c.pending().unwrap(), 0, "{name}");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            inv,
            "{name}: target changed"
        );
    }
    // An ordinary file still reads.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("ok");
    fs::write(&p, b"x").unwrap();
    assert_eq!(read_spool_file(&p).unwrap(), b"x");
}
