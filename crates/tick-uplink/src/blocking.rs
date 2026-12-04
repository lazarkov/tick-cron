//! A synchronous facade over [`Client`] for callers without an async runtime.
use crate::{Client, Config, Error};
use std::sync::Mutex;
use std::time::Duration;
use tick_api::{JobSpec, RunEvent};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Owns a one-worker tokio runtime (thread `tick-uplink`) that runs the delivery loop and
/// executes the blocking calls. Do not call its methods from inside an async runtime.
/// Dropping it stops the loop and spools what is still buffered.
pub struct BlockingClient {
    client: Client,
    rt: tokio::runtime::Runtime,
    bg: Mutex<Option<(CancellationToken, JoinHandle<()>)>>,
}

impl BlockingClient {
    /// Validates `cfg` (see [`Client::new`]) and starts the runtime thread.
    pub fn new(cfg: Config) -> Result<Self, Error> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("tick-uplink")
            .enable_all()
            .build()
            .map_err(|e| Error::Config(format!("runtime: {e}")))?;
        let client = Client::new(cfg)?;
        Ok(BlockingClient {
            client,
            rt,
            bg: Mutex::new(None),
        })
    }

    /// The underlying async client.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// See [`Client::enqueue`]. Never blocks on the network.
    pub fn enqueue(&self, ev: RunEvent) {
        self.client.enqueue(ev);
    }

    /// See [`Client::push_inventory`].
    pub fn push_inventory(&self, jobs: Vec<JobSpec>) -> Result<(), Error> {
        self.rt.block_on(self.client.push_inventory(jobs))
    }

    /// See [`Client::flush`].
    pub fn flush(&self) -> Result<(), Error> {
        self.rt.block_on(self.client.flush())
    }

    /// See [`Client::push_inventory_cancellable`].
    pub fn push_inventory_cancellable(
        &self,
        jobs: Vec<JobSpec>,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        self.rt
            .block_on(self.client.push_inventory_cancellable(jobs, cancel))
    }

    /// See [`Client::flush_cancellable`].
    pub fn flush_cancellable(&self, cancel: &CancellationToken) -> Result<(), Error> {
        self.rt.block_on(self.client.flush_cancellable(cancel))
    }

    /// Runs [`Client::run`] on the calling thread until `cancel` fires (the delivery itself
    /// runs on the runtime thread).
    pub fn run(&self, interval: Duration, cancel: CancellationToken) {
        let c = self.client.clone();
        let _ = self
            .rt
            .block_on(self.rt.spawn(async move { c.run(interval, cancel).await }));
    }

    /// See [`Client::pending`].
    pub fn pending(&self) -> Result<usize, Error> {
        self.client.pending()
    }

    /// Starts [`Client::run`] on the runtime thread (no-op if already running).
    pub fn start(&self, interval: Duration) {
        let mut bg = self.bg.lock().unwrap_or_else(|e| e.into_inner());
        if bg.is_some() {
            return;
        }
        let token = CancellationToken::new();
        let (c, t) = (self.client.clone(), token.clone());
        let handle = self.rt.spawn(async move { c.run(interval, t).await });
        *bg = Some((token, handle));
    }

    /// Stops the delivery loop and waits until it has spooled what was still buffered.
    pub fn stop(&self) {
        let bg = self.bg.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((token, handle)) = bg {
            token.cancel();
            let _ = self.rt.block_on(handle);
        }
    }
}

impl Drop for BlockingClient {
    fn drop(&mut self) {
        self.stop();
        // Events enqueued after stop (or without start) must not be lost either.
        let evs = self.client.take_buffer();
        if let Err(e) = self.client.spool_events(&evs) {
            tracing::error!(events = evs.len(), err = %e, "uplink: final spool failed; events lost");
        }
    }
}
