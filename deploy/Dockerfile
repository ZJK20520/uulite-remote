# Multi-stage Dockerfile for UU Lite v3 pure-Rust signaling & coordination server (`uu-relay-server`).
# Build from repository root:
#   docker build -f deploy/Dockerfile -t uulite-relay-server .

FROM rust:1.85-slim-bookworm AS builder
WORKDIR /src

# Copy workspace manifests & sources
COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates

# Build only the lightweight Linux server crate (skipping Windows desktop crates)
RUN cargo build --release -p uu-relay-server \
    && strip target/release/uu-relay-server

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -s /usr/sbin/nologin uulite

COPY --from=builder /src/target/release/uu-relay-server /usr/local/bin/uu-relay-server

USER uulite
EXPOSE 8090

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8090/health || exit 1

ENTRYPOINT ["/usr/local/bin/uu-relay-server"]
