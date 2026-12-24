//! The `tick-uplink` helper process: the agent's only link to tickd. It reads a
//! [`HelperConfig`] and then [`Request`]s from its input, one JSON value per line, and answers
//! with [`Reply`] lines (see [`tick_api::helper`]). The agent keeps no HTTP or TLS code of its
//! own, and a control-plane problem cannot take the scheduler down with it.
//!
//! End of input (the agent stopped or died) cancels what is in flight and spools what is still
//! buffered, so no run is lost.
use crate::{BlockingClient, Config, Error};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tick_api::helper::{HelperConfig, Reply, Request};
use tokio_util::sync::CancellationToken;

/// A blocking request, run on its own thread with its cancellation token.
type Work = Box<dyn FnOnce(&CancellationToken) -> Reply + Send>;

/// Serves one agent until `input` ends; returns the process exit code.
pub fn serve(input: impl BufRead, output: impl Write + Send + 'static) -> i32 {
    let out = Arc::new(Mutex::new(output));
    let send = move |r: Reply| {
        let mut w = out.lock().unwrap_or_else(|p| p.into_inner());
        let mut line = serde_json::to_vec(&r).unwrap_or_default();
        line.push(b'\n');
        // A broken pipe means the agent is gone; the end of input will follow.
        let _ = w.write_all(&line).and_then(|()| w.flush());
    };
    let mut lines = input.lines();
    let cfg: HelperConfig = match lines.next() {
        Some(Ok(l)) => match serde_json::from_str(&l) {
            Ok(c) => c,
            Err(e) => {
                send(Reply {
                    err: format!("uplink: bad config: {e}"),
                    ..Reply::default()
                });
                return 2;
            }
        },
        _ => return 2,
    };
    let client = match BlockingClient::new(config(cfg)) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            send(reply(0, Err(e)));
            return 1;
        }
    };
    send(Reply::default());

    let tokens: Arc<Mutex<HashMap<u64, CancellationToken>>> = Arc::default();
    let send = Arc::new(send);
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for line in lines {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("tick-uplink: ignoring a bad request: {e}");
                continue;
            }
        };
        let (id, work): (u64, Work) = match req {
            Request::Enqueue(ev) => {
                client.enqueue(*ev);
                continue;
            }
            Request::Pending { id } => {
                send(match client.pending() {
                    Ok(n) => Reply {
                        id,
                        pending: n,
                        ..Reply::default()
                    },
                    Err(e) => reply(id, Err(e)),
                });
                continue;
            }
            Request::Cancel { id } => {
                if let Some(t) = tokens.lock().unwrap_or_else(|p| p.into_inner()).get(&id) {
                    t.cancel();
                }
                continue;
            }
            Request::Inventory { id, jobs } => {
                let c = client.clone();
                (
                    id,
                    Box::new(move |t| reply(id, c.push_inventory_cancellable(jobs, t))),
                )
            }
            Request::Flush { id } => {
                let c = client.clone();
                (id, Box::new(move |t| reply(id, c.flush_cancellable(t))))
            }
            Request::Run { id, every_ms } => {
                let c = client.clone();
                (
                    id,
                    Box::new(move |t| {
                        c.run(Duration::from_millis(every_ms.max(1)), t.clone());
                        reply(id, Ok(()))
                    }),
                )
            }
        };
        // Blocking calls run on their own thread, so a cancel (or an enqueue) is read meanwhile.
        let token = CancellationToken::new();
        tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, token.clone());
        let (tokens, send) = (tokens.clone(), send.clone());
        workers.retain(|h| !h.is_finished());
        workers.push(std::thread::spawn(move || {
            let r = work(&token);
            tokens.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
            send(r);
        }));
    }
    for t in tokens.lock().unwrap_or_else(|p| p.into_inner()).values() {
        t.cancel();
    }
    for w in workers {
        let _ = w.join();
    }
    // The last reference: dropping it spools whatever is still buffered.
    drop(client);
    0
}

fn config(c: HelperConfig) -> Config {
    Config {
        url: c.url,
        host: c.host,
        token: c.token,
        spool_dir: PathBuf::from(c.spool_dir),
        attempts: c.attempts as usize,
        base_backoff: Duration::from_millis(c.base_backoff_ms),
        max_backoff: Duration::from_millis(c.max_backoff_ms),
        ..Config::default()
    }
}

fn reply(id: u64, r: Result<(), Error>) -> Reply {
    match r {
        Ok(()) => Reply {
            id,
            ..Reply::default()
        },
        Err(e) => Reply {
            id,
            spooled: e.is_spooled(),
            err: e.to_string(),
            ..Reply::default()
        },
    }
}
