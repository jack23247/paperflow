# Paperflow — backend (Rust: REST API + site generation pipeline)
#
# Multi-stage build:
#
# * builder — rust:1-slim-bookworm compiles the workspace binary. PDF
#   processing is pure Rust (pdfmd + lopdf), so no native PDF library
#   is needed anywhere. rusqlite's "bundled" feature compiles SQLite
#   from source and reqwest's native-tls needs the OpenSSL headers, so
#   the builder gets a C toolchain, pkg-config and libssl-dev.
# * runtime — debian:bookworm-slim (same glibc generation as the builder).
#
# Ships the documentation source tree as a boot seed for the /static
# volume: first boot seeds the whole tree, and every boot re-syncs the
# immutable theme/ directory so image upgrades heal stale volumes (see
# docker/backend/entrypoint.sh).
FROM rust:1-slim-bookworm AS builder

# C toolchain for rusqlite's bundled SQLite and for openssl-sys
# (pkg-config). The rust image already ships gcc/libc6-dev; installing
# them explicitly keeps the build independent of that detail.
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Manifests first, sources second: the dependency download survives
# source-only changes. cargo fetch needs the manifests only; the stub
# sources let the workspace resolve before the real code is copied in.
COPY Cargo.toml Cargo.lock ./
COPY crates/core/Cargo.toml crates/core/
COPY crates/api/Cargo.toml crates/api/
COPY crates/bot/Cargo.toml crates/bot/
RUN mkdir -p crates/core/src crates/api/src crates/bot/src \
    && touch crates/core/src/lib.rs crates/api/src/lib.rs crates/bot/src/lib.rs \
    && touch crates/api/src/main.rs crates/bot/src/main.rs
RUN cargo fetch --locked

COPY crates/ crates/
RUN cargo build --release --locked -p paperflow-api

# --- runtime -----------------------------------------------------------------
FROM debian:bookworm-slim

# ca-certificates + libssl3: TLS roots and the OpenSSL runtime for
# reqwest (native-tls). curl: the compose healthcheck.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/paperflow-api /usr/local/bin/paperflow-api

# First-boot seed for the (fresh, empty) /static volume. static/book is
# excluded by .dockerignore: it is generated output, rebuilt at startup
# if missing.
COPY reader/static/ /opt/static-seed/

COPY docker/backend/entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh

EXPOSE 8000

ENTRYPOINT ["docker-entrypoint.sh"]
