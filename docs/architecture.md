# Architecture

Vectra is a modular monolith. Control Plane and Data Plane are separate logical modules in one process for the standalone MVP.

## Runtime components
- HTTP server: Axum on Tokio.
- Management API: `/api/v1`.
- Data Plane protocol boundaries: `/npm/*`, `/pypi/*`, `/go/*`, `/cargo/*`.
- Embedded server-rendered UI and admin pages: no separate frontend runtime.
- Metadata database: SQLite or PostgreSQL through SQLx (`Any` driver, one set of queries).
- Artifact storage: filesystem-backed, content-addressed SHA-256 blobs with streaming writes and atomic publication.
- Metrics: Prometheus endpoint.
- Upstream resilience: bounded retries, per-host circuit breaker and concurrency limits.

## Database policy

SQLite is the default standalone database. It is initialized on startup and migrations are applied automatically. WAL mode allows readers to proceed alongside a writer, but SQLite still serializes writes. Keep write transactions short and never hold a transaction while downloading or streaming an artifact.

The database stores metadata only. Artifact bytes belong in the content-addressed Blob Storage layer. A clustered deployment must not share a SQLite file between nodes. PostgreSQL (`VECTRA_DATABASE_URL`) is supported as the database; running several nodes on it still needs shared locks and a single maintenance worker (`docs/next-steps.md`).


## Storage Engine

The blob store is content-addressed: SHA-256 determines the immutable object key. Objects live on the filesystem or, with `VECTRA_S3_BUCKET`, in an S3-compatible bucket under the same keys. Uploads stream through a bounded buffer into a private local temporary file, then publish (hard link, or upload with a size check) and register metadata in the database. The database contains metadata and logical references only; package bytes live in the object store. See `storage-engine.md` for write/read protocols and crash semantics.
