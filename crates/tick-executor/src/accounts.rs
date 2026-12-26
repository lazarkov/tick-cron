//! Account checks before a job runs as another user: the part of cron's PAM account stack that
//! always applies, without linking PAM.
//!
//! cron runs `pam_acct_mgmt` for every job, and on Linux the account stack is `pam_unix`
//! (Debian's `common-account`, Red Hat's `password-auth`). This module refuses exactly what
//! `pam_unix`'s account module refuses, from the user's `/etc/shadow` entry (Linux-PAM
//! `check_shadow_expiry`, 1.5/1.6):
//!
//! - the account expire date has been reached (`today >= sp_expire`, `sp_expire != -1`):
//!   "User account has expired" (`PAM_ACCT_EXPIRED`; `chage -E 0` expires an account now);
//! - the last change is 0 (`chage -d 0`, `passwd -e`): a password change is enforced
//!   (`PAM_NEW_AUTHTOK_REQD`, which cron also treats as a failure);
//! - the password is past its maximum age, and also past maximum age + inactivity
//!   (`PAM_AUTHTOK_EXPIRED`), or just past its maximum age (`PAM_NEW_AUTHTOK_REQD`).
//!   A last change in the future is accepted, as `pam_unix` does.
//!
//! What it deliberately does **not** refuse, matching `pam_unix`: a locked password (`!` or `*`
//! in the password field, `passwd -l`, `usermod -L`). `pam_unix`'s account module never looks at
//! the hash; only authentication would fail, and cron does not authenticate. A locked account
//! keeps running its cron jobs under cron, so it does under tick (lock *and* expire it,
//! `usermod -L -e 1`, to stop them).
//!
//! Differences from PAM, all in the permissive direction: a user without an `/etc/shadow` entry
//! (accounts from LDAP/SSSD, or a shadow file tick cannot read) is not checked here (`pam_unix`
//! would ask NSS or fail with "Authentication service cannot retrieve authentication
//! information"); a malformed entry is skipped as glibc skips it. Other account modules
//! (`pam_access`, `pam_time`, `pam_sss`) need the `pam` feature, which runs the real stack.
//!
//! `/etc/shadow` is parsed directly (there is no safe `getspnam`); only the numeric aging fields
//! are kept, never the hashes. The parse is cached and re-read when the file's identity, size or
//! modification time changes.
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The shadow password file.
pub const SHADOW: &str = "/etc/shadow";

/// The aging fields of one `/etc/shadow` entry, in days since 1970-01-01; -1 for an empty field
/// (as glibc's `sgetspent` reports it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Aging {
    pub last_change: i64,
    pub max: i64,
    pub inactive: i64,
    pub expire: i64,
}

/// Why `pam_unix`'s account module would refuse an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `PAM_ACCT_EXPIRED`.
    AccountExpired { expire: i64 },
    /// `PAM_NEW_AUTHTOK_REQD` with a last change of 0: the administrator enforced a change.
    ChangeEnforced,
    /// `PAM_NEW_AUTHTOK_REQD`: the password is older than its maximum age.
    PasswordAged { max: i64 },
    /// `PAM_AUTHTOK_EXPIRED`: past maximum age and the inactivity period.
    PasswordInactive { max: i64, inactive: i64 },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The first part is pam_strerror's text, what cron logs for the same refusal.
        match *self {
            Refusal::AccountExpired { expire } => write!(
                f,
                "User account has expired (expire date {} in /etc/shadow)",
                day_name(expire)
            ),
            Refusal::ChangeEnforced => f.write_str(
                "Authentication token is no longer valid; new one required (password change enforced by the administrator)",
            ),
            Refusal::PasswordAged { max } => write!(
                f,
                "Authentication token is no longer valid; new one required (password older than its maximum age of {max} days)"
            ),
            Refusal::PasswordInactive { max, inactive } => write!(
                f,
                "Authentication token expired (password older than its maximum age of {max} days plus {inactive} inactive days)"
            ),
        }
    }
}

