# Vectra

Initial Rust service scaffold for the Vectra package and artifact registry.

## Included
- Tokio + Axum HTTP server and graceful shutdown
- Modular monolith: API, Data Plane, UI, configuration, state, observability
- Embedded server-rendered dashboard; no separate frontend build
- `/health`, database-aware `/ready`, `/metrics`, and initial `/api/v1` routes
- SQLite metadata database using SQLx, WAL mode, foreign keys and automatic migrations
- Filesystem content-addressed blob storage with streaming SHA-256, atomic publish, deduplication and read-back verification
- SQLite blob catalog and idempotent logical blob references
- Read-only storage audit: verifies catalogued objects and reports missing, corrupt, orphaned and temporary files
- Route boundaries for npm, PyPI, Go Modules and Cargo
- Dockerfile and Docker Compose deployment with persistent `/data` volume

**Important:** protocol routes intentionally return HTTP 501. They are placeholders, not functional registries. Cache engine, authentication and package protocol implementations are not implemented yet. Storage Engine MVP is implemented as an internal service; no unauthenticated generic blob HTTP endpoint is exposed.

## Database

Vectra uses SQLite by default. No database server or separate container is required.

```bash
VECTRA_DATABASE_PATH=./data/vectra.db cargo run
```

The database directory is created automatically. SQLx migrations run at startup. SQLite is configured with WAL journaling, foreign-key enforcement, NORMAL synchronous mode and a five-second busy timeout. The connection pool is intentionally small because SQLite serializes writers.

Do not put the SQLite database on a shared network filesystem or use one database file from multiple Vectra nodes. A future clustered deployment should use PostgreSQL with shared object storage.

## Storage Engine

The filesystem backend stores immutable objects under `VECTRA_STORAGE_PATH/sha256/<2>/<2>/<digest>` and incomplete uploads under `.tmp`. Uploads are streamed in 256 KiB chunks, hashed with SHA-256, fsynced, atomically published with a same-filesystem hard link, and verified before catalog registration. SQLite stores blob metadata and logical references, not artifact bytes. See [docs/storage-engine.md](docs/storage-engine.md).

Physical deletion and orphan cleanup are deliberately deferred until a reference-aware garbage collector and crash-recovery reconciliation worker are implemented.

## Run locally

Requires stable Rust.

```bash
cargo run
```

Open http://localhost:8080. Check `/health`, `/ready`, `/metrics`, and `/api/v1/repositories`.

## Docker

```bash
docker compose -f deployments/compose/docker-compose.yml up --build
```

The named `vectra_data` volume persists both the SQLite database and artifact storage.

## Configuration

| Variable | Default | Description |
|---|---|---|
| `VECTRA_HOST` | `0.0.0.0` | HTTP bind address |
| `VECTRA_PORT` | `8080` | HTTP port |
| `VECTRA_STORAGE_PATH` | `./data/blobs` | Blob storage directory |
| `VECTRA_DATABASE_PATH` | `./data/vectra.db` | SQLite database file |
| `RUST_LOG` | `info` | Logging filter |

## Layout

```text
src/{main,config,state,api,data_plane,storage,observability,ui}.rs
migrations/{0001_initial,0002_blob_references}.sql
deployments/compose/docker-compose.yml
```

## Next implementation steps
1. Reference-aware garbage collection with a grace period and crash-safe deletion.
2. Repository management API: create, update and delete repositories with SQLite persistence.
3. Cache interfaces and per-key request coalescing.
4. Authentication/authorization foundation.
5. Implement Cargo sparse registry and Go GOPROXY, then npm and PyPI adapters.
