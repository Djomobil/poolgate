# syntax=docker/dockerfile:1

# The Rust of rust-toolchain.toml: raise the two together.
FROM rust:1.99.1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p poolgate \
    && cp target/release/poolgate /poolgate \
    && mkdir /data

# No shell, no package manager, CA certificates included, runs as uid 65532.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /poolgate /usr/local/bin/poolgate
COPY --from=build --chown=65532:65532 /data /data
USER 65532:65532
VOLUME /data
EXPOSE 8080 8081
# Read by `serve`; `backup` and `admin-token` read the data folder, `healthcheck` the admin
# port. An option on the command line wins over its variable. `update` reads
# POOLGATE_IN_CONTAINER and refuses: a container is upgraded by pulling a newer image.
ENV POOLGATE_LISTEN=0.0.0.0:8080 \
    POOLGATE_ADMIN_LISTEN=0.0.0.0:8081 \
    POOLGATE_DATA_DIR=/data \
    POOLGATE_IN_CONTAINER=1
# Asks GET /api/health on 127.0.0.1 and the port of POOLGATE_ADMIN_LISTEN. Exec form: the
# image has no shell. The check does not see `serve --admin-listen`: move the admin port
# with POOLGATE_ADMIN_LISTEN, which both read, or the container turns unhealthy while the
# server runs, and an orchestrator may restart it.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/poolgate", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/poolgate"]
CMD ["serve"]
