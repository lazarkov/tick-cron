# Tick

A crontab-compatible cron with the reliability layer cron never had: retries, timeouts, overlap locks, captured output, a local run journal, "works in my shell but not in cron" diagnosis, output assertions, and alerts when a job fails, runs late, or doesn't run.

Keep your crontab. Tick reads it unchanged. Tick-specific settings live in comments, so the same file still works under plain cron:

```
# tick: name=nightly-db retries=3 timeout=2h expect.file=/backups/db-*.sql.gz expect.newer=25h
0 2 * * * /usr/local/bin/backup.sh
```

## Why Tick

- **Your crontab, unchanged.** The same expressions, `MAILTO`, `%` stdin, `@reboot` and `/etc/cron.d` rules as cron, the same trust checks on crontab files, PAM and SELinux contexts like cronie. Tick reads what cron reads, and you can move in stages: `tick shadow` only observes cron's logs (inventory and missed runs), exec mode wraps single jobs, replace mode takes over.
- **Know when a job didn't run.** Every run is journaled with exit code, duration and output. `tick logs` and `tick status` answer "did last night's backup run, and what did it print?" without grepping syslog. Missed runs (downtime, clock jumps) are recorded and can catch up once.
- **Reliability cron never had.** Per-job retries with backoff, timeouts that kill the whole job, overlap locks, output assertions (`expect.stdout~`, `expect.file`, `expect.newer`), and alerts through the control plane when a job fails, runs late or goes silent.
- **"Works in my shell but not in cron", diagnosed.** `tick doctor` compares the environment a job gets under cron with the owner's login shell and points at what differs.
- **Faster under load.** Tick supervises each run from a lightweight thread and starts root's jobs with `posix_spawn`, where cron keeps a forked copy of itself per running job, so bursts and long-running jobs cost far less (measured below).
- **Built for shared hosts.** Users cannot starve each other or the daemon: per-user caps on concurrent runs, processes and journal space, a cgroup per run so timeouts kill everything, escaped terminal output, and job names a user cannot hijack. See the security paragraph under Commands.
- **One static binary.** Rust, about 5 MB, SQLite bundled, no runtime dependencies.

### Performance against cron

Debian's `cron` 3.0pl1 and Tick on the same Linux host (arm64, Docker, 4 CPUs each, no network), both running as root:

| | cron | Tick |
|---|---|---|
| 1,000 jobs due at once: last job started after | 2.30 s | **0.41 s** (5.6× sooner) |
| 1,000 jobs due at once: CPU used | 2.4 s | **1.44 s** (40% less) |
| 300 long-running jobs: memory | 72.8 MB | **10.3 MB** (7× less) |
| 300 long-running jobs: last job started after | 1.27 s | **0.14 s** (9× sooner) |
| Jobs with heavy output: CPU | 781 ms | **695 ms** |
| Idle: wake-ups per minute | 1 | 1 |
| Idle: memory | **0.67 MB** | 1.43 MB |
| 5,000-job crontab: startup | **8–10 ms** | 27–28 ms |

cron stays smaller when idle and loads a huge crontab faster; Tick is ahead as soon as jobs run, and it keeps every run's record while doing so. Measured before the latest security round, which changed only the paths for other users' jobs and the planner after long downtime.

Status: pre-release (0.1). The agent and the control plane are written in Rust (a Cargo workspace in `crates/`); the original Go implementation has been retired. Linux and macOS.

## Install
Needs Rust 1.89 or newer.
```
cargo install --path crates/tick-cli     # the agent: tick
cargo install --path crates/tick-uplink  # its control-plane helper: tick-uplink (only for --server)
cargo install --path crates/tickd        # the control plane: tickd
```
or `cargo build --release` and copy `target/release/tick`, `tick-uplink` and `tickd`. SQLite is bundled; there are no runtime dependencies.

