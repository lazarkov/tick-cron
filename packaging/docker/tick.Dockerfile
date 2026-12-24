# syntax=docker/dockerfile:1
# The Tick agent, running one crontab in a container. Build from the repository root:
#   docker build -f packaging/docker/tick.Dockerfile -t tick-local/tick .
#   docker run -d -v "$PWD/crontab:/etc/tick/crontab:ro" -v tick-state:/var/lib/tick tick-local/tick
# Jobs run as the image user (tick, uid 10001); FROM this image to add the tools they call.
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
 && useradd --system --uid 10001 --gid tick --home-dir /var/lib/tick --shell /usr/sbin/nologin tick \
 && install -d -m 0700 -o tick -g tick /var/lib/tick \
 && install -d -m 0755 /etc/tick \
 && printf '%s\n' '# Mount your crontab here: -v "$PWD/crontab:/etc/tick/crontab:ro"' \
      '# No sendmail in this image: MAILTO="" keeps tick from trying to mail job output.' \
      'MAILTO=""' '# tick: name=heartbeat' '*/5 * * * * echo "tick is alive"' >/etc/tick/crontab
COPY --from=build /out/usr/bin/ /usr/bin/
ENV TICK_JOURNAL=/var/lib/tick/journal.db \
    HOME=/var/lib/tick
VOLUME ["/var/lib/tick"]
USER tick
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/bin/tick"]
CMD ["run", "--crontab", "/etc/tick/crontab"]
