//! The environment cron gives a job, and the accounts jobs run as.
use std::collections::BTreeMap;

/// The PATH cronie and vixie cron give jobs (`_PATH_DEFPATH`).
pub const CRON_PATH: &str = "/usr/bin:/bin";

/// The shell cron uses unless the crontab sets `SHELL=`.
pub const CRON_SHELL: &str = "/bin/sh";

/// The identity a job runs as.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Account {
    /// Login name.
    pub name: String,
    /// Home directory.
    pub home: String,
}

/// Describes the user running this process, falling back to `$USER`/`$LOGNAME` and `$HOME`.
pub fn current_account() -> Account {
    if let Ok(Some(u)) = nix::unistd::User::from_uid(nix::unistd::getuid()) {
        return Account {
            name: u.name,
            home: u.dir.to_string_lossy().into_owned(),
        };
    }
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let mut name = var("USER");
    if name.is_empty() {
        name = var("LOGNAME");
    }
    Account {
        name,
        home: var("HOME"),
    }
}

/// Resolves a login name to an [`Account`].
pub fn lookup_account(name: &str) -> Result<Account, String> {
    match nix::unistd::User::from_name(name) {
        Ok(Some(u)) => Ok(Account {
            name: u.name,
            home: u.dir.to_string_lossy().into_owned(),
        }),
        Ok(None) => Err(format!("user: unknown user {name}")),
        Err(e) => Err(format!("user: lookup username {name}: {}", e.desc())),
    }
}

/// Builds the environment cronie gives a job: `SHELL=/bin/sh`, `PATH=/usr/bin:/bin`, `HOME`,
/// `LOGNAME` and `USER` of the account, then the crontab's env lines (`entry`) on top.
/// As in cronie, `LOGNAME` and `USER` always name the account and cannot be overridden.
/// Nothing from the calling process's environment leaks in.
pub fn cron_env(acct: &Account, entry: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("SHELL".to_string(), CRON_SHELL.to_string());
    env.insert("PATH".to_string(), CRON_PATH.to_string());
    if !acct.home.is_empty() {
        env.insert("HOME".to_string(), acct.home.clone());
    }
    env.extend(entry.iter().map(|(k, v)| (k.clone(), v.clone())));
    if !acct.name.is_empty() {
        env.insert("LOGNAME".to_string(), acct.name.clone());
        env.insert("USER".to_string(), acct.name.clone());
    }
    env
}

/// Turns an env map into sorted `K=V` pairs.
pub fn env_list(env: &BTreeMap<String, String>) -> Vec<String> {
    let mut out: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    out.sort();
    out
}

/// Parses `K=V` pairs (as from the process environment) into a map; later duplicates win.
pub fn env_map<I, S>(pairs: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut env = BTreeMap::new();
    for p in pairs {
        if let Some((k, v)) = p.as_ref().split_once('=')
            && !k.is_empty()
        {
            env.insert(k.to_string(), v.to_string());
        }
    }
    env
}

/// The current process environment as a map (non-UTF-8 entries are skipped).
pub fn process_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}
