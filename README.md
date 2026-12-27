# tick

tick is a cron daemon written in Rust. It runs standard crontabs (`/etc/crontab`, `/etc/cron.d`, the user spool) with cron's semantics, and adds a run journal, retries, timeouts, overlap locks, output checks and alerting. An optional control plane, `tickd`, collects runs from many hosts.

Per-job settings go in a comment, so a crontab stays valid for cron:

```
# tick: name=nightly-db retries=3 timeout=2h expect.file=/backups/db-*.sql.gz expect.newer=25h
0 2 * * * /usr/local/bin/backup.sh
```

## Performance

Debian's `cron` 3.0pl1 and tick on the same Linux host (arm64, Docker, 4 CPUs each, no network), both running as root.

<p align="center"><img src="docs/img/bench-start.svg" alt="Time until the last job started: 1,000 jobs due at once, cron 2.3 s, tick 0.41 s; 300 long-running jobs, cron 1.27 s, tick 0.14 s" width="760"></p>

Cron forks a copy of itself for every job and keeps it until the job ends. tick supervises each run from a thread of one process and starts root's jobs with `posix_spawn`, so many simultaneous or long-running jobs cost it far less.

<p align="center"><img src="docs/img/bench-memory.svg" alt="Memory: 300 long-running jobs, cron 72.8 MB, tick 10.3 MB; idle with 10 jobs, cron 0.67 MB, tick 1.43 MB" width="760"></p>

<p align="center"><img src="docs/img/bench-cpu.svg" alt="CPU time: 1,000 jobs due at once, cron 2.4 s, tick 1.44 s; heavy job output, cron 0.78 s, tick 0.7 s" width="760"></p>

| | cron | tick |
|---|---|---|
| 1,000 jobs due at once: last job started after | 2.30 s | **0.41 s** |
| 1,000 jobs due at once: CPU used | 2.4 s | **1.44 s** |
| 300 long-running jobs: memory | 72.8 MB | **10.3 MB** |
| 300 long-running jobs: last job started after | 1.27 s | **0.14 s** |
| Crontab edit takes effect after (worst case) | 60 s | **2 ms** |
| Heavy job output: CPU | 781 ms | **695 ms** |
| Idle: wake-ups per minute | 1 | 1 |
| Idle: memory | **0.67 MB** | 1.43 MB |
| 5,000-job crontab: startup | **8–10 ms** | 27–28 ms |

Cron is smaller when idle and starts faster with a very large crontab. tick journals every run in these tests; in the heavy-output test cron discarded the output, since no mail transfer agent was installed. tick applies crontab edits through inotify; cron checks once a minute. The measurements were taken before the most recent security changes, which affect only other users' jobs and catch-up after long downtime.

## Rust

- **Memory-safe.** `unsafe` code is confined to four small, documented places: the fork-to-exec hooks that switch users and join cgroups, one allocator setting, and the optional PAM and SELinux bindings. Most crates forbid `unsafe` at compile time.
- **One process, no runtime.** No garbage collector or interpreter. The release binary is about 5 MB with SQLite built in, and it links only standard system libraries: the C library, `libm` and `libgcc_s`, plus `libpam` when built with PAM support.
- **Tested in depth.** About 580 tests, including property-based tests of the schedule parser, every `/etc/cron.d` file shipped in Debian 12's main archive, simulated clock jumps and daylight-saving transitions, and root-only tests of privilege dropping and cgroups.

## Features

