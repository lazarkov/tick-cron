//! Port of uplink_test.go.
use super::*;

#[tokio::test]
async fn new_validates() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let cfg = |url: &str, token: &str| Config {
        url: url.into(),
        host: "h".into(),
        token: token.into(),
        spool_dir: d.clone(),
        ..Default::default()
    };
    for c in [
        Config::default(),
        cfg("ftp://x", "t"),
        cfg("http://", "t"),
        cfg("http://127.0.0.1", ""),
        // Plain http off this machine, however it is spelled.
        cfg("http://tick.example.com", "t"),
        cfg("HTTP://tick.example.com", "t"),
        cfg("http:tick.example.com", "t"),
        cfg("http:\\\\tick.example.com", "t"),
        cfg("http://tick.example.com\\@127.0.0.1", "t"),
        cfg("http://127.0.0.1.evil.com", "t"),
    ] {
        let dbg = format!("{c:?}");
        assert!(
            matches!(Client::new(c), Err(Error::Config(_))),
            "New({dbg}) accepted"
        );
    }
}

#[tokio::test]
async fn flush_batches_with_auth() {
    let f = Fake::start().await;
    let c = new_client(&format!("{}/", f.url), |_| {});
    c.enqueue_all(events("a", 25));
    c.flush().await.unwrap();
    let reqs = f.requests();
    assert!(
        reqs.len() == 3 && reqs[0] == "POST /v1/runs",
        "requests = {reqs:?}"
    );
    assert_eq!(f.delivered(), ids(&events("a", 25)));
    for a in &f.st.lock().unwrap().auth {
        assert_eq!(a, "Bearer tkh_secret");
    }
    // Empty flush sends nothing.
    c.flush().await.unwrap();
    assert_eq!(f.requests().len(), 3, "empty flush made requests");
}

#[tokio::test]
async fn retry_with_jittered_backoff() {
    let f = Fake::start().await;
    f.fail_first.store(2, Ordering::SeqCst);
    let c = new_client(&f.url, |_| {});
    c.enqueue_all(events("a", 1));
    c.flush().await.unwrap();
    // Full jitter (rand = 0.5) over ceilings 1s, 2s.
    assert_eq!(
        c.sleeps(),
        [Duration::from_millis(500), Duration::from_secs(1)]
    );
    assert_eq!(c.pending_n(), 0, "spooled after successful retry");
}

#[tokio::test]
async fn backoff_capped_and_jittered() {
    let c = new_client("http://127.0.0.1:1", |cfg| {
        cfg.rand = Some(Arc::new(|| 0.9999))
    });
    for (n, ceil) in [1, 2, 4, 8, 10, 10].into_iter().enumerate() {
        let ceil = Duration::from_secs(ceil);
        let got = c.backoff(n);
        assert!(
            got <= ceil && got >= ceil * 99 / 100,
            "backoff({n}) = {got:?}, want just under {ceil:?}"
        );
    }
    let c = new_client("http://127.0.0.1:1", |cfg| {
        cfg.rand = Some(Arc::new(|| 0.0))
    });
    assert_eq!(c.backoff(5), Duration::ZERO, "full jitter must reach zero");
}

#[tokio::test]
async fn offline_spools_then_drains_in_order() {
    let f = Fake::start().await;
    f.set_code(503);
    let c = new_client(&f.url, |_| {});

    c.enqueue_all(events("a", 15));
    let err = c.flush().await.unwrap_err();
    assert!(err.is_spooled(), "Flush offline = {err}, want Spooled");
    assert_eq!(c.pending_n(), 15);
    // Still offline: new events join the spool behind the old ones.
    c.enqueue_all(events("b", 3));
    assert!(c.flush().await.unwrap_err().is_spooled());
    assert_eq!(c.pending_n(), 18);

    // Reconnect: spool drains oldest first, then new events follow.
    f.set_code(0);
    c.enqueue_all(events("c", 2));
    c.flush().await.unwrap();
    let want: Vec<String> = [
        ids(&events("a", 15)),
        ids(&events("b", 3)),
        ids(&events("c", 2)),
    ]
    .concat();
    assert_eq!(f.delivered(), want);
    assert_eq!(c.pending_n(), 0, "spool not empty after drain");
}

#[tokio::test]
async fn unreachable_server_spools() {
    let c = new_client(&dead_url().await, |_| {});
    c.enqueue_all(events("a", 2));
    let err = c.flush().await.unwrap_err();
    assert!(err.is_spooled(), "err = {err}");
    assert_eq!(c.pending_n(), 2, "not spooled");
}

#[tokio::test]
async fn partial_drain_keeps_only_undelivered() {
    let f = Fake::start().await;
    f.set_code(503);
    let c = new_client(&f.url, |cfg| cfg.attempts = 1);
    c.enqueue_all(events("a", 25)); // one spool file, 3 batches
    let _ = c.flush().await;

    f.set_code(0);
    f.fail_after.store(1, Ordering::SeqCst); // first batch lands, then the server goes down again
    assert!(c.flush().await.unwrap_err().is_spooled());
    assert_eq!(f.delivered().len(), 10);
    assert_eq!(c.pending_n(), 15, "spool should keep the 15 undelivered");
    f.set_code(0);
    c.flush().await.unwrap();
    let got = f.delivered();
    assert!(
        got.len() == 25 && got[10] == "a010",
        "delivered = {got:?} (no duplicates expected)"
    );
}

