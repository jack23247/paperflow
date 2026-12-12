# Paperflow — backend (Rust: REST API + site generation pipeline)
#
# Multi-stage build:
#
# * builder — rust:1-slim-bookworm compiles the workspace binary. No
#   Pdfium is needed here: pdfium-render binds the C library at run time
#   via dlopen (see crates/api/src/pdfium.rs). rusqlite's "bundled"
#   feature compiles SQLite from source and reqwest's native-tls needs
#   the OpenSSL headers, so the builder gets a C toolchain, pkg-config
#   and libssl-dev.
# * runtime — debian:bookworm-slim (same glibc generation as the builder)
#   plus the prebuilt Pdfium 8179 shared library and its license texts.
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
# reqwest (native-tls). curl: the compose healthcheck. Pdfium itself
# needs only glibc and libgcc_s.so.1, both already in the base image.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 curl \
    && rm -rf /var/lib/apt/lists/*

# Pdfium 8179 (PDFium 160.0.8179.0): the exact release series that
# pdfium-render 0.9's "pdfium_latest" feature binds against — other
# series (e.g. 8125, 8206) segfault on real-world documents (see
# crates/api/vendor/pdfium/README.md). The VERSION check below pins the
# archive so a retagged release cannot slip in silently. The license
# texts ship with every distribution.
ARG PDFIUM_BUILD=8179
RUN arch="$(dpkg --print-architecture)" \
    && case "${arch}" in \
        amd64) pdfium_arch=x64 ;; \
        arm64) pdfium_arch=arm64 ;; \
        *) echo "Unsupported architecture: ${arch}" >&2; exit 1 ;; \
    esac \
    && curl -fsSL -o /tmp/pdfium.tgz \
        "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium%2F${PDFIUM_BUILD}/pdfium-linux-${pdfium_arch}.tgz" \
    && mkdir -p /tmp/pdfium \
    && tar -xzf /tmp/pdfium.tgz -C /tmp/pdfium \
    && grep -qx "BUILD=${PDFIUM_BUILD}" /tmp/pdfium/VERSION \
    && install -Dm644 /tmp/pdfium/lib/libpdfium.so /opt/pdfium/lib/libpdfium.so \
    && cp -a /tmp/pdfium/licenses /opt/pdfium/licenses \
    && rm -rf /tmp/pdfium.tgz /tmp/pdfium

# pdfium-render searches PDFIUM_LIB_PATH first (crates/api/src/pdfium.rs).
ENV PDFIUM_LIB_PATH=/opt/pdfium/lib

COPY --from=builder /build/target/release/paperflow-api /usr/local/bin/paperflow-api

# First-boot seed for the (fresh, empty) /static volume. static/book is
# excluded by .dockerignore: it is generated output, rebuilt at startup
# if missing.
COPY reader/static/ /opt/static-seed/

COPY docker/backend/entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh

EXPOSE 8000

ENTRYPOINT ["docker-entrypoint.sh"]