| | cron | tick |
|---|:-:|:-:|
| Crontabs, `/etc/cron.d`, `MAILTO`, `@reboot`, `%` stdin | yes | yes |
| Cron's ownership and permission checks on crontab files; PAM; SELinux contexts as in cronie | yes | yes |
| Journal of every run: exit code, duration, output | – | yes |
| Retries with backoff | – | yes |
| Timeouts that end the whole job (for other users' jobs, including detached processes) | – | yes |
| Overlap locks | – | yes |
| Output checks: exit code, file present and recent, stdout pattern | – | yes |
| Missed runs (downtime, clock jumps) recorded; optional catch-up | – | yes |
| Alerts on failure, lateness and missing runs (with `tickd`) | – | yes |
| Environment diagnosis for jobs that work in a shell but not under cron (`tick doctor`) | – | yes |
| Crontab validation on demand, with fire times in words | – | yes |
| Per-user limits on runs, processes and stored output | – | yes |
| Runs from all hosts in one place (`tickd`, web UI) | – | yes |
| Jobs, runs and alerts from the terminal (`tickd jobs`, `tickd runs`) | – | yes |
| Read-only access for AI assistants over MCP (`tickd mcp`) | – | yes |

A failed job and its retries, as the journal records them:

```
$ tick logs --failed
2026-12-25 02:09:47  nightly-db               failed     exit 2         7ms
    exit status 2: pg_dump: connection refused (attempt 1 of 3, retrying in 1s)
2026-12-25 02:09:48  nightly-db               failed     exit 2         6ms attempt 2
    exit status 2: pg_dump: connection refused (attempt 2 of 3, retrying in 2s)
2026-12-25 02:09:50  nightly-db               failed     exit 2         8ms attempt 3
    exit status 2: pg_dump: connection refused (attempt 3 of 3)

$ tick status
JOB                SCHEDULE    LAST RUN               NEXT RUN               LAST FAILURE
certbot-renew      0 3 * * *   12-25 02:09 succeeded  2026-12-25 03:00:00    -
nightly-db         0 2 * * *   12-25 02:09 failed     2026-12-26 02:00:00    0s ago: exit status 2: pg_dump: connection refused (attempt 3 of 3)
```

## Control plane

`tickd` is optional. Each host reports its jobs and runs to it over HTTPS, and it raises the alerts: on a failed run, a missed run, a late start or a run that takes too long, to Slack, email, PagerDuty or a webhook. The same data is available three ways.

**Web UI.** Every host's jobs on one page, each job's run history with its output, alerts and an audit log of schedule changes. [Try it](https://lazarkov.github.io/tick-cron/demo/) with sample data from three hosts (a recording; no server behind it).

**Terminal.** `tickd jobs`, `runs`, `alerts` and `audit` query a running tickd from any machine, and `--json` gives the raw data for scripts:

```
$ tickd jobs --host db-1
HOST  JOB             SCHEDULE     LAST RUN           NEXT    OPEN ALERTS
db-1  nightly-db      0 2 * * *    11h ago failed     in 12h  failed
db-1  replica-lag     */2 * * * *  30s ago succeeded  in 1m   -
db-1  vacuum-analyze  30 4 * * *   9h ago succeeded   in 14h  -

1 of 3 jobs need attention (tickd jobs --problems)

$ tickd runs nightly-db --limit 4 --output
nightly-db on db-1  (0 2 * * *  /usr/local/bin/backup.sh)

STARTED (UTC)        STATUS              EXIT  DURATION  DETAIL
2026-12-26 02:03:09  failed (attempt 3)  2     3.0s      exit status 2
2026-12-26 02:01:03  failed (attempt 2)  2     3.0s      exit status 2
2026-12-26 02:00:00  failed              2     3.0s      exit status 2
2026-12-25 02:00:00  succeeded           0     23m11s

2026-12-26 02:03:09 stderr:
  pg_dump: error: connection to server at "10.0.2.15", port 5432 failed: Connection refused
...
```

**AI assistants.** `tickd mcp` is a [Model Context Protocol](https://modelcontextprotocol.io) server, so Claude Code, Claude Desktop, Cursor and other MCP clients can answer questions such as "which cron jobs failed last night, and why?" or "what changed in db-1's crontab this week?" from tickd's data. Its tools (`list_jobs`, `get_job`, `list_runs`, `list_alerts`, `get_audit_log`) only read. In Claude Code:

```
claude mcp add tickd --env TICKD_URL=https://tickd.example.com \
  --env TICKD_TOKEN_FILE=$HOME/.config/tickd/read.token -- tickd mcp
```

Other clients take the same command in their MCP settings: `"command": "tickd", "args": ["mcp"]` with those two variables in `"env"`.

The terminal client and `tickd mcp` need only the read-only token (`tickd -read-token`, or `TICKD_READ_TOKEN`): it opens the queries and nothing else, so it cannot report runs, change jobs or manage tokens. They are new since 0.1.0; until the next release, build `tickd` from source (see [Install](#install)).

## Security

A cron daemon runs as root and executes code written by every user on the host. tick treats those users, their jobs' output, and every host reporting to `tickd` as untrusted:

- **Crontabs and privileges.** Crontab files get cron's ownership and permission checks. Each job switches to its user before it starts, with PAM and SELinux support as in cronie.
- **Isolation between users.** Each user has limits on running jobs, processes and stored output. On Linux, each run of another user's job gets its own cgroup, so a timeout ends everything that run started.
- **Network.** Reports are sent over HTTPS by a separate, unprivileged helper process. `tickd` confines each host's token to that host's own jobs.
- **Releases.** Packages and repositories are signed.

Five AI agents reviewed the code adversarially, each attacking one area, and every finding was fixed. This was not a third-party audit. The details, including the known limits, are in [docs/reference.md](docs/reference.md).

Report vulnerabilities privately through this repository's Security tab, not in a public issue.

## Install

Version 0.1.0. Linux (glibc 2.34+: Debian 12, Ubuntu 22.04, RHEL 9 and later) on x86_64 and arm64, and macOS. From the next release also Alpine (signed apk repository, OpenRC service) and a static build for any other Linux.

```
curl -fsSL https://lazarkov.github.io/tick-cron/install.sh | sh
```

The installer adds tick's signed apt or dnf repository (Debian, Ubuntu, RHEL, Rocky, Alma, Fedora), so later versions arrive with `apt upgrade` or `dnf upgrade`. Elsewhere it installs the binaries in `/usr/local/bin`. It starts nothing and changes nothing about cron: see [Replacing cron](#replacing-cron). Add `--with-tickd` for the control plane, or `--dry-run` to see what it would do.

Or add the repository by hand:

```
# Debian 12+, Ubuntu 22.04+
sudo curl -fsSLo /usr/share/keyrings/tick-archive-keyring.gpg https://lazarkov.github.io/tick-cron/tick-archive-keyring.gpg
echo "deb [signed-by=/usr/share/keyrings/tick-archive-keyring.gpg] https://lazarkov.github.io/tick-cron/apt stable main" \
  | sudo tee /etc/apt/sources.list.d/tick.list
sudo apt update && sudo apt install tick

# RHEL, Rocky, Alma 9+, Fedora
sudo curl -fsSLo /etc/yum.repos.d/tick.repo https://lazarkov.github.io/tick-cron/rpm/tick.repo
sudo dnf install tick
```

Packages are signed with the key `6F2B B917 E6D3 849D 752C  407D BEFA 7719 CC6D C7D8` ([tick.asc](https://lazarkov.github.io/tick-cron/tick.asc)). The `.deb`, `.rpm` and tarball files, with signed checksums, are also on the [releases page](https://github.com/lazarkov/tick-cron/releases/latest).

From source, with Rust 1.89 or newer:

```
cargo install --locked --path crates/tick-cli     # tick: the agent and cron daemon
cargo install --locked --path crates/tick-uplink  # tick-uplink: reports to the control plane (only with --server)
cargo install --locked --path crates/tickd        # tickd: the control plane (optional)
```

Packages can also be built with Docker alone: `scripts/build-deb.sh`, `scripts/build-rpm.sh`, or `scripts/build-musl.sh` and `scripts/build-apk.sh` for Alpine. See [docs/install.md](docs/install.md).

## Replacing cron

tick reads the same files cron reads, in place, so the crontabs themselves do not change. Moving over is a few commands on each host, and every step can be undone with one command ([docs/rollback.md](docs/rollback.md)). Install tick first (above): its services are installed disabled, and cron keeps running untouched until step 4.

**1. Check that tick reads your crontabs.** Nothing runs and nothing changes:

```
sudo tick validate /etc/crontab /etc/cron.d/* /var/spool/cron/crontabs/*   # RHEL: /var/spool/cron/*
sudo tick next /etc/crontab                                                # next fire times of each entry
```

Fix every error. A file that does not parse would not run under tick.

**2. Optionally, watch cron for a few days.** Shadow mode reads cron's own log lines and records what ran and what was missed. It executes nothing:

```
sudo tick shadow --since 7d                       # one report from the logs cron already wrote
sudo systemctl enable --now tick-shadow.timer     # or keep a history, recorded hourly
sudo tick logs --journal /var/lib/tick/shadow.db --since 7d
```

**3. Optionally, try tick on single jobs first.** Put `tick exec` in front of a command. Cron still schedules the job; that job gains retries, a timeout, an overlap lock and a journal entry per run:

```
0 2 * * * /usr/bin/tick exec --job nightly-db --retries 2 --timeout 2h -- /usr/local/bin/backup.sh
```

Write the full path, because cron's `PATH` is only `/usr/bin:/bin`. A `%` still has to be escaped as `\%`, as under cron.

**4. Switch the daemon.** Pick a minute when no long job is running or about to start:

```
sudo systemctl disable --now tick-shadow.timer
sudo sh -c 'cat /proc/sys/kernel/random/boot_id > /var/lib/tick/reboot.id'   # cron already ran this boot's @reboot jobs
sudo systemctl disable --now cron && sudo systemctl enable --now tick        # RHEL, Fedora: crond
```

Jobs cron had already started run to completion. `tick.service` conflicts with `cron`, `crond` and `cronie`, so the two daemons never run together; `disable` keeps cron from returning at the next boot.

**5. Verify.**

```
systemctl status tick
journalctl -u tick -f                          # tick's own log: loads, reloads, warnings
sudo tick status                               # last and next run of every job
sudo tick logs --failed --output               # failed runs, with their output
```

Leave it through one full cycle of the schedules that matter: a day for hourly and daily jobs, a week for weekly ones.

**One default differs from cron:** a run that would start while the previous run of the same job is still going is skipped. Add `lock=false` to the job's `# tick:` comment to allow overlapping runs, as cron does. Fire times missed while the daemon was down are not run later, as under cron, but tick records them, and `catchup=true` runs a job once after downtime.

Mail works as before: output goes to `MAILTO` through `/usr/sbin/sendmail` when an MTA is installed.

**Going back:** `sudo systemctl disable --now tick && sudo systemctl enable --now cron` (RHEL: `crond`). tick never modifies the crontabs. Any `# tick:` comments you added are ignored by cron, and `tick exec` lines from step 3 keep working under cron.

Per-job settings can then move into those comments (`retries timeout lock catchup mail`, `expect.*` checks, `alert late ping` for `tickd`). Reporting to a control plane is two lines in `/etc/default/tick`. The full guide, with RHEL details and the control plane, is [docs/migration.md](docs/migration.md).

## Commands

```
tick validate [file…]               check crontabs before cron (or tick) runs them
tick next "*/15 9-17 * * mon-fri"   when a schedule fires, in plain words
tick run                            the cron daemon (replace mode)
tick crontab [-l|-e|-r|file]        crontab(1), validated with tick's parser
tick exec --job NAME -- CMD…        wrap one command: keep cron, gain retries and history
tick shadow                         observe-only: inventory and missed runs from cron's logs
tick doctor <job|cmd>               why it works in your shell but not in cron
tick logs [job] [--failed]          runs recorded in the journal
tick status                         last and next run of every job
tickd                               the control plane: web UI, alerts, every host's runs
tickd jobs | runs JOB | alerts | audit   query a running tickd from the terminal
tickd mcp                           the same queries for AI assistants (MCP, stdio)
```

```
$ tick next "*/15 9-17 * * mon-fri" -n 3
*/15 9-17 * * mon-fri: every 15 minutes, during 9 through 17 on Monday through Friday
2026-12-25 09:00:00 +01:00 CET Fri
2026-12-25 09:15:00 +01:00 CET Fri
2026-12-25 09:30:00 +01:00 CET Fri

$ tick validate crontab
crontab:3: error: invalid schedule: hour field "25": value 25 out of range 0-23
crontab: user crontab, 2 entries, 1 error, 0 warnings
```

Per-job settings go in a `# tick:` comment above the line: `name retries backoff timeout lock catchup mail`, plus `alert late ping` for the control plane and `expect.exit expect.file expect.newer expect.minsize expect.stdout~` for output checks. Everything else, including the cron compatibility details, the multi-user safeguards and the control plane, is in [docs/reference.md](docs/reference.md).

## Development

```
make test        # cargo test --workspace
make lint        # cargo fmt --check + cargo clippy --all-targets -D warnings
make cover       # per-crate line coverage gate (85%, tick-cli/tickd 75%); needs cargo-llvm-cov and jq
make fuzz-short  # the property tests with 20000 cases each (FUZZ_CASES)
make smoke       # release build, then the binaries on testdata/ and a temp journal
```

`make cover` finds Homebrew's llvm; otherwise set `LLVM_COV` and `LLVM_PROFDATA` (or install rustup's `llvm-tools-preview`). The crontab corpus test reads `$TICK_CORPUS` and skips without it. No test binds a fixed port or leaves a server running.

On Linux, `tick` is linked at a fixed address (non-PIE). That saves about 256 KiB of private memory per agent, but the executable's own code is not address-randomized; its libraries, stack and heap still are. Build with `TICK_PIE=1` to keep a PIE.

## License

Apache-2.0