#[tokio::test]
async fn permanent_rejection_drops_batch() {
    let f = Fake::start().await;
    f.set_code(400);
    let c = new_client(&f.url, |_| {});
    c.enqueue_all(events("a", 1));
    c.flush().await.expect("permanent rejection should drop");
    assert!(
        c.pending_n() == 0 && c.sleeps().is_empty() && f.requests().len() == 1,
        "400 was retried or spooled"
    );
}

#[tokio::test]
async fn auth_failure_spools_without_hammering() {
    for code in [401, 403] {
        let f = Fake::start().await;
        f.set_code(code);
        let c = new_client(&f.url, |_| {});
        c.enqueue_all(events("a", 1));
        assert!(c.flush().await.unwrap_err().is_spooled());
        assert!(
            f.requests().len() == 1 && c.pending_n() == 1,
            "{code}: requests={} spooled={}",
            f.requests().len(),
            c.pending_n()
        );
    }
}

#[tokio::test]
async fn corrupt_spool_lines_skipped() {
    let logs = Logs::default();
    let _g = logs.install();
    let f = Fake::start().await;
    let c = new_client(&f.url, |_| {});
    let good = serde_json::to_string(&events("a", 1)[0]).unwrap();
    let content = format!("{good}\n{{not json\n\n{}\n", &good[..good.len() - 1]);
    fs::write(
        c.spool_dir().join("runs-00000000000000000001-000001.jsonl"),
        content,
    )
    .unwrap();
    // Temp files from an interrupted write are ignored.
    fs::write(c.spool_dir().join(".tmp-123"), "garbage").unwrap();
    c.flush().await.unwrap();
    assert_eq!(f.delivered(), ["a000"]);
    assert!(
        logs.text().contains("uplink: skipped corrupt spool lines"),
        "{}",
        logs.text()
    );
}

#[tokio::test]
async fn spool_capacity_drops_oldest() {
    let f = Fake::start().await;
    f.set_code(503);
    let c = new_client(&f.url, |cfg| {
        cfg.max_spool_bytes = 500;
        cfg.attempts = 1;
    });
    for i in 0..5 {
        c.enqueue_all(events(&format!("f{i}-"), 2));
        let _ = c.flush().await;
    }
    let files = c.spool_files().unwrap();
    assert!(
        !files.is_empty() && files.len() < 5,
        "files = {}, want capped",
        files.len()
    );
    f.set_code(0);
    c.flush().await.unwrap();
    let got = f.delivered();
    assert!(
        !got.is_empty() && got.last().unwrap() == "f4-001" && got[0] != "f0-000",
        "delivered = {got:?}, want newest kept and oldest dropped"
    );
}

#[tokio::test]
async fn enqueue_overflow_spills_to_disk() {
    let f = Fake::start().await;
    let c = new_client(&f.url, |cfg| cfg.max_buffer = 5);
    c.enqueue_all(events("a", 6));
    assert!(f.requests().is_empty(), "Enqueue made a network request");
    assert_eq!(c.pending_n(), 6, "overflow not spilled");
    c.flush().await.unwrap();
    assert_eq!(f.delivered().len(), 6, "drain after spill");
}

#[tokio::test]
async fn inventory_push_and_spool() {
    let f = Fake::start().await;
    let c = new_client(&f.url, |cfg| cfg.host = "web 1/a".into());
    let jobs = vec![JobSpec {
        id: "j1".into(),
        schedule: "0 2 * * *".into(),
        ..Default::default()
    }];
    c.push_inventory(jobs).await.unwrap();
    assert_eq!(f.requests(), ["PUT /v1/hosts/web%201%2Fa/jobs"]);

    f.set_code(502);
    let old = vec![JobSpec {
        id: "old".into(),
        ..Default::default()
    }];
    assert!(c.push_inventory(old).await.unwrap_err().is_spooled());
    let newest = vec![JobSpec {
        id: "newest".into(),
        ..Default::default()
    }];
    assert!(c.push_inventory(newest).await.unwrap_err().is_spooled());
    f.set_code(0);
    c.flush().await.unwrap();
    {
        let st = f.st.lock().unwrap();
        let last = st.invs.last().unwrap();
        assert!(
            st.invs.len() == 2 && last.len() == 1 && last[0].id == "newest",
            "inventories = {}, last = {last:?} (latest spooled inventory wins)",
            st.invs.len()
        );
    }
    assert!(
        !c.spool_dir().join(INVENTORY_FILE).exists(),
        "spooled inventory not removed after delivery"
    );
    // An empty inventory is pushed as [] (clears the host's inventory).
    c.push_inventory(vec![]).await.unwrap();
    assert!(f.st.lock().unwrap().invs.last().unwrap().is_empty());
}

#[tokio::test]
async fn run_loop_flushes_on_full_batch_and_spools_on_stop() {
    let f = Fake::start().await;
    let c = new_client(&f.url, |_| {});
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let (c, t) = (c.c.clone(), cancel.clone());
        async move { c.run(Duration::from_secs(3600), t).await }
    });
    c.enqueue_all(events("a", 10)); // full batch kicks a flush without waiting for the ticker
    // Wait until the flush has fully completed: cancelling mid-request spools the batch.
    eventually("full batch flushed", || {
        f.delivered().len() >= 10 && c.inner.op.try_lock().is_ok()
    })
    .await;
    c.enqueue_all(events("b", 3));
    cancel.cancel();
    task.await.unwrap();
    assert_eq!(c.pending_n(), 3, "on stop spooled");
}
