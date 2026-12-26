# Tick reference

Commands, cron compatibility, multi-user safety and the control plane in detail. For a tour, see the [README](../README.md); for installing and moving from cron, [install.md](install.md) and [migration.md](migration.md).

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

### Querying tickd: terminal and AI assistants

`tickd jobs [--host H] [--problems]`, `tickd runs JOB [--limit N] [--failed] [--output]`, `tickd alerts [--all] [--job JOB]` and `tickd audit [--host H] [--limit N]` print tables from a running tickd; `--json` prints its JSON instead. `JOB` is a job ID or a name (with `--host` when the name is on several hosts). `tickd mcp` serves the same queries to an AI assistant as a Model Context Protocol server on stdin/stdout (protocol versions 2024-11-05 to 2025-11-25), with the read-only tools `list_jobs`, `get_job`, `list_runs`, `list_alerts` and `get_audit_log`; a run's stdout and stderr are cut to their last 4000 bytes.

Server: `--server URL` or `TICKD_URL` (default `http://127.0.0.1:8080`, a tickd on the same machine). Token: `--token-file FILE` or `TICKD_TOKEN_FILE`, else `TICKD_TOKEN`, `TICKD_READ_TOKEN`, `TICKD_ADMIN_TOKEN`. Plain `http://` is refused except to the same machine. Give these clients the read token (`-read-token`, `TICKD_READ_TOKEN`): it opens the GET queries (`/v1/jobs`, `/v1/jobs/{id}/runs`, `/v1/jobs/{id}/routes`, `/v1/alerts`, `/v1/audit`, `/v1/destinations`) and the web UI, answers 403 to everything else, and must differ from the admin token.

Annotation keys: agent `name retries backoff timeout lock catchup mail`, control plane `alert late ping timeout`, assertions `expect.exit expect.file expect.newer expect.minsize expect.stdout~`. Other keys are kept and warned about.

## Security in detail

A cron daemon runs as root and executes code written by every user on the host. Tick is built on the assumption that any of those users, any job's output, and any host reporting to `tickd` may be hostile. Before release, five AI agents each attacked one area: the job runner, the crontab parsers (with fuzzing), `tickd`, the packaging, and the CLI and its commands. Every finding was fixed with a test, apart from the limits listed below. This was not a third-party audit.

**Crontabs and privileges**
- Crontab files get cron's trust checks: spool files must belong to their user and be private, `/etc/cron.d` files must belong to root and not be writable by others, and hard links are refused. User crontabs over 1 MiB are not loaded.
- `crontab` honours `/etc/cron.allow` and `/etc/cron.deny`, refuses crontabs that do not parse, and writes through unnamed temporary files.
- Each job switches to its user between fork and exec: supplementary groups, then group, then user, then the user's home directory, entered with the user's rights.
- Expired accounts and passwords past their aging limits are refused, as pam_unix does. Builds with PAM open a full `cron` session; builds with SELinux use the contexts cronie would.

**Isolation between users** (each limit has a flag)
- At most 512 runs in progress per user (`--max-jobs-per-user`) and 4096 processes per user (`--max-procs-per-user`: the cgroup's `pids.max`, or `RLIMIT_NPROC`).
- On Linux, each run of another user's job gets its own cgroup, so a timeout kills everything that run started, including processes that left its process group.
- At most 64 MiB of stored output per user in the journal (`--keep-mb-per-user`).
- Parsing and scheduling are bounded: environment lines are shared between jobs and capped, output patterns are length-limited and compiled with size limits on the job's own thread, and missed-run counting after downtime is capped. A crontab cannot stall the scheduler for other users.
- A run that cannot start fails on its own, and the daemon keeps running.
- When two crontabs use the same job name, the system's or root's job keeps it.

**Output and terminals**
- Control characters in job names, reasons and output are escaped in `tick logs`, `tick status` and `tickd`'s logs, so a job cannot drive the terminal of whoever reads them.
- `tick doctor` runs another user's login shell in a session of its own, away from root's terminal, and kills whatever it leaves behind.
- The journal lives in `/var/lib/tick`, mode 0700, because job output can be sensitive.

**Network and control plane**
- The agent contains no HTTP or TLS code. Reporting goes through a separate helper, `tick-uplink`, which runs as its own system user and receives the token over a pipe, not in arguments or the environment.
- Plain `http://` is refused except to the local machine, and redirects are not followed.
- `tickd` confines every host token to that host's job namespace, revokes old tokens when a new one is minted, requires strong and unique heartbeat tokens with a per-address rate limit, and lets a job choose only among alert destinations defined on the server, never its own address or channel.
- It has header and request timeouts, global and per-address connection caps, and caps on stored runs per job and per host.

**Releases**
- Packages, repository metadata and release checksums are signed. The install script carries the signing key's checksum and refuses any other key.
- Dependencies had no known advisories at the last `cargo audit`. GitHub secret scanning and push protection are enabled on this repository.

**Known limits**
- Root's jobs are not put in cgroups, as under cron: root can leave any cgroup anyway.
- Containment needs cgroup v2 that tick may manage: `Delegate=yes` in the shipped unit, or a writable `/sys/fs/cgroup` in a container. Without it, timeouts end the job's process group only, as under cron, and the process cap falls back to `RLIMIT_NPROC`. Tick says at start which applies.
- Behind a reverse proxy, `tickd` sees every client as the proxy's address, so the per-address limits apply to the proxy as a whole.
- `tick shadow` trusts only journal entries that journald attributes to cron. Plain log files carry no such proof and can be forged by local users.
