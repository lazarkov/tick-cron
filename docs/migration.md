# Moving from cron to tick

Three stages, each one reversible on its own (see [rollback.md](rollback.md)). Stay at any
stage as long as you like; many hosts never need more than the first two.

| stage | what runs your jobs | what tick changes | risk |
|-------|---------------------|-------------------|------|
| A. shadow  | cron            | nothing (optionally writes its own journal)        | none |
| B. exec    | cron, through `tick exec` for the jobs you pick | the crontab lines you edit | those jobs only |
| C. replace | `tick run` (`tick.service`), cron stopped | which daemon runs the crontabs | the whole host |

Install first ([install.md](install.md)). The commands below assume the Debian package
(`/usr/bin/tick`, journal `/var/lib/tick/journal.db`); from source, use your own paths.
Commands that read every crontab need root.

## A. Shadow: inventory and missed runs, zero risk

`tick shadow` reads the crontabs and cron's own log lines (`CRON[pid]: (user) CMD (...)`) and
matches them up. It executes nothing and changes nothing.

```
sudo tick shadow                 # last 24 hours
sudo tick shadow --since 7d      # as far back as the logs go
```

As root it reads `/etc/crontab`, `/etc/cron.d/*` and every user crontab in
`/var/spool/cron/crontabs` (Debian) or `/var/spool/cron` (RHEL). Logs come from the systemd
journal when journald runs, else from `/var/log/syslog`, `/var/log/cron` and similar files.
Narrow or redirect either side:

```
sudo tick shadow --crontab /var/spool/cron/crontabs/alice --system /etc/cron.d/backup
sudo tick shadow --log /var/log/cron.log --log /var/log/cron.log.1 --since 48h
journalctl -t CRON --since -2d -o short-iso | tick shadow --log - --crontab mytab
```

Any local user can write a line that looks like cron's (`logger -t CRON '(root) CMD (backup)'`),
and a forged run hides a missed one. From the journal, `tick shadow` counts only entries that
journald itself attributes to cron: sent by root (`_UID=0`) from a `cron`/`crond` process
(`_COMM`) or from `cron.service`/`crond.service` (`_SYSTEMD_UNIT`); it says how many others it
ignored. Lines in a log file (`--log FILE`, `--log -`, or the files it falls back to without
journald) carry no such proof, so use them only when journald is not there, or when nobody
untrusted can log on the host. The `journalctl | tick shadow --log -` pipe above has the same
weakness; add `_UID=0` to that `journalctl` command to keep it out. A journal that keeps entries
only since boot (no `/var/log/journal`) may hold less history than `/var/log/syslog`: give
`--log /var/log/syslog` for a longer look back, knowing it can be forged.

The report lists every job with its schedule, the runs seen, and the fire times with no `CRON`
line within `--grace` (2m): **missed** runs (cron was down, the job lives in a file cron does
not read, or the log was rotated away). Fire times in the last `--grace` are not judged yet.

While you are here, check the crontabs and the classic "works in my shell" problems:

```
sudo tick validate /etc/crontab /etc/cron.d/* /var/spool/cron/crontabs/*   # exit 1 on errors
sudo tick next /etc/crontab                       # next fire times of every entry
tick doctor 'python3 /opt/report.py'              # cron-like env vs your login shell (runs it twice)
tick doctor --static 'python3 /opt/report.py'     # same analysis without running it
```

`tick validate` reads `/etc/crontab` and `/etc/cron.d/*` in system format (user column)
automatically; spool files are user crontabs.

### Keep a history

`--record` writes the observed runs and the missed ones into tick's journal; it is idempotent,
so overlapping passes are fine. The package's timer does this hourly:

```
sudo systemctl enable --now tick-shadow.timer   # tick shadow --record --since 2h, hourly
sudo tick logs --journal /var/lib/tick/shadow.db --since 7d
sudo tick status --journal /var/lib/tick/shadow.db
```

