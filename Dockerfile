FROM rust:1-bookworm AS builder
WORKDIR /app
COPY Cargo.toml ./
COPY src ./src
COPY migrations ./migrations
RUN cargo build --release

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 --create-home vectra \
    && mkdir -p /data/blobs /data/backups \
    && chown -R vectra:vectra /data
COPY --from=builder /app/target/release/vectra /usr/local/bin/vectra
USER vectra
ENV VECTRA_HOST=0.0.0.0 \
    VECTRA_PORT=8080 \
    VECTRA_STORAGE_PATH=/data/blobs \
    VECTRA_DATABASE_PATH=/data/vectra.db \
    VECTRA_BACKUP_PATH=/data/backups \
    RUST_LOG=info
EXPOSE 8080
ENTRYPOINT ["vectra"]
