# Paperflow — Telegram bot (Rust): long-polls the Telegram Bot API (no
# inbound ports) and forwards article URLs to the backend over HTTP only
# (PAPERFLOW_API_URL). Multi-stage build mirroring docker/backend/Dockerfile.
FROM rust:1-slim-bookworm AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Every workspace member's manifest must exist for resolution even though
# only the bot is built.
COPY Cargo.toml Cargo.lock ./
COPY crates/core/Cargo.toml crates/core/
COPY crates/api/Cargo.toml crates/api/
COPY crates/bot/Cargo.toml crates/bot/
RUN mkdir -p crates/core/src crates/api/src crates/bot/src \
    && touch crates/core/src/lib.rs crates/api/src/lib.rs crates/bot/src/lib.rs \
    && touch crates/api/src/main.rs crates/bot/src/main.rs
RUN cargo fetch --locked

COPY crates/ crates/
RUN cargo build --release --locked -p paperflow-bot

FROM debian:bookworm-slim

# ca-certificates + libssl3: TLS roots and the OpenSSL runtime for reqwest
# (native-tls).
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/paperflow-bot /usr/local/bin/paperflow-bot

# Backend as reachable inside the compose network; compose may override.
ENV PAPERFLOW_API_URL=http://backend:8000

CMD ["paperflow-bot"]