The timer writes its own journal, `/var/lib/tick/shadow.db`, not the `journal.db` that
`tick.service` uses later: `tick run` reads its journal's history to notice its own downtime,
and cron's runs must not be taken for it. Keep the two apart when you run `tick shadow
--record` by hand, too (`--journal /var/lib/tick/shadow.db`).

Observed runs have status `observed` (cron's logs carry no exit code); missed fire times are
recorded as `skipped` with the reason `missed: no CRON line in the log ...`.
`tick logs --json` gives one JSON object per run for scripting.

To see the inventory and missed runs in a control plane, add `--push` with a server
(`TICK_SERVER`/`TICK_TOKEN_FILE` in `/etc/default/tick`, or `--server`/`--token-file`).

Cron's `CMD` lines must reach a log: Debian's cron logs them through syslog by default
(journald on a stock bookworm, `/var/log/syslog` with rsyslog). If `tick shadow` sees no runs
at all, check `journalctl -t CRON _UID=0` first.

## B. Wrap chosen jobs with `tick exec`, cron keeps scheduling

Pick the jobs that matter (backups, reports, anything that failed silently before). Keep the
schedule; put `tick exec` in front of the command:

```
# before
0 2 * * * /usr/local/bin/backup.sh
# after
0 2 * * * /usr/bin/tick exec --job nightly-db --retries 2 --timeout 2h --expect file=/backups/db-*.sql.gz --expect newer=25h -- /usr/local/bin/backup.sh
```

Edit with `crontab -e` (or `tick-crontab -e`) or the file in `/etc/cron.d`. Cron still decides
when the job runs; `tick exec` adds, for this job only:

- `--retries N`, `--backoff 10s` (doubles each retry), `--timeout D` (kills the process
  group; exit 124);
- an overlap lock, on by default: a run that starts while the previous one is still going is
  skipped (exit 0). `--lock=false` keeps cron's behaviour of overlapping runs;
- output assertions, `--expect` (repeatable): `exit=`, `file=`, `newer=`, `minsize=`,
  `stdout~=`;
- a journal entry per run with the tail of stdout/stderr (`--max-output`, 64 KiB);
- `--cron-env` to run in a fresh cron-like environment, `--shell` (default `/bin/sh`).

The job's own output is still passed through (unless `--quiet`), so cron's `MAILTO` mail works
as before; the exit status is the job's.

Things to get right:

- **Absolute path.** Cron's `PATH` is `/usr/bin:/bin`: the package installs `/usr/bin/tick`;
  a source install in `/usr/local/bin` must be written out in full.
- **`%` is still cron's.** Cron turns an unescaped `%` into a newline before `tick exec` sees
  the line; escape it as `\%` exactly as you would without tick.
- **The journal follows the user.** Each crontab owner gets `~/.local/state/tick/journal.db`
  (cron sets `HOME`). To keep root's jobs in the same journal as the services, add an
  environment line to root's crontab or to the `/etc/cron.d` file:
  `TICK_JOURNAL=/var/lib/tick/journal.db`.
- **Reporting** is per job too: `TICK_SERVER=...` and `TICK_TOKEN_FILE=...` environment lines
  in the crontab, or `--server`/`--token-file`. Undelivered reports are spooled and sent later.

Check results with `tick logs nightly-db`, `tick logs --failed`, `tick logs nightly-db
--output` (as the job's user, or with `--journal`).

## C. Replace mode: `tick run` instead of cron

`tick run` reads the same crontabs cron does, in place, and keeps watching them (inotify;
`SIGHUP` or `systemctl reload tick` re-reads at once). Nothing in the crontabs has to change.

### 1. Validate every crontab

```
sudo tick validate /etc/crontab /etc/cron.d/* /var/spool/cron/crontabs/*
```

Fix every error; read the warnings. A file that does not parse would not run under tick.

### 2. Move per-job settings into annotations (optional)

The `tick exec` flags from stage B have annotation equivalents that `tick run` reads from a
comment directly above the entry (cron ignores the comment):

```
# tick: name=nightly-db retries=2 timeout=2h expect.file=/backups/db-*.sql.gz expect.newer=25h
0 2 * * * /usr/local/bin/backup.sh
```

Agent keys: `name retries backoff timeout lock catchup mail`; assertions `expect.exit
expect.file expect.newer expect.minsize expect.stdout~`; control plane `alert late ping
timeout`. Lines that still say `tick exec` keep working under `tick run` (the job just gets
journaled twice).

Two defaults differ from cron, for every job: overlapping runs are skipped (`lock=false` to
allow them), and fire times missed while the daemon was down are not run later unless the job
has `catchup=true` (cron does not catch up either).

### 3. Preview

```
sudo tick next /etc/crontab
sudo tick status --journal /var/lib/tick/journal.db    # every job tick will run, and when
```

### 4. Switch

Pick a quiet minute (no long job running, none due in the next minute or two):

```
sudo systemctl disable --now tick-shadow.timer          # shadow reads cron's logs; cron is going away
# cron already ran this boot's @reboot jobs; tell tick so it does not run them again now:
sudo sh -c 'cat /proc/sys/kernel/random/boot_id > /var/lib/tick/reboot.id'
sudo systemctl disable --now cron && sudo systemctl enable --now tick
```

On Alpine (OpenRC), the same switch:

```
sh -c 'cat /proc/sys/kernel/random/boot_id > /var/lib/tick/reboot.id'
rc-service crond stop && rc-update del crond
rc-update add tick && rc-service tick start
```

(`cron` is `crond` on RHEL and Fedora, `cronie` on Arch.) Jobs cron had already started keep
running to completion: Debian's `cron.service` stops only the daemon. `tick.service` has
`Conflicts=cron.service crond.service cronie.service`, so starting it stops a running cron,
but only `disable` keeps cron from coming back at the next boot.

### 5. Verify

```
systemctl status tick
journalctl -u tick -f                                     # tick's own log: loads, reloads, warnings
sudo tick status --journal /var/lib/tick/journal.db       # last and next run of every job
sudo tick logs --journal /var/lib/tick/journal.db --since 1h
sudo tick logs --journal /var/lib/tick/journal.db --failed --output
pgrep -a cron || echo "no cron daemon"                    # tick also warns in its log if one runs
```

On Alpine: `rc-service tick status`, and tick's log is in syslog (`grep tick /var/log/messages`).

Let it run through every schedule you care about (a day covers hourly and daily jobs, a week
the weekly ones), then compare with the stage A inventory.

Job output is captured in the journal and, as with cron, mailed to `MAILTO` through
`/usr/sbin/sendmail` when one is installed (annotation `mail=output|failure|never`).

### 6. Optional: report to tickd

In `/etc/default/tick`:

```
TICK_SERVER=https://tick.example.com
TICK_TOKEN_FILE=/etc/tick/token
```

then `systemctl restart tick`. Mint the token on the control plane with the admin token:
`curl -fsS -X POST -H "Authorization: Bearer $TICKD_ADMIN_TOKEN"
https://tick.example.com/v1/hosts/$(hostname)/token`; store the `token` field in
`/etc/tick/token` (root, 0600). Minting again revokes the host's previous token (add
`?keep_old=true` to keep it during a staged rollout); `curl -X DELETE` on the same URL revokes
all of the host's tokens. Heartbeat jobs (`ping=TOKEN`) need a token of at least 22
characters from `A-Z a-z 0-9 _ -`, e.g. `openssl rand -hex 16`, and each job its own.

Rollback at any point: [rollback.md](rollback.md).
