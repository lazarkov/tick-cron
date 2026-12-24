//! Overlap locks: one flock'ed file per job.
use sha1::{Digest, Sha1};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Why a lock could not be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockError {
    /// Another process (a previous run) holds the lock.
    Held,
    /// The lock file could not be created or locked.
    Io(String),
}

/// A held lock; dropping it releases the lock (the file stays).
pub struct LockGuard {
    _lock: nix::fcntl::Flock<fs::File>,
}

/// Lowercase hex of `b`.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The lock file for `job_id` inside `dir`: a readable, filesystem-safe name plus a short
/// hash, so distinct IDs never collide after sanitizing.
pub fn lock_path(dir: &Path, job_id: &str) -> PathBuf {
    let mut safe: String = job_id
        .chars()
        .map(|r| {
            if r.is_ascii_alphanumeric() || matches!(r, '-' | '_' | '.') {
                r
            } else {
                '_'
            }
        })
        .collect();
    if safe.len() > 64 {
        safe.truncate(64); // ASCII only: every char is one byte
    }
    let sum = Sha1::digest(job_id.as_bytes());
    dir.join(format!("{safe}-{}.lock", hex(&sum[..4])))
}

/// Takes a non-blocking exclusive flock on `path`. The lock file is never removed (removing it
/// would race with a concurrent locker); the lock dies with the descriptor, so a crashed agent
/// never leaves a stale lock behind.
pub fn acquire_lock(path: &Path) -> Result<LockGuard, LockError> {
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| LockError::Io(crate::proc::io_error(&e)))?;
        // Root takes locks for every user's jobs: refuse a lock directory another user
        // could have planted or can write to (they could hold the locks or swap in symlinks).
        if crate::is_root() {
            tick_api::fsutil::check_dir_owned_by(dir, 0)
                .map_err(|e| LockError::Io(format!("unsafe lock directory: {e}")))?;
        }
    }
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        // Never follow a symlink: as root that would create or open any file on the system.
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(path)
        .map_err(|e| {
            LockError::Io(format!(
                "open {}: {}",
                path.display(),
                crate::proc::io_error(&e)
            ))
        })?;
    match nix::fcntl::Flock::lock(f, nix::fcntl::FlockArg::LockExclusiveNonblock) {
        Ok(l) => Ok(LockGuard { _lock: l }),
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => Err(LockError::Held),
        Err((_, e)) => Err(LockError::Io(e.desc().to_lowercase())),
    }
}
