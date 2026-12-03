# Tick

A crontab-compatible cron with the reliability layer cron never had: retries, timeouts, overlap locks, captured output, a local run journal, "works in my shell but not in cron" diagnosis, output assertions, and alerts when a job fails, runs late, or doesn't run.

Keep your crontab. Tick reads it unchanged. Tick-specific settings live in comments, so the same file still works under plain cron:

```
# tick: name=nightly-db retries=3 timeout=2h expect.file=/backups/db-*.sql.gz expect.newer=25h
0 2 * * * /usr/local/bin/backup.sh
```

Status: early bootstrap. See `docs/` for usage as it lands.

## Reporting to the control plane
`tick run`, `tick exec` and `tick shadow --push` report to `tickd` when a server is set; without one they work locally only.
```
TICK_SERVER=https://tick.example.com TICK_TOKEN_FILE=/etc/tick/token tick run
```
Flags `--server --token --token-file --host --spool` (env `TICK_SERVER TICK_TOKEN TICK_TOKEN_FILE TICK_HOST TICK_SPOOL`). Undelivered reports wait in a spool next to the journal and are sent when tickd is reachable again.

Annotation keys: agent `name retries backoff timeout lock catchup`, control plane `alert late ping timeout`, assertions `expect.exit expect.file expect.newer expect.minsize expect.stdout~`. Other keys are kept and warned about.

## Build
```
go build ./...
make test       # go test ./...
make vet        # gofmt check + go vet
make cover      # -race, per-package coverage gate (85%, cmd/* 75%)
make fuzz-short # each fuzz target for 10s
```

## License
Apache-2.0
