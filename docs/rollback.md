# Going back to cron

tick never edits a crontab on its own. At every stage the crontabs (`/etc/crontab`,
`/etc/cron.d/*`, `/var/spool/cron/crontabs/*` or `/var/spool/cron/*`) contain exactly what you
put there, so going back is a matter of which daemon runs and, after stage B, the lines you
changed yourself.

What tick keeps, wherever you stop:

| path | what | safe to delete |
|------|------|----------------|
| `/var/lib/tick/journal.db` (+ `-wal`, `-shm`) | runs recorded by `tick.service` and by jobs with `TICK_JOURNAL` set | yes |
| `/var/lib/tick/shadow.db` (+ `-wal`, `-shm`) | cron's runs and missed runs recorded by `tick-shadow.service` | yes |
| `/var/lib/tick/locks/` | overlap lock files (empty locks, no state) | yes, when tick is stopped |
| `/var/lib/tick/reboot.id` | boot id of the last `@reboot` pass | yes |
| `/var/lib/tick/spool/` | reports not yet delivered to tickd (only with `TICK_SERVER`) | yes (those reports are lost) |
| `~/.local/state/tick/` of each user | journals of `tick exec` / `tick shadow` run as that user without `TICK_JOURNAL` | yes |
| `/etc/default/tick` | settings (conffile) | `apt purge tick` removes it |

`apt purge tick` deletes `/var/lib/tick`; nothing else above is touched by the package. The
`crontab` group and `/var/spool/cron` stay: cron uses them.

## From stage A (shadow)

Cron never stopped running anything. Stop the observer:

```
sudo systemctl disable --now tick-shadow.timer
```

`tick shadow` without `--record` wrote nothing at all. With `--record` the only trace is the
journal it wrote; delete it if you like (`sudo rm /var/lib/tick/shadow.db*` for the timer's)
or `apt purge tick`.

## From stage B (`tick exec` in crontabs)

Cron still runs every job. Undo the lines you wrapped: remove the
`/usr/bin/tick exec --job NAME [flags] --` prefix, keeping everything after the `--`:

```
0 2 * * * /usr/bin/tick exec --job nightly-db --retries 2 --timeout 2h -- /usr/local/bin/backup.sh
0 2 * * * /usr/local/bin/backup.sh
```

Find them all (as root):

```
grep -n 'tick exec' /etc/crontab /etc/cron.d/* /var/spool/cron/crontabs/* 2>/dev/null
```

Edit user crontabs with `crontab -e -u USER` rather than in the spool directly (cron may not
notice a spool file edited in place); edit system files in place. Also remove any `TICK_JOURNAL`,
`TICK_SERVER` or `TICK_TOKEN_FILE` environment lines you added. Lines left as they are keep
working under cron, provided the `tick` binary stays installed: **unwrap before
`apt remove tick`**, or those jobs fail with "tick: not found".

What changes back: retries, timeouts, assertions and the per-run journal stop; overlapping runs
of a job are possible again (the lock was `tick exec`'s).

## From stage C (replace mode)

```
sudo systemctl disable --now tick && sudo systemctl enable --now cron
systemctl status cron
pgrep -a tick || echo "tick stopped"
```

On Alpine (OpenRC):

```
rc-service tick stop && rc-update del tick && rc-update add crond && rc-service crond start
```

What happens:

- **Running jobs.** On stop, tick stops scheduling, gives running jobs 30 s to finish, then
  sends their process groups SIGTERM (SIGKILL 5 s later); systemd kills anything left after
  60 s. To let a long job finish, check first:
  `sudo tick status --journal /var/lib/tick/journal.db` or `systemd-cgls -u tick.service`.
- **Crontabs.** Unchanged; cron reads them as before. `# tick:` annotation comments are just
  comments to cron and can stay. Their effect (retries, timeouts, assertions, locks) ends.
- **`@reboot` jobs.** Not run again by starting cron mid-boot (Debian's cron records the boot
  in `/run/crond.reboot`); they run at the next boot.
- **Missed runs.** Fire times between stopping tick and cron's start (usually seconds) are not
  run by either. Do the switch in a quiet minute.
- **Edits made with `tick-crontab`** are ordinary spool files (`/var/spool/cron/crontabs/USER`,
  owner USER, group crontab, mode 0600, the same layout as Debian's `crontab`), so cron runs
  them. If cron was removed earlier, reinstall it first: `sudo apt install cron` (it reuses
  the existing spool and group).
- **Control plane.** With `TICK_SERVER` set, tickd stops hearing from the host and will alert
  on missed runs; remove the host's jobs there or expect those alerts.

Optionally keep tick as an observer of cron (stage A) or remove it:

```
sudo systemctl enable --now tick-shadow.timer   # back to stage A
sudo apt remove tick                            # or remove; purge also deletes /var/lib/tick
```

If `tick.service` is still running when the package is removed, the removal stops it and warns
that no cron daemon is running; it never starts cron for you.

## tickd

Agents work without it (they spool undelivered reports and go on running jobs). To take it
away:

```
sudo systemctl disable --now tickd
sudo apt purge tickd     # also deletes /var/lib/tickd (stored in /var/lib/private/tickd)
```

then remove `TICK_SERVER`/`TICK_TOKEN_FILE` from `/etc/default/tick` on each agent and
`systemctl restart tick` (and delete `/var/lib/tick/spool/` to drop pending reports).
Container: `docker rm -f tickd` and, to delete the data, `docker volume rm tickd-data`.
