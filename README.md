# Tick

A crontab-compatible cron with the reliability layer cron never had: retries, timeouts, overlap locks, captured output, a local run journal, "works in my shell but not in cron" diagnosis, output assertions, and alerts when a job fails, runs late, or doesn't run.

Keep your crontab. Tick reads it unchanged. Tick-specific settings live in comments, so the same file still works under plain cron:

```
# tick: name=nightly-db retries=3 timeout=2h expect.file=/backups/db-*.sql.gz expect.newer=25h
0 2 * * * /usr/local/bin/backup.sh
```

Status: pre-release (0.1). The agent and the control plane are written in Rust (a Cargo workspace in `crates/`); the original Go implementation has been retired. Linux and macOS.

## Install
Needs Rust 1.88 or newer.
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

`tick run` picks up crontab edits, and new files in `/etc/cron.d` and the spool directories, as they happen on Linux (inotify); elsewhere, and for `crontab -l`, it checks every `--reload` (1m). SIGHUP reloads at once.

## Reporting to the control plane
`tick run`, `tick exec` and `tick shadow --push` report to `tickd` when a server is set; without one they work locally only.
```
TICK_SERVER=https://tick.example.com TICK_TOKEN_FILE=/etc/tick/token tick run
```
Flags `--server --token --token-file --host --spool` (env `TICK_SERVER TICK_TOKEN TICK_TOKEN_FILE TICK_HOST TICK_SPOOL`). Undelivered reports wait in a spool next to the journal and are sent when tickd is reachable again.

The agent has no HTTP or TLS code: with a server set it starts the `tick-uplink` helper (`$TICK_UPLINK_BIN`, next to `tick`, then as root `/usr/lib/tick/tick-uplink`, otherwise `PATH`) and talks to it over a pipe; the token goes over that pipe, not in arguments or the environment. A helper that dies is started again.

Plain `http://` servers are refused except on localhost, so the token is never sent in the clear. As root the helper is never looked up on `PATH`.

tickd serves a web UI at `/` (paste the admin token once) and sends alerts to webhooks, Slack, email (`-smtp-host -smtp-port -smtp-tls -smtp-username -smtp-from -smtp-to`, password in `TICKD_SMTP_PASSWORD` or `-smtp-password-file`) and PagerDuty Events v2 (`TICKD_PAGERDUTY_ROUTING_KEY` or `-pagerduty-routing-key-file`); `-public-url` puts a link to the job in each alert. Routes: `alert=webhook|slack|slack:#chan|email|pagerduty|none`, or named destinations defined only on the server (`-destinations FILE`, TOML: `[email.ops] to = [...]`, `[pagerduty.db-oncall] routing_key_file = ...`, `[webhook.audit]`, `[slack.dba]`; secrets by file or env reference only) used as `alert=email:ops,pagerduty:db-oncall` — a host token can never pick its own recipients, and an unknown name falls back to the default route with an audit entry. `-smtp-ca-file` trusts a private relay's CA. With `-public-url`, webhook payloads carry a `url` field and Slack messages a link.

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