fn day_name(days: i64) -> String {
    jiff::Timestamp::from_second(days.saturating_mul(86_400))
        .map(|t| t.strftime("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| format!("day {days}"))
}

/// `pam_unix`'s `check_shadow_expiry` for an entry on day `today` (days since the epoch, UTC).
pub fn check_aging(a: &Aging, today: i64) -> Result<(), Refusal> {
    if a.expire != -1 && today >= a.expire {
        return Err(Refusal::AccountExpired { expire: a.expire });
    }
    if a.last_change == 0 {
        return Err(Refusal::ChangeEnforced);
    }
    if today < a.last_change {
        // "password changed in future": accepted.
        return Ok(());
    }
    // Saturating: the fields come from /etc/shadow and may hold any i64.
    let age = today.saturating_sub(a.last_change);
    if age > a.max
        && age > a.inactive
        && age > a.max.saturating_add(a.inactive)
        && a.max != -1
        && a.inactive != -1
    {
        return Err(Refusal::PasswordInactive {
            max: a.max,
            inactive: a.inactive,
        });
    }
    if age > a.max && a.max != -1 {
        return Err(Refusal::PasswordAged { max: a.max });
    }
    Ok(())
}

fn field(s: &str) -> Option<i64> {
    if s.is_empty() {
        return Some(-1);
    }
    // glibc accepts an optional sign; anything else makes the line unparsable.
    s.parse::<i64>().ok()
}

/// Parses one shadow line into its user name and aging fields. `None` for comments, NIS
/// `+`/`-` entries and lines glibc would not parse.
pub fn parse_line(line: &str) -> Option<(&str, Aging)> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.starts_with(['#', '+', '-']) {
        return None;
    }
    let f: Vec<&str> = line.split(':').collect();
    if f.len() < 9 || f[0].is_empty() {
        return None;
    }
    // f[1] (the hash) is never kept.
    let (last_change, _min, max, _warn, inactive, expire) = (
        field(f[2])?,
        field(f[3])?,
        field(f[4])?,
        field(f[5])?,
        field(f[6])?,
        field(f[7])?,
    );
    Some((
        f[0],
        Aging {
            last_change,
            max,
            inactive,
            expire,
        },
    ))
}

/// Parses a shadow file's text; the first entry for a name wins (as `getspnam` finds it).
pub fn parse(text: &str) -> HashMap<String, Aging> {
    parse_bytes(text.as_bytes())
}

/// [`parse`] for the file's bytes, line by line: a byte that is not UTF-8 (a hash or comment
/// in another encoding, a stray byte) costs only its own line, never every account's check.
/// Only the name must decode exactly; the other fields are numbers or never read.
pub fn parse_bytes(b: &[u8]) -> HashMap<String, Aging> {
    let mut m = HashMap::new();
    for raw in b.split(|c| *c == b'\n') {
        let name_end = raw.iter().position(|c| *c == b':').unwrap_or(raw.len());
        if std::str::from_utf8(&raw[..name_end]).is_err() {
            continue;
        }
        let line = String::from_utf8_lossy(raw);
        if let Some((name, a)) = parse_line(&line) {
            m.entry(name.to_string()).or_insert(a);
        }
    }
    m
}

/// What identifies one version of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

struct Cache {
    path: PathBuf,
    stamp: Stamp,
    entries: HashMap<String, Aging>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// The aging fields for `user` in `path`, from the cache unless the file changed. `None` when
/// the file is missing or unreadable or has no (parsable) entry for `user`.
pub fn lookup(path: &Path, user: &str) -> Option<Aging> {
    let md = std::fs::metadata(path).ok()?;
    let stamp = Stamp {
        dev: md.dev(),
        ino: md.ino(),
        size: md.size(),
        mtime: (md.mtime(), md.mtime_nsec()),
        ctime: (md.ctime(), md.ctime_nsec()),
    };
    let mut c = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let fresh = c
        .as_ref()
        .is_some_and(|c| c.path == path && c.stamp == stamp);
    if !fresh {
        let b = std::fs::read(path).ok()?;
        *c = Some(Cache {
            path: path.to_path_buf(),
            stamp,
            entries: parse_bytes(&b),
        });
    }
    c.as_ref()?.entries.get(user).copied()
}

/// Today in days since 1970-01-01 (UTC), as `pam_unix` counts: `time(NULL) / 86400`.
pub fn today() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(0)
}

/// Refuses running a job as `user` if `pam_unix`'s account module would (see the module docs).
pub fn check(user: &str) -> Result<(), String> {
    check_in(Path::new(SHADOW), user, today())
}

/// [`check`] against a given shadow file and day (tests).
pub fn check_in(path: &Path, user: &str, today: i64) -> Result<(), String> {
    match lookup(path, user) {
        None => Ok(()),
        Some(a) => check_aging(&a, today).map_err(|r| {
            format!(
                "run as {}: account check: {r}",
                tick_assert::go::quote(user)
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aging(last_change: i64, max: i64, inactive: i64, expire: i64) -> Aging {
        Aging {
            last_change,
            max,
            inactive,
            expire,
        }
    }

    /// Extreme /etc/shadow fields neither panic nor wrap into "not expired" (fuzzer case).
    #[test]
    fn extreme_shadow_fields_do_not_overflow() {
        let r = check_aging(&aging(i64::MIN, 0, 1, -1), 20_000);
        assert!(r.is_err(), "{r:?}");
    }

    #[test]
    fn expiry_matches_pam_unix() {
        let today = 20_000;
        // Never expires, normal aging.
        assert_eq!(check_aging(&aging(19_990, 99_999, -1, -1), today), Ok(()));
        // Expire date reached today (>=), or long ago (chage -E 0).
        for e in [0, 1, 19_999, 20_000] {
            assert_eq!(
                check_aging(&aging(19_990, 99_999, -1, e), today),
                Err(Refusal::AccountExpired { expire: e })
            );
        }
        assert_eq!(
            check_aging(&aging(19_990, 99_999, -1, 20_001), today),
            Ok(())
        );
        // Expiry wins over everything else.
        assert!(matches!(
            check_aging(&aging(0, 1, 1, 5), today),
            Err(Refusal::AccountExpired { .. })
        ));
        // chage -d 0: change enforced.
        assert_eq!(
            check_aging(&aging(0, -1, -1, -1), today),
            Err(Refusal::ChangeEnforced)
        );
        // Changed in the future: accepted even with a tiny max age.
        assert_eq!(check_aging(&aging(20_010, 1, 1, -1), today), Ok(()));
        // Aged past max: a new one is required; past max + inactive: expired.
        assert_eq!(
            check_aging(&aging(19_900, 90, -1, -1), today),
            Err(Refusal::PasswordAged { max: 90 })
        );
        assert_eq!(
            check_aging(&aging(19_900, 90, 30, -1), today),
            Err(Refusal::PasswordAged { max: 90 })
        );
        assert_eq!(
            check_aging(&aging(19_800, 90, 30, -1), today),
            Err(Refusal::PasswordInactive {
                max: 90,
                inactive: 30
            })
        );
        // Exactly at max age is still fine (strictly greater refuses).
        assert_eq!(check_aging(&aging(19_910, 90, -1, -1), today), Ok(()));
        // An empty last-change field (-1) with no max is fine.
        assert_eq!(check_aging(&aging(-1, -1, -1, -1), today), Ok(()));
    }

    #[test]
    fn locked_accounts_are_not_refused() {
        let m = parse("locked:!$6$abc:19000:0:99999:7:::\nstar:*:19000:0:99999:7:::\n");
        for u in ["locked", "star"] {
            assert_eq!(check_aging(&m[u], 20_000), Ok(()), "{u}");
        }
    }

    #[test]
    fn parses_like_glibc() {
        let m = parse(
            "# comment\n+nis::::::::\nroot:*:19000:0:99999:7:::\nbob:x:19000::90:7:30:20500:\nbad:x:abc:0:99999:7:::\nshort:x:1\nbob:x:1:::::5:\n",
        );
        assert_eq!(m["root"], aging(19_000, 99_999, -1, -1));
        assert_eq!(m["bob"], aging(19_000, 90, 30, 20_500));
        assert!(!m.contains_key("bad") && !m.contains_key("short") && !m.contains_key("+nis"));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn bytes_that_are_not_utf8_cost_only_their_line() {
        let mut f = b"# caf\xe9\nold:$6$\xff\xfe:19000:0:99999:7::1:\n".to_vec();
        f.extend_from_slice(b"b\xe4d:x:19000:0:99999:7::1:\nbob:x:19000:0:99999:7::1:\n");
        let m = parse_bytes(&f);
        assert_eq!(m["bob"], aging(19_000, 99_999, -1, 1));
        // A bad byte in the (unread) hash keeps the line; in the name it is skipped.
        assert_eq!(m["old"], aging(19_000, 99_999, -1, 1));
        assert_eq!(m.len(), 2);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shadow");
        std::fs::write(&p, &f).unwrap();
        let e = check_in(&p, "bob", 20_000).unwrap_err();
        assert!(e.contains("User account has expired"), "{e}");
    }

    #[test]
    fn cache_reloads_when_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shadow");
        std::fs::write(&p, "bob:x:19000:0:99999:7:::\n").unwrap();
        assert_eq!(check_in(&p, "bob", 20_000), Ok(()));
        assert_eq!(check_in(&p, "nobody-here", 20_000), Ok(()));
        // Same size, different content: the mtime/ctime stamp catches it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&p, "bob:x:19000:0:99999:7::1:\n").unwrap();
        let e = check_in(&p, "bob", 20_000).unwrap_err();
        assert!(
            e.starts_with(
                "run as \"bob\": account check: User account has expired (expire date 1970-01-02"
            ),
            "{e}"
        );
        // A missing file checks nothing.
        assert_eq!(check_in(&dir.path().join("none"), "bob", 20_000), Ok(()));
    }
}
