//! Cancellation, the Rust counterpart of Go's `context.Context` as Tick uses it: a token that
//! is canceled explicitly, when its parent is, or when a deadline passes, and that blocking
//! code can wait on (`done()` is a channel that becomes ready on cancellation).
use crossbeam_channel::{Receiver, Sender, select};
use std::fmt;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Why a context ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextError {
    /// `cancel()` was called (on this context or a parent).
    Canceled,
    /// The deadline of `with_timeout` passed.
    DeadlineExceeded,
}

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ContextError::Canceled => "context canceled",
            ContextError::DeadlineExceeded => "context deadline exceeded",
        })
    }
}

impl std::error::Error for ContextError {}

struct Inner {
    err: Mutex<Option<ContextError>>,
    /// Dropped on cancellation, which disconnects `rx` and wakes every waiter.
    tx: Mutex<Option<Sender<()>>>,
    rx: Receiver<()>,
}

/// A cancellation token. Clones share state.
#[derive(Clone)]
pub struct Context(Arc<Inner>);

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context").field("err", &self.err()).finish()
    }
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    /// A context that ends only when [`Context::cancel`] is called.
    pub fn new() -> Self {
        let (tx, rx) = crossbeam_channel::bounded(0);
        Context(Arc::new(Inner {
            err: Mutex::new(None),
            tx: Mutex::new(Some(tx)),
            rx,
        }))
    }

    /// A context that is already canceled.
    pub fn canceled() -> Self {
        let c = Self::new();
        c.cancel();
        c
    }

    /// Cancels the context (and its children). Idempotent.
    pub fn cancel(&self) {
        self.end(ContextError::Canceled);
    }

    fn end(&self, e: ContextError) {
        end(&self.0, e);
    }

    /// Why the context ended, or `None` while it is live.
    pub fn err(&self) -> Option<ContextError> {
        *self.0.err.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the context has ended.
    pub fn is_done(&self) -> bool {
        self.err().is_some()
    }

    /// A channel that becomes ready (disconnected) once the context ends; use it in `select!`.
    pub fn done(&self) -> Receiver<()> {
        self.0.rx.clone()
    }

    /// Sleeps for `d`, returning early with the context's error if it ends first.
    pub fn sleep(&self, d: Duration) -> Result<(), ContextError> {
        if let Some(e) = self.err() {
            return Err(e);
        }
        select! {
            recv(self.0.rx) -> _ => Err(self.err().unwrap_or(ContextError::Canceled)),
            default(d) => Ok(()),
        }
    }

    /// A child context, canceled with this one.
    pub fn child(&self) -> Context {
        self.derive(None)
    }

    /// A child context that also ends with [`ContextError::DeadlineExceeded`] after `d`.
    pub fn with_timeout(&self, d: Duration) -> Context {
        self.derive(Some(Instant::now() + d))
    }

    fn derive(&self, deadline: Option<Instant>) -> Context {
        let child = Context::new();
        if let Some(e) = self.err() {
            child.end(e);
            return child;
        }
        let parent_rx = self.done();
        let parent: Weak<Inner> = Arc::downgrade(&self.0);
        let weak: Weak<Inner> = Arc::downgrade(&child.0);
        let child_rx = child.done();
        let at = match deadline {
            Some(t) => crossbeam_channel::at(t),
            None => crossbeam_channel::never(),
        };
        // The watcher ends when the parent ends, the deadline passes, or the child ends or is
        // dropped. A parent that is dropped without being canceled can no longer cancel the child.
        std::thread::spawn(move || {
            let mut parent_rx = parent_rx;
            loop {
                select! {
                    recv(parent_rx) -> _ => {
                        let e = parent.upgrade().and_then(|p| *p.err.lock().unwrap_or_else(|x| x.into_inner()));
                        match (e, weak.upgrade()) {
                            (Some(e), Some(c)) => end(&c, e),
                            (None, Some(_)) => {
                                parent_rx = crossbeam_channel::never();
                                continue;
                            }
                            _ => {}
                        }
                    }
                    recv(at) -> _ => {
                        if let Some(c) = weak.upgrade() {
                            end(&c, ContextError::DeadlineExceeded);
                        }
                    }
                    recv(child_rx) -> _ => {}
                }
                return;
            }
        });
        child
    }
}

fn end(inner: &Inner, e: ContextError) {
    let mut err = inner.err.lock().unwrap_or_else(|p| p.into_inner());
    if err.is_none() {
        *err = Some(e);
        inner.tx.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_wakes_waiters_and_children() {
        let ctx = Context::new();
        assert!(!ctx.is_done());
        let child = ctx.child();
        let grandchild = child.with_timeout(Duration::from_secs(3600));
        let waiter = {
            let c = grandchild.clone();
            std::thread::spawn(move || c.sleep(Duration::from_secs(3600)))
        };
        ctx.cancel();
        ctx.cancel();
        assert_eq!(waiter.join().unwrap(), Err(ContextError::Canceled));
        assert_eq!(child.err(), Some(ContextError::Canceled));
        assert!(child.done().recv().is_err());
        assert_eq!(
            ctx.child().err(),
            Some(ContextError::Canceled),
            "child of a canceled context"
        );
        assert_eq!(
            Context::canceled().sleep(Duration::from_secs(1)),
            Err(ContextError::Canceled)
        );
        assert!(format!("{ctx:?}").contains("Canceled"));
    }

    #[test]
    fn deadline_and_sleep() {
        let ctx = Context::default().with_timeout(Duration::from_millis(20));
        assert_eq!(
            ctx.sleep(Duration::from_secs(10)),
            Err(ContextError::DeadlineExceeded)
        );
        assert_eq!(ctx.err().unwrap().to_string(), "context deadline exceeded");
        assert_eq!(ContextError::Canceled.to_string(), "context canceled");
        assert_eq!(Context::new().sleep(Duration::from_millis(1)), Ok(()));
        // A dropped child's watcher ends; canceling the child does not touch the parent.
        let parent = Context::new();
        let c = parent.child();
        c.cancel();
        assert!(!parent.is_done());
        drop(parent.child());
    }
}
