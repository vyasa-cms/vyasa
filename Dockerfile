# Multi-stage build for Vyasa.
#
# Not a scratch/musl image: wasmtime and Tantivy both want a real libc, and
# a statically linked build of them is more maintenance than the size saving
# is worth here. The runtime stage is debian-slim with only ca-certificates
# and tzdata added.
#
# Base images are pinned by digest (the multi-arch index) so a rebuild of the
# same commit uses the same bytes. Dependabot (.github/dependabot.yml, docker)
# moves the digests after a 7-day cooldown. The rust tag follows
# rust-toolchain.toml and is bumped by hand with it, tag and digest together:
# Docker pulls by digest and ignores the tag, so a new tag with the old digest
# still builds with the old compiler. Take the new digest from
# `docker buildx imagetools inspect rust:X.Y-slim-bookworm`.

# Bookworm, like the runtime stage: a newer glibc in the builder can leave
# the binary needing symbols the runtime does not have.
FROM rust:1.99-slim-bookworm@sha256:f2c004e3d2d8b547e8cf7ffbc29205385f4e71d23e53e4e383065db5e9f822cd AS builder
WORKDIR /build
# Build dependencies for the native crates in the tree (ring, tantivy).
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# Compiled into the binary: the starter themes and the logo marks.
COPY themes-starter ./themes-starter
COPY assets ./assets
# `importer`: `vyasa import wp` (WordPress import) ships in every release.
RUN cargo build --release --bin vyasa --features vyasa-api/importer

FROM node:22-slim@sha256:bb1bfa8eeb0ecbb463fc52f1b689d147b73f53cc57ab6cf0d22eb27504e27070 AS admin-builder
WORKDIR /admin
# pnpm-workspace.yaml carries the dependency overrides (security pins) the
# lockfile was resolved with; without it a frozen install refuses.
COPY admin/package.json admin/pnpm-lock.yaml admin/pnpm-workspace.yaml ./
RUN npm install -g pnpm@11 && pnpm install --frozen-lockfile
COPY admin/ .
RUN pnpm build

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/*

# The server reads the admin bundle and themes from its working directory,
# so it runs from a fixed prefix rather than from /.
WORKDIR /opt/vyasa
COPY --from=builder /build/target/release/vyasa /usr/local/bin/vyasa
COPY --from=admin-builder /admin/dist /opt/vyasa/admin/dist
COPY themes-starter /opt/vyasa/themes-starter

# Uploads and the search index are the only durable state; mount volumes
# there (docker-compose.yml does), or point VYASA_MEDIA_DIR and
# VYASA_INDEX_DIR elsewhere. Nothing else is written outside VYASA_RUN_DIR,
# so the image runs with a read-only root filesystem and a tmpfs on /tmp.
RUN useradd --system --uid 10001 vyasa \
    && mkdir -p /opt/vyasa/media /opt/vyasa/index \
    && chown -R vyasa:vyasa /opt/vyasa
ENV VYASA_RUN_DIR=/tmp/vyasa-run
# glibc keeps up to eight malloc arenas per core, and memory freed in one
# stays with it. Two arenas: a fresh server with the docs plugin used 80 MiB
# instead of 108 MiB, and 124 MiB instead of 237 MiB after 20 plugin reloads
# (12 cores, 2026-12-02).
ENV MALLOC_ARENA_MAX=2
USER vyasa

EXPOSE 3000
ENTRYPOINT ["vyasa"]
CMD ["serve"]
