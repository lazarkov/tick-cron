# Tick

A crontab-compatible cron with the reliability layer cron never had: retries, timeouts, overlap locks, captured output, a local run journal, "works in my shell but not in cron" diagnosis, output assertions, and alerts when a job fails, runs late, or doesn't run.

Keep your crontab. Tick reads it unchanged. Tick-specific settings live in comments, so the same file still works under plain cron:

```
# tick: name=nightly-db retries=3 timeout=2h expect.file=/backups/db-*.sql.gz expect.newer=25h
0 2 * * * /usr/local/bin/backup.sh
```

Status: early bootstrap. See `docs/` for usage as it lands.

## Build
```
go build ./...
go test ./...
```

## License
Apache-2.0