Debian packages (`tick`, with the systemd units and a setgid `tick-crontab`; `tickd`): `scripts/build-deb.sh` (`DEB_ARCH=amd64` cross-builds from arm64); RPMs for RHEL 9, Rocky, Alma and Fedora: `scripts/build-rpm.sh` (there `tick-crontab` is not set-id, so non-root users keep cronie's crontab and root uses `tick-crontab -u`); container images in `packaging/docker/`. See [docs/install.md](docs/install.md), then [docs/migration.md](docs/migration.md) for moving from cron in stages (shadow, then exec, then replace) and [docs/rollback.md](docs/rollback.md) for going back at any stage.

On Linux `tick` is linked at a fixed address (non-PIE): about 256 KiB less private memory per agent, but the executable's own code is not address-randomized (its libraries, stack and heap still are). Build with `TICK_PIE=1` to keep a PIE.

## Commands
```
tick validate [--system|--user] [-q] [file…]   check crontabs; exit 1 on errors
tick next [-n N] [--tz Zone] [--from TIME] <expr | crontab>
tick run                                       run the crontabs as the cron daemon (replace mode)
tick crontab [-u user] [-l|-r [-i]|-e|file|-]   crontab(1): install, list, edit, remove (validated)
tick exec --job NAME -- CMD…                   wrap one command (keep crond, gain retries/logs)
tick shadow                                    observe-only: inventory and missed runs from cron's logs
tick doctor <job|cmd>                          "works in my shell, not in cron"
tick logs [job] [--failed] [--since D]         runs recorded in the local journal
tick status                                    last and next run of every job
tickd [-listen ADDR] [-db PATH] …              the control plane (tickd -h for flags, TICKD_* env)
```
For example:
```
$ tick next "*/15 9-17 * * mon-fri" -n 3
$ tick exec --job nightly-db -- /usr/local/bin/backup.sh
$ tick logs nightly-db --failed
```
The journal lives at `$TICK_JOURNAL`, else under `$XDG_STATE_HOME/tick/` (or `~/.local/state/tick/`); as root always in `/var/lib/tick/` (with the locks), never under `$HOME` or `$TMPDIR`.

`tick` is also the `crontab` command: installed setgid `crontab` as `/usr/bin/crontab` (or `tick-crontab`), it behaves like Debian's crontab(1), honours `/etc/cron.allow` and `/etc/cron.deny`, and refuses to install a crontab Tick's parser rejects (`crontab -e` offers to re-edit). Run that way it does nothing but `crontab`.

Like cron, `tick run` mails a job's output (stdout and stderr interleaved, in order) via `/usr/sbin/sendmail` (`--sendmail PATH` or `$TICK_SENDMAIL`; empty turns mail off; sent in the background so a slow MTA never delays a run; with no sendmail installed the output is discarded and logged once, as cron does) to `MAILTO` (default: the crontab's owner; `MAILTO=""` turns it off). The annotation `mail=failure` mails only failed runs, `mail=never` never. As root it applies cron's checks before running a crontab: spool files must belong to their user (or root, as cronie's crontab writes them) and be private, `/etc/cron.d` files must belong to root and not be group- or world-writable, no hard links, and `cron.d` names other than letters, digits, `-` and `_` (e.g. `job.disabled`) are ignored. Jobs run in their own process group (and their own session when tick has a terminal), as their user from their user's home. Before switching users it refuses expired accounts and passwords past their aging limits, as pam_unix's account check does (from /etc/shadow, no libpam needed). Built with `--features pam` (Linux-PAM, needs libpam0g-dev), each job also gets a full PAM `cron` session like cronie's: access and time rules, limits, loginuid, PAM environment. `expect.file` checks for another user's job run with that user's rights. As root, the tick-uplink helper runs as the `tick-uplink` system user when it exists. Built with `--features selinux` (the RPM default), each job runs in the SELinux context cronie would give it, after cronie's check of the crontab file's label (refused when enforcing, logged when permissive); the RPM runs tick.service in `crond_t` for this via a small policy module.

