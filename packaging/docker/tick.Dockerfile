# syntax=docker/dockerfile:1
# The Tick agent, running one crontab in a container. Build from the repository root:
#   docker build -f packaging/docker/tick.Dockerfile -t tick-local/tick .
#   docker run -d -v "$PWD/crontab:/etc/tick/crontab:ro" -v tick-state:/var/lib/tick tick-local/tick
# tick runs as root and keeps its state (/var/lib/tick, 0700) and token (/etc/tick/secret, 0700)
# to itself; the crontab's jobs run as the user tick (uid 10001), the tick-uplink helper as
# tick-uplink (uid 10002). See tick-entrypoint.sh. FROM this image to add the tools jobs call.
ARG RUST_IMAGE=rust:1-bookworm

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p tick-cli -p tick-uplink \
 && install -D -m 0755 target/release/tick /out/usr/bin/tick \
 && install -D -m 0755 target/release/tick-uplink /out/usr/bin/tick-uplink

FROM debian:bookworm-slim
# tini as PID 1 reaps job processes that daemonize or outlive their parent shell, and passes
# SIGTERM on to tick (which then drains running jobs for up to 30 s: docker stop -t 45).
RUN apt-get update \
 && apt-get install -y --no-install-recommends tini ca-certificates tzdata \
 && apt-get clean && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 tick \
 && useradd --system --uid 10001 --gid tick --home-dir /home/tick --create-home --shell /bin/sh tick \
 && chmod 0700 /home/tick \
 && groupadd --system --gid 10002 tick-uplink \
 && useradd --system --uid 10002 --gid tick-uplink --home-dir /nonexistent --no-create-home \
      --shell /usr/sbin/nologin tick-uplink \
 && install -d -m 0700 -o root -g root /var/lib/tick /etc/tick/secret /var/spool/cron/crontabs \
 && install -d -m 0755 /etc/tick \
 && if [ -d /etc/cron.d ]; then find /etc/cron.d -mindepth 1 -delete; fi \
 && printf '%s\n' '# Mount your crontab here: -v "$PWD/crontab:/etc/tick/crontab:ro". Its jobs run as' \
      '# the user tick (uid 10001). No sendmail in this image: MAILTO="" keeps tick from' \
      '# trying to mail job output.' \
      'MAILTO=""' '# tick: name=heartbeat' '*/5 * * * * echo "tick is alive"' >/etc/tick/crontab
# As root, tick run also runs /etc/crontab and /etc/cron.d as cron would (Debian's e2scrub_all
# was removed above): a package a derived image installs may add jobs there that run as root.
COPY --from=build /out/usr/bin/ /usr/bin/
COPY --chmod=0755 packaging/docker/tick-entrypoint.sh /usr/lib/tick/tick-entrypoint
ENV TICK_JOURNAL=/var/lib/tick/journal.db
VOLUME ["/var/lib/tick"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/lib/tick/tick-entrypoint"]
CMD ["run"]
