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
cargo install --path crates/tick-cli   # the agent: tick
cargo install --path crates/tickd      # the control plane: tickd
```
or `cargo build --release` and copy `target/release/tick` and `target/release/tickd`. SQLite is bundled; there are no runtime dependencies.

## Commands
```
tick validate [--system|--user] [-q] [file…]   check crontabs; exit 1 on errors
tick next [-n N] [--tz Zone] [--from TIME] <expr | crontab>
tick run                                       run the crontabs as the cron daemon (replace mode)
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
The journal lives at `$TICK_JOURNAL`, else under `$XDG_STATE_HOME/tick/` (or `~/.local/state/tick/`).

## Reporting to the control plane
`tick run`, `tick exec` and `tick shadow --push` report to `tickd` when a server is set; without one they work locally only.
```
TICK_SERVER=https://tick.example.com TICK_TOKEN_FILE=/etc/tick/token tick run
```
Flags `--server --token --token-file --host --spool` (env `TICK_SERVER TICK_TOKEN TICK_TOKEN_FILE TICK_HOST TICK_SPOOL`). Undelivered reports wait in a spool next to the journal and are sent when tickd is reachable again.

Annotation keys: agent `name retries backoff timeout lock catchup`, control plane `alert late ping timeout`, assertions `expect.exit expect.file expect.newer expect.minsize expect.stdout~`. Other keys are kept and warned about.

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
