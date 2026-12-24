# syntax=docker/dockerfile:1
# tickd, the Tick control plane. Build from the repository root:
#   docker build -f packaging/docker/tickd.Dockerfile -t tick-local/tickd .
#   docker run -d -p 8080:8080 -v tickd-data:/var/lib/tickd -e TICKD_ADMIN_TOKEN=... tick-local/tickd
ARG RUST_IMAGE=rust:1-bookworm

FROM ${RUST_IMAGE} AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p tickd \
 && install -D -m 0755 target/release/tickd /out/usr/bin/tickd \
 && install -d -m 0700 /out/var/lib/tickd

# distroless/cc: glibc and libgcc_s (Rust's unwinder), CA certificates, no shell, no package
# manager. The nonroot variant runs as uid/gid 65532.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out/usr/bin/tickd /usr/bin/tickd
COPY --from=build --chown=65532:65532 /out/var/lib/tickd /var/lib/tickd
ENV TICKD_LISTEN=:8080 \
    TICKD_DB=/var/lib/tickd/tickd.db
VOLUME ["/var/lib/tickd"]
EXPOSE 8080
USER 65532:65532
# No HEALTHCHECK: the image has no shell or HTTP client. Probe GET /healthz from outside.
ENTRYPOINT ["/usr/bin/tickd"]