One user cannot starve the others: each user other than root may have at most 512 runs in progress at once (`--max-jobs-per-user`; later runs are recorded as skipped), a run that cannot get a thread fails alone instead of stopping the daemon, and each user's runs keep at most 64 MiB of output in the journal (`--keep-mb-per-user`; their oldest runs go first, checked as runs are recorded). When two crontabs use the same job name, the system crontab's (then root's) job keeps it and the other is renamed, so a user cannot take over the history, lock or control-plane identity of root's job. `expect.stdout~` patterns are compiled once, with a 256 KiB size limit. `tick logs` and `tick status` print control characters in job names, reasons and output escaped (`\x1b`), so a job cannot drive the terminal of whoever reads them. `tick doctor --job` on another user's job runs that user's login shell in its own session, away from root's terminal, and kills whatever it leaves running. On Linux, when tick may manage its cgroup (the unit's `Delegate=yes`, or a writable `/sys/fs/cgroup` in a container), each run of another user's job starts in a cgroup of its own, so a timeout kills everything the run started, even processes that left its process group with `setsid`; and each user's jobs together have at most 4096 processes (`--max-procs-per-user`, the cgroup's `pids.max`, or `RLIMIT_NPROC` where the pids controller or cgroups are unavailable). tick logs at start which of these applies; `--no-cgroups` turns the cgroups off. Root's jobs run as under cron.

`tick run` picks up crontab edits, and new files in `/etc/cron.d` and the spool directories, as they happen on Linux (inotify); elsewhere, and for `crontab -l`, it checks every `--reload` (1m). SIGHUP reloads at once.

## Reporting to the control plane
`tick run`, `tick exec` and `tick shadow --push` report to `tickd` when a server is set; without one they work locally only.
```
TICK_SERVER=https://tick.example.com TICK_TOKEN_FILE=/etc/tick/token tick run
```
Flags `--server --token --token-file --host --spool` (env `TICK_SERVER TICK_TOKEN TICK_TOKEN_FILE TICK_HOST TICK_SPOOL`). Prefer `--token-file`: a token in `TICK_TOKEN` can be read by every process running as the same uid, and `--token` by everyone (`ps`); for the container image see [docs/install.md](docs/install.md#tick-the-agent). Undelivered reports wait in a spool next to the journal and are sent when tickd is reachable again.

The agent has no HTTP or TLS code: with a server set it starts the `tick-uplink` helper (`$TICK_UPLINK_BIN`, next to `tick`, then as root `/usr/lib/tick/tick-uplink`, otherwise `PATH`) and talks to it over a pipe; the token goes over that pipe, not in arguments or the environment. A helper that dies is started again.

Plain `http://` servers are refused except on localhost, so the token is never sent in the clear. As root the helper is never looked up on `PATH`.

tickd serves a web UI at `/` (paste the admin token once) and sends alerts to webhooks, Slack, email (`-smtp-host -smtp-port -smtp-tls -smtp-username -smtp-from -smtp-to`, password in `TICKD_SMTP_PASSWORD` or `-smtp-password-file`) and PagerDuty Events v2 (`TICKD_PAGERDUTY_ROUTING_KEY` or `-pagerduty-routing-key-file`); `-public-url` puts a link to the job in each alert. Routes: `alert=webhook|slack|email|pagerduty|none`, or named destinations defined only on the server (`-destinations FILE`, TOML: `[email.ops] to = [...]`, `[pagerduty.db-oncall] routing_key_file = ...`, `[webhook.audit]`, `[slack.dba] channel = "#dba"`; secrets by file or env reference only) used as `alert=email:ops,pagerduty:db-oncall,slack:dba` — a host token can never pick its own recipients, and an unknown name falls back to the default route with an audit entry. A literal Slack channel or user (`slack:#chan`, `slack:@user`) is accepted only in the operator's `-alert-default`; in a job's `alert=` it is rejected like an unknown name (define a `[slack.NAME]` instead). `-smtp-ca-file` trusts a private relay's CA. With `-public-url`, webhook payloads carry a `url` field and Slack messages a link.

tickd treats every host token as untrusted:
- **Namespaces.** A host token may only push job IDs and report runs for job IDs that start with `HOST:` (the agent's IDs always do), and cannot replace a run ID another host reported (409). Host names cannot contain `:`, `/`, whitespace or control characters. The admin token is not restricted.
- **Tokens.** `POST /v1/hosts/HOST/token` revokes the host's previous tokens (rotate a leaked token by minting a new one); `?keep_old=true` keeps them for a staged rollout. `DELETE /v1/hosts/HOST/token` revokes every token of the host. Both are admin only and audited.
- **Ping tokens.** `ping=` is a credential: at least 22 characters from `A-Z a-z 0-9 _ -` (make one with `openssl rand -hex 16`), unique across all jobs. A weak or taken token rejects the inventory push (400 / 409) with the reason; weak tokens stored by older versions no longer answer. After 20 unknown tokens a minute, a client address (IPv6: its /64) gets 429 for the rest of the minute (the address is the TCP peer: behind a reverse proxy all clients share one).
- **Logs and audit.** Control characters in job names, IDs and annotations are escaped (`\n`, `\x1b`) in tickd's log and in audit messages.
- **Limits.** `-header-timeout` (10s; also closes idle keep-alive connections), `-request-timeout` (60s, then 408), `-max-connections` (1024; more clients wait), `-max-connections-per-ip` (64 per client address, IPv6 per /64; further connections from it are closed at once, refusals logged once a minute per address; 0 = no limit). The address is the TCP peer and `X-Forwarded-For` is not trusted, so behind a reverse proxy this caps the proxy as a whole: raise it, or set 0 and limit per client at the proxy. Runs: `-max-runs-per-job` (1000, oldest deleted first; 0 = no limit), `-max-runs-per-host` (100000 across all of a host's jobs, i.e. job IDs `{host}:...`; past it the host's oldest runs are deleted down to 99% of the cap, never a job's newest run, other hosts untouched; 0 = no limit), `-run-retention` (2160h = 90 days, swept hourly, each job's newest run is kept; 0 = forever), and `-max-unregistered-jobs` (100): job IDs per host with runs but no inventory entry (`tick exec`, removed jobs); runs for further such IDs are ignored and counted as `ignored` in the response.

Annotation keys: agent `name retries backoff timeout lock catchup mail`, control plane `alert late ping timeout`, assertions `expect.exit expect.file expect.newer expect.minsize expect.stdout~`. Other keys are kept and warned about.

## Development
```
make test        # cargo test --workspace
make lint        # cargo fmt --check + cargo clippy --all-targets -D warnings
make cover       # per-crate line coverage gate (85%, tick-cli/tickd 75%); needs cargo-llvm-cov and jq
make fuzz-short  # the property tests with 20000 cases each (FUZZ_CASES)
make smoke       # release build, then the binaries on testdata/ and a temp journal
```
`make cover` finds Homebrew's llvm; otherwise set `LLVM_COV` and `LLVM_PROFDATA` (or install rustup's `llvm-tools-preview`). The crontab corpus test reads `$TICK_CORPUS` (default `planning/corpus/crontab`) and skips without it. No test binds a fixed port or leaves a server running.

## License
Apache-2.0
