//! `tick doctor`: diagnose "works in my shell, not in cron" for a command or job.
use crate::flags::FlagSet;
use crate::jobs::{load_jobs, sources_from_flags};
use crate::{App, shell_command};
use std::time::Duration;
use tick_executor::{Context, cron_env, current_account, lookup_account, process_env};

const USAGE: &str = "usage: tick doctor [flags] COMMAND...      e.g. tick doctor 'python3 /opt/report.py'\n       \
tick doctor [flags] --job NAME\n\n\
Runs the command twice, in a cron-like environment and in your login shell's, and explains\n\
the differences. Use --static to skip running it (the command runs for real otherwise).";

pub fn cmd_doctor(app: &App, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("doctor");
    fs.usage = USAGE.to_string();
    fs.string(
        "job",
        "",
        "diagnose this crontab job (by name) instead of a command",
    );
    fs.list("crontab", "user crontab file to find --job in (repeatable; default: crontab -l, or system crontabs as root)");
    fs.list("system", "system crontab file (repeatable)");
    fs.bool("static", false, "analyze only; do not run the command");
    fs.duration(
        "timeout",
        Duration::from_secs(60),
        "time limit for each run",
    );
    fs.bool(
        "current-env",
        false,
        "compare against this process's environment instead of a fresh login shell",
    );
    let Ok(pos) = app.parse_flags(&mut fs, args) else {
        return 2;
    };
    let job = fs.get_str("job");
    // "tick doctor NAME" with a single word that names a job also works.
    if job.is_empty() && pos.is_empty() {
        app.usage(&fs);
        return 2;
    }

    let mut acct = current_account();
    let mut opts = tick_doctor::Options {
        execute: !fs.get_bool("static"),
        timeout: fs.get_dur("timeout"),
        ..tick_doctor::Options::default()
    };
    let mut entry_env = std::collections::BTreeMap::new();
    if !job.is_empty() || (pos.len() == 1 && !pos[0].contains([' ', '/'])) {
        let name = if job.is_empty() {
            pos[0].clone()
        } else {
            job.clone()
        };
        let l = load_jobs(
            app,
            &sources_from_flags(&fs.get_list("crontab"), &fs.get_list("system")),
        );
        match l.jobs.iter().rev().find(|j| j.id == name) {
            Some(found) => {
                // Another user's job: as root, run it as that user (never as root), and only
                // when asked for by --job, so a bare word cannot pick up someone's job by name.
                let other = !found.owner.is_empty() && found.owner != acct.name;
                if other && tick_executor::is_root() {
                    if job.is_empty() {
                        return app.errorf(&format!(
                            "{} is a job of {}: use --job {} to diagnose another user's job (it runs as {})",
                            tick_assert::go::quote(&name),
                            found.owner,
                            name,
                            found.owner
                        ));
                    }
                    opts.user = found.owner.clone();
                }
                opts.command = found.entry.command.clone();
                opts.stdin = found.entry.stdin.clone();
                opts.raw = false;
                entry_env = (*found.entry.env).clone();
                if let Ok(a) = lookup_account(&found.owner) {
                    acct = a;
                }
                app.out(&format!(
                    "job {} ({}): {}\n",
                    found.id, found.source, found.entry.raw
                ));
            }
            None if !job.is_empty() => {
                for w in &l.warnings {
                    app.err(&format!("tick: {w}\n"));
                }
                if let Some(e) = &l.err {
                    return app.errorf(&format!("job {}: {e}", tick_assert::go::quote(&name)));
                }
                return app.errorf(&format!(
                    "no job named {} in the crontab(s)",
                    tick_assert::go::quote(&name)
                ));
            }
            None => {}
        }
    }
    if opts.command.is_empty() {
        opts.command = shell_command(&pos);
        opts.raw = true;
    }

    let cron_vars = cron_env(&acct, &entry_env);
    opts.cron = tick_doctor::Env {
        name: "cron".into(),
        shell: cron_vars.get("SHELL").cloned().unwrap_or_default(),
        dir: cron_vars.get("HOME").cloned().unwrap_or_default(),
        vars: cron_vars,
    };
    let mut shell_vars = process_env();
    if !opts.user.is_empty() {
        // The owner's login shell, run as the owner: root's own environment is beside the point.
        let login = nix::unistd::User::from_name(&opts.user)
            .ok()
            .flatten()
            .map(|u| u.shell.to_string_lossy().into_owned())
            .unwrap_or_default();
        match tick_doctor::login_shell_env_as(&Context::new(), &acct, &login) {
            Ok(env) => shell_vars = env,
            Err(e) => {
                app.err(&format!(
                    "tick: {e}; comparing against {}'s basic environment\n",
                    acct.name
                ));
                shell_vars = [("HOME", acct.home.as_str()), ("USER", acct.name.as_str())]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();
            }
        }
    } else if !fs.get_bool("current-env") {
        match tick_doctor::login_shell_env(
            &Context::new(),
            &app.getenv("SHELL").unwrap_or_default(),
        ) {
            Ok(env) => shell_vars = env,
            Err(e) => app.err(&format!(
                "tick: {e}; comparing against the current environment\n"
            )),
        }
    }
    let cwd = if opts.user.is_empty() {
        std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        acct.home.clone()
    };
    opts.shell = tick_doctor::Env {
        name: "shell".into(),
        shell: shell_vars.get("SHELL").cloned().unwrap_or_default(),
        dir: cwd,
        vars: shell_vars,
    };
    if opts.execute {
        app.err("tick: running the command in both environments (use --static to skip)…\n");
    }
    let r = tick_doctor::diagnose(&Context::new(), opts);
    let mut buf = Vec::new();
    let _ = r.write(&mut buf);
    app.out(&String::from_utf8_lossy(&buf));
    if r.problems() > 0 { 1 } else { 0 }
}
