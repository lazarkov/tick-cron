//! A background journal writer: callers hand runs over without waiting for the disk, and the
//! writer stores them in batches (one transaction each). A "started" record is held back for
//! a moment, and dropped if its run finishes first, so a short job costs one write, not two.
use crate::{Error, Store};
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tick_api::{Run, RunStatus};

/// Most runs written in one transaction.
const MAX_BATCH: usize = 512;

// Runs are the common message; boxing them would cost an allocation each.
#[allow(clippy::large_enum_variant)]
enum Msg {
    Run(Run),
    Flush(Sender<()>),
}

/// Receives write errors.
pub type ErrFn = Arc<dyn Fn(&Error) + Send + Sync>;

/// Writes runs to a [`Store`] from its own thread. Dropping it writes what is left.
pub struct Writer {
    tx: Mutex<Option<Sender<Msg>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Writer {
    /// Starts the writer. A "started" run is stored after `hold` unless its final record comes
    /// first (zero: store it at once).
    pub fn new(store: Arc<dyn Store>, hold: Duration, on_err: ErrFn) -> Writer {
        let (tx, rx) = channel();
        let handle = std::thread::Builder::new()
            .name("tick-journal".into())
            .spawn(move || run(&*store, &rx, hold, &*on_err))
            .expect("spawn journal writer");
        Writer {
            tx: Mutex::new(Some(tx)),
            handle: Mutex::new(Some(handle)),
        }
    }

    /// Queues `r`; it never blocks on the disk.
    pub fn put(&self, r: Run) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = tx.send(Msg::Run(r));
        }
    }

    /// Waits until everything queued so far, held "started" runs included, is stored.
    pub fn flush(&self) {
        let (ack, done) = channel();
        let sent = match self.tx.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            Some(tx) => tx.send(Msg::Flush(ack)).is_ok(),
            None => false,
        };
        if sent {
            let _ = done.recv();
        }
    }

    /// Stores what is left and stops the thread. Later puts are dropped.
    pub fn close(&self) {
        self.tx.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(h) = self.handle.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.close();
    }
}

fn run(store: &dyn Store, rx: &Receiver<Msg>, hold: Duration, on_err: &dyn Fn(&Error)) {
    let mut held: HashMap<String, (Run, Instant)> = HashMap::new();
    let mut batch: Vec<Run> = Vec::new();
    let mut acks: Vec<Sender<()>> = Vec::new();
    loop {
        let next_due = held.values().map(|(_, t)| *t).min();
        let first = match next_due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
        };
        let mut closed = false;
        let mut take = |m: Msg, batch: &mut Vec<Run>, acks: &mut Vec<Sender<()>>| match m {
            Msg::Run(r) => {
                if r.status == RunStatus::Started && !hold.is_zero() {
                    held.insert(r.id.clone(), (r, Instant::now() + hold));
                } else {
                    held.remove(&r.id);
                    batch.push(r);
                }
            }
            Msg::Flush(a) => acks.push(a),
        };
        match first {
            Ok(m) => take(m, &mut batch, &mut acks),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => closed = true,
        }
        while batch.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(m) => take(m, &mut batch, &mut acks),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        // Held runs that are due, or all of them when flushing or closing.
        let all = closed || !acks.is_empty();
        let now = Instant::now();
        let due: Vec<String> = held
            .iter()
            .filter(|(_, (_, t))| all || *t <= now)
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            if let Some((r, _)) = held.remove(&id) {
                batch.push(r);
            }
        }
        if !batch.is_empty() {
            // One bad run must not cost the rest of its batch: on failure, write one by one.
            if store.put_many(&batch).is_err() {
                for r in &batch {
                    if let Err(e) = store.put(r) {
                        on_err(&e);
                    }
                }
            }
            batch.clear();
        }
        for a in acks.drain(..) {
            let _ = a.send(());
        }
        if closed {
            return;
        }
    }
}
