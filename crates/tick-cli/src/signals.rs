//! Signals and crontab change notifications for one command, on one thread: SIGINT/SIGTERM
//! cancel the context, SIGHUP asks for a reload, and (Linux) inotify reports edits to the
//! crontabs as they happen, so the agent neither polls the files nor runs a thread for it.
use crossbeam_channel::{Receiver, Sender};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use tick_executor::Context;

/// Cancellation and reload signals for one command.
pub struct SignalScope {
    /// Canceled on SIGINT or SIGTERM.
    pub ctx: Context,
    /// Receives on SIGHUP (only when asked for).
    pub hup: Receiver<()>,
    /// File change notifications, when the platform has them (real scopes with SIGHUP only).
    pub changes: Option<Arc<Changes>>,
    stop: Option<(UnixStream, Vec<signal_hook::SigId>)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SignalScope {
    /// A scope driven by the caller (tests): `ctx` and `hup` are used as given.
    pub fn manual(ctx: Context, hup: Receiver<()>) -> SignalScope {
        SignalScope {
            ctx,
            hup,
            changes: None,
            stop: None,
            thread: None,
        }
    }

    /// Real signal handling: SIGINT/SIGTERM cancel the context; with `hup`, SIGHUP is delivered
    /// on the channel and file changes can be watched. Handlers are removed when the scope drops.
    pub fn system(hup: bool) -> SignalScope {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let ctx = Context::new();
        let (htx, hrx) = crossbeam_channel::bounded(1);
        let Ok(scope) = Self::try_system(hup, &ctx, htx, &hrx, [SIGINT, SIGTERM], SIGHUP) else {
            return SignalScope::manual(ctx, hrx);
        };
        scope
    }

    fn try_system(
        hup: bool,
        ctx: &Context,
        htx: Sender<()>,
        hrx: &Receiver<()>,
        cancel_sigs: [i32; 2],
        hup_sig: i32,
    ) -> std::io::Result<SignalScope> {
        let (mut cancel_rd, cancel_wr) = UnixStream::pair()?;
        let (mut hup_rd, hup_wr) = UnixStream::pair()?;
        let (stop_rd, stop_wr) = UnixStream::pair()?;
        for s in [&cancel_rd, &hup_rd, &stop_rd] {
            s.set_nonblocking(true)?;
        }
        let mut ids = Vec::new();
        let mut register = |sig, w: &UnixStream| -> std::io::Result<()> {
            ids.push(signal_hook::low_level::pipe::register(sig, w.try_clone()?)?);
            Ok(())
        };
        for sig in cancel_sigs {
            register(sig, &cancel_wr)?;
        }
        if hup {
            register(hup_sig, &hup_wr)?;
        }
        let changes = if hup { Changes::new() } else { None };
        let (c, ch) = (ctx.clone(), changes.clone());
        let thread = std::thread::spawn(move || {
            loop {
                let mut fds = vec![
                    PollFd::new(cancel_rd.as_fd(), PollFlags::POLLIN),
                    PollFd::new(hup_rd.as_fd(), PollFlags::POLLIN),
                    PollFd::new(stop_rd.as_fd(), PollFlags::POLLIN),
                ];
                if let Some(fd) = ch.as_ref().and_then(|c| c.fd()) {
                    fds.push(PollFd::new(fd, PollFlags::POLLIN));
                }
                match poll(&mut fds, PollTimeout::NONE) {
                    Ok(_) => {}
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => return,
                }
                let ready: Vec<bool> = fds
                    .iter()
                    .map(|f| f.revents().is_some_and(|r| !r.is_empty()))
                    .collect();
                drop(fds);
                if ready[2] {
                    return;
                }
                if ready[0] && drain(&mut cancel_rd) {
                    c.cancel();
                }
                if ready[1] && drain(&mut hup_rd) {
                    let _ = htx.try_send(());
                }
                if ready.get(3) == Some(&true)
                    && let Some(ch) = &ch
                {
                    ch.pump();
                }
            }
        });
        Ok(SignalScope {
            ctx: ctx.clone(),
            hup: hrx.clone(),
            changes,
            stop: Some((stop_wr, ids)),
            thread: Some(thread),
        })
    }
}

/// Reads all bytes a signal handler wrote; true if there were any.
fn drain(s: &mut UnixStream) -> bool {
    let mut buf = [0u8; 64];
    let mut any = false;
    loop {
        match s.read(&mut buf) {
            Ok(0) => return any,
            Ok(_) => any = true,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return any,
        }
    }
}

impl Drop for SignalScope {
    fn drop(&mut self) {
        if let Some((mut stop, ids)) = self.stop.take() {
            for id in ids {
                signal_hook::low_level::unregister(id);
            }
            let _ = stop.write_all(b"x");
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

/// Notifications of changes to files in watched directories (inotify; `None` elsewhere).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Changes {
    tx: Sender<()>,
    rx: Receiver<()>,
    #[cfg(target_os = "linux")]
    inner: linux::Watches,
}

impl Changes {
    /// A watcher, or `None` when the platform cannot notify.
    pub fn new() -> Option<Arc<Changes>> {
        let (tx, rx) = crossbeam_channel::bounded::<()>(1);
        #[cfg(target_os = "linux")]
        {
            let inner = linux::Watches::new()?;
            Some(Arc::new(Changes { tx, rx, inner }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (tx, rx);
            None
        }
    }

    /// Receives (coalesced) when a watched file may have changed.
    pub fn changed(&self) -> Receiver<()> {
        self.rx.clone()
    }

    /// Watches `dir` for changes to the entry `name`, or to any entry when `None`. False when
    /// the directory cannot be watched (e.g. it does not exist).
    pub fn watch(&self, dir: &Path, name: Option<&OsStr>) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.inner.watch(dir, name)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (dir, name);
            false
        }
    }

    /// Reads pending notifications without blocking and signals if any matters.
    pub fn pump(&self) {
        #[cfg(target_os = "linux")]
        if self.inner.pump() {
            let _ = self.tx.try_send(());
        }
    }

    fn fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        #[cfg(target_os = "linux")]
        {
            Some(self.inner.fd())
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// `(directory, entry)` pairs that cover `paths`: each file's parent, filtered to its name (an
/// editor's atomic rename replaces the file, so the file itself is not what to watch).
pub fn watch_targets(files: &[&Path]) -> Vec<(std::path::PathBuf, Option<OsString>)> {
    files
        .iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_os_string();
            let dir = match p.parent() {
                Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                _ => std::path::PathBuf::from("."),
            };
            Some((dir, Some(name)))
        })
        .collect()
}

#[cfg(target_os = "linux")]
mod linux {
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
    use std::collections::{HashMap, HashSet};
    use std::ffi::{OsStr, OsString};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::path::Path;
    use std::sync::Mutex;

    /// Per watch: the entry names that matter (`None`: all of them).
    type Filters = HashMap<WatchDescriptor, Option<HashSet<OsString>>>;

    pub(super) struct Watches {
        fd: Inotify,
        filters: Mutex<Filters>,
    }

    impl Watches {
        pub(super) fn new() -> Option<Watches> {
            let fd = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC).ok()?;
            Some(Watches {
                fd,
                filters: Mutex::new(HashMap::new()),
            })
        }

        pub(super) fn fd(&self) -> BorrowedFd<'_> {
            self.fd.as_fd()
        }

        pub(super) fn watch(&self, dir: &Path, name: Option<&OsStr>) -> bool {
            let flags = AddWatchFlags::IN_CREATE
                | AddWatchFlags::IN_DELETE
                | AddWatchFlags::IN_MOVED_FROM
                | AddWatchFlags::IN_MOVED_TO
                | AddWatchFlags::IN_CLOSE_WRITE
                | AddWatchFlags::IN_MODIFY
                | AddWatchFlags::IN_ATTRIB
                | AddWatchFlags::IN_DELETE_SELF
                | AddWatchFlags::IN_MOVE_SELF
                | AddWatchFlags::IN_ONLYDIR;
            let Ok(wd) = self.fd.add_watch(dir, flags) else {
                return false;
            };
            let mut f = self.filters.lock().unwrap_or_else(|p| p.into_inner());
            let entry = f.entry(wd).or_insert_with(|| Some(HashSet::new()));
            match (entry.as_mut(), name) {
                (Some(set), Some(n)) => {
                    set.insert(n.to_os_string());
                }
                _ => *entry = None,
            }
            true
        }

        /// Reads what is queued; true if any event concerns a watched entry.
        pub(super) fn pump(&self) -> bool {
            let mut hit = false;
            while let Ok(evs) = self.fd.read_events() {
                if evs.is_empty() {
                    break;
                }
                let mut f = self.filters.lock().unwrap_or_else(|p| p.into_inner());
                for ev in evs {
                    if ev.mask.intersects(
                        AddWatchFlags::IN_Q_OVERFLOW
                            | AddWatchFlags::IN_DELETE_SELF
                            | AddWatchFlags::IN_MOVE_SELF
                            | AddWatchFlags::IN_IGNORED,
                    ) {
                        hit = true; // lost events or a vanished directory: look again
                        if ev.mask.contains(AddWatchFlags::IN_IGNORED) {
                            f.remove(&ev.wd);
                        }
                        continue;
                    }
                    hit |= match (f.get(&ev.wd), &ev.name) {
                        (Some(None), _) => true,
                        (Some(Some(set)), Some(n)) => set.contains(n),
                        _ => false,
                    };
                }
            }
            hit
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_targets_are_parent_dirs_filtered_by_name() {
        let t = watch_targets(&[Path::new("/etc/crontab"), Path::new("tab")]);
        assert_eq!(
            t,
            vec![
                ("/etc".into(), Some(OsString::from("crontab"))),
                (".".into(), Some(OsString::from("tab"))),
            ]
        );
    }

    #[test]
    fn system_scope_cancels_on_sigterm_and_stops_on_drop() {
        let scope = SignalScope::system(true);
        assert!(!scope.ctx.is_done());
        signal_hook::low_level::raise(signal_hook::consts::SIGHUP).unwrap();
        assert!(
            scope
                .hup
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok()
        );
        signal_hook::low_level::raise(signal_hook::consts::SIGTERM).unwrap();
        let _ = scope
            .ctx
            .done()
            .recv_timeout(std::time::Duration::from_secs(5)); // closes
        assert!(scope.ctx.is_done());
        drop(scope); // joins the thread
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn changes_report_only_watched_entries() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let c = Changes::new().expect("inotify");
        assert!(c.watch(dir.path(), Some(OsStr::new("crontab"))));
        assert!(c.watch(other.path(), None));
        assert!(!c.watch(&dir.path().join("missing"), None));
        let rx = c.changed();

        std::fs::write(dir.path().join("unrelated"), "x").unwrap();
        c.pump();
        assert!(rx.try_recv().is_err(), "a file nobody watches");

        // An editor's save: write a temp file, rename it over the crontab.
        std::fs::write(dir.path().join(".crontab.tmp"), "* * * * * true\n").unwrap();
        std::fs::rename(dir.path().join(".crontab.tmp"), dir.path().join("crontab")).unwrap();
        c.pump();
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err(), "coalesced");

        std::fs::write(other.path().join("anything"), "x").unwrap();
        c.pump();
        assert!(rx.try_recv().is_ok(), "a whole-directory watch");

        drop(other);
        c.pump();
        assert!(rx.try_recv().is_ok(), "the directory went away");
    }
}
