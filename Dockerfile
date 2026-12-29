# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS builder
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked -p kurt-api

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --home-dir /app kurt

WORKDIR /app
RUN mkdir -p /app/data/knowledge && chown -R kurt:kurt /app

COPY --from=builder /app/target/release/kurt-api /usr/local/bin/kurt-api

USER kurt
EXPOSE 3115

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -sf http://127.0.0.1:3115/api/agent/health || exit 1

ENTRYPOINT ["/usr/local/bin/kurt-api"]
