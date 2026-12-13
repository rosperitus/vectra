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
- Initial read-only npm Proxy adapter with metadata and tarball caching
- Route boundaries for PyPI, Go Modules and Cargo (still placeholders)
- Dockerfile and Docker Compose deployment with persistent `/data` volume

**Important:** npm Proxy is an initial read-only implementation, not production-complete. PyPI, Go Modules and Cargo routes still return HTTP 501. Authentication and publish/hosted flows are not implemented. Storage Engine is an internal service; no unauthenticated generic blob HTTP endpoint is exposed.

## Project status

See [docs/status.md](docs/status.md) for what is implemented, verified limitations and prioritized next steps. Project-specific agents and skills for coding assistants live in [.opencode](.opencode/README.md).

## Database

Vectra uses SQLite by default. No database server or separate container is required.

```bash
VECTRA_DATABASE_PATH=./data/vectra.db cargo run
```

The database directory is created automatically. SQLx migrations run at startup. SQLite is configured with WAL journaling, foreign-key enforcement, NORMAL synchronous mode and a five-second busy timeout. The connection pool is intentionally small because SQLite serializes writers.

Do not put the SQLite database on a shared network filesystem or use one database file from multiple Vectra nodes. A future clustered deployment should use PostgreSQL with shared object storage.

## Repository management API

`/api/v1/repositories` provides CRUD for repository definitions. Responses are
JSON; errors use `{"error": "..."}`.

| Method | Path | Result |
|---|---|---|
| `GET` | `/api/v1/repositories` | `{items, total}`, sorted by name |
| `POST` | `/api/v1/repositories` | `201` with the created repository |
| `GET` | `/api/v1/repositories/{id}` | `200` or `404` |
| `PATCH` | `/api/v1/repositories/{id}` | partial update: `name`, `format`, `kind`, `config` |
| `DELETE` | `/api/v1/repositories/{id}` | `204` or `404` |

Creation payload:

```json
{"name": "npmjs", "format": "npm", "kind": "proxy", "config": {"upstream": {"url": "https://registry.npmjs.org"}}}
```

Validation returns `422`: names are 1–128 characters of ASCII letters, digits,
`-`, `_`, `.`; `format` is one of `npm`, `pypi`, `go`, `cargo`; `kind` is one of
`proxy`, `hosted`, `group`; `config` must be a JSON object. If `upstream.url` or
`upstream_url` is present, it must be an HTTPS URL without embedded credentials.
Duplicate names return `409`. Deleting a repository cascades to its npm cache
rows; orphaned blobs are left for the future garbage collector.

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
| `VECTRA_ALLOW_PRIVATE_UPSTREAMS` | unset | Allow upstreams on private/loopback addresses (internal registries only) |
| `RUST_LOG` | `info` | Logging filter |

## Layout

```text
src/{main,config,state,api,data_plane,net,storage,cache,observability,ui}.rs
migrations/{0001_initial,0002_blob_references,0003_npm_proxy_cache,0004_npm_metadata_variants}.sql
deployments/compose/docker-compose.yml
docs/{status,architecture,storage-engine,vectra-technical-specification}.md
tests/npm_cli.rs
.github/workflows/ci.yml
.opencode/{agents,skills}
```

## Next implementation steps
1. Reference-aware garbage collection with a grace period and crash-safe deletion.
2. Authentication/authorization foundation.
3. Upstream resilience: retries, circuit breaking, per-upstream concurrency limits.
4. Implement Cargo sparse registry and Go GOPROXY, then PyPI adapter.

## Tests

```bash
cargo test
VECTRA_NPM_E2E=1 cargo test --test npm_cli -- --nocapture
```

The first command runs unit tests and skips the gated npm end-to-end test. The
second needs `npm` and network access to `registry.npmjs.org`; it starts the
server on a random port, creates a repository through the API, installs
packages through the proxy and verifies the blob cache. CI runs it on Node 22.

## npm Proxy (read-only adapter)

The npm endpoint supports package metadata reads and tarball downloads for exactly one configured npm proxy repository. Repository `config` may contain `{"upstream":{"url":"https://registry.npmjs.org"}}` (or `{"upstream_url":"https://registry.npmjs.org"}`). If no upstream is configured, the public npm registry is used. Non-HTTPS upstreams and upstreams on private or loopback addresses are rejected, redirects are disabled, and tarball URLs must use the configured upstream host and port.

Metadata is cached per `Accept` representation (default, full, abbreviated) with upstream `ETag` / `Last-Modified` revalidation. Each response carries `Vary: Accept` and a variant-specific `ETag`. Stale metadata is served when the upstream is unavailable or returns a server error. Concurrent misses for the same metadata or tarball key are coalesced with per-key locks. Client metadata responses include a Vectra-generated `ETag` and support `If-None-Match`. Tarballs are streamed into the content-addressed Storage Engine and reused on subsequent requests. Scoped package names are supported. Only `GET` and `HEAD` are accepted.

Upstream requests go through a dedicated DNS resolver that drops private, loopback, link-local, multicast and documentation addresses, and validates the addresses returned to the connector, which blocks DNS rebinding. Tarball URLs from metadata are accepted only when they use HTTPS, the configured upstream host and port, and no embedded credentials. Set `VECTRA_ALLOW_PRIVATE_UPSTREAMS=1` to relax the address policy when proxying an internal registry.

Tarball URLs in metadata are rewritten to absolute URLs pointing at Vectra. The origin is taken from the request `Host` header and `X-Forwarded-Proto` (default `http`), so a reverse proxy that terminates TLS must forward both headers.

### Cache policy

The repository `config.cache` object tunes the metadata cache:

| Field | Default | Bounds |
|---|---|---|
| `metadata_ttl_seconds` | `300` | 0–86400 |
| `metadata_max_bytes` | `16777216` (16 MiB) | 1024–268435456 (256 MiB) |
| `client_max_age_seconds` | `60` | 0–31536000 |
| `stale_on_error` | `true` | boolean |

Stale metadata is served after a transport failure or a 5xx response only when `stale_on_error` is enabled. Values are clamped when read from storage and rejected by the repository API when out of range. Tarball responses stay immutable (`max-age=31536000`) because their blob digest cannot change; there is no size-based eviction yet.

This is still not production-complete: size-based eviction is not implemented, the SSRF policy is IP-based without a per-upstream allowlist, upstream retries and circuit breaking are missing, and upstream tarball host policy is intentionally restrictive. Run `cargo check` and `cargo test` in an environment with stable Rust before deployment.
