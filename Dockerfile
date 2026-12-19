# Vectra: package cache and registry for npm, PyPI, Cargo and Go.
#
#   docker build -t vectra .
#   docker run -d --name vectra -p 8080:8080 -v vectra-data:/data \
#     -e VECTRA_ADMIN_TOKEN=change-me vectra
#
# Every setting is an environment variable (`-e NAME=value` or
# `--env-file vectra.env`); `.env.example` lists them all with their
# defaults. Data lives in the /data volume: the SQLite database, blobs and
# backups.

FROM rust:1-bookworm AS builder
WORKDIR /app
# Dependencies first, so source changes do not rebuild them.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/deps/vectra-* target/release/vectra*
COPY src ./src
COPY migrations ./migrations
RUN cargo build --release --locked

FROM debian:bookworm-slim
ARG VERSION=dev
LABEL org.opencontainers.image.title="vectra" \
      org.opencontainers.image.description="Package cache and registry for npm, PyPI, Cargo and Go" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.licenses="MIT"
RUN useradd --system --uid 10001 --create-home vectra \
    && mkdir -p /data/blobs /data/backups \
    && chown -R vectra:vectra /data
COPY --from=builder /app/target/release/vectra /usr/local/bin/vectra

# Fixed by the image layout; change only together with the volume.
ENV VECTRA_HOST=0.0.0.0 \
    VECTRA_PORT=8080 \
    VECTRA_STORAGE_PATH=/data/blobs \
    VECTRA_DATABASE_PATH=/data/vectra.db \
    VECTRA_BACKUP_PATH=/data/backups \
    RUST_LOG=info

# The usual deployment settings, empty or at their built-in defaults.
# VECTRA_ADMIN_TOKEN: set it to turn authentication on (strongly advised).
# VECTRA_PUBLIC_URL / VECTRA_TRUSTED_PROXIES: behind a reverse proxy.
# VECTRA_CACHE_MAX_BYTES (e.g. 50GiB) / VECTRA_CACHE_MAX_IDLE_DAYS: cache limits, 0 = none.
# VECTRA_REPOSITORIES_FILE: JSON file of repositories applied at startup (mount it).
ENV VECTRA_ADMIN_TOKEN= \
    VECTRA_REPOSITORIES_FILE= \
    VECTRA_PUBLIC_URL= \
    VECTRA_TRUSTED_PROXIES= \
    VECTRA_CACHE_MAX_BYTES=0 \
    VECTRA_CACHE_MAX_IDLE_DAYS=0 \
    VECTRA_METADATA_TTL_SECONDS=300 \
    VECTRA_SHUTDOWN_TIMEOUT_SECONDS=5

USER vectra
# Relative paths from .env.example (./data/...) then land in the volume too.
WORKDIR /
VOLUME ["/data"]
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 CMD ["vectra", "healthcheck"]
ENTRYPOINT ["vectra"]
