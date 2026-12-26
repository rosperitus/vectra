# Project Status

Living document: what is implemented, what is verified, and what comes next.
Update it whenever a milestone lands.

- Last updated: 2026-12-25 (version 0.4.0: faster cold npm installs, broken downloads continued,
  damaged cache files refetched, installs with a full disk or a silent upstream, npm checksums)
- Branch: `main`
- Recent commits: group repositories, repository detail page in the admin UI,
  and hosted npm publishing (`npm publish`)

## Summary

Vectra is a Rust modular monolith for a package and artifact registry
(Axum + Tokio + SQLx/SQLite, filesystem content-addressed storage). Phase 1
core infrastructure is mostly in place: repositories are managed through a JSON
API, npm/PyPI/Cargo/Go proxies work end to end with real clients, npm/PyPI/Cargo
have hosted publishing, and groups put hosted and proxy repositories of npm,
PyPI and Cargo behind one URL per format.

## Implemented

### Core infrastructure
- [x] Tokio + Axum HTTP server with graceful shutdown (Ctrl-C and SIGTERM):
  stops accepting new connections, waits for in-flight requests, and exits
  after `VECTRA_SHUTDOWN_TIMEOUT_SECONDS` (default 5, `0` = no limit)
- [x] Route tree: `/`, `/health`, `/ready`, `/metrics`, `/api/v1/*`, protocol prefixes
- [x] SQLite via SQLx with WAL, foreign keys, busy timeout, automatic migrations
- [x] PostgreSQL as an alternative (`VECTRA_DATABASE_URL`): one set of queries
  over the SQLx `Any` driver (`$N` placeholders), schema in
  `migrations/postgres/0001_initial.sql` with `strftime`, `julianday` and
  `json_each` defined for it; pool of 32; password masked in logs; backups
  answer `501` (use `pg_dump`)
- [x] SQLite migrations (`migrations/sqlite`) `0001_initial`, `0002_blob_references`, `0003_npm_proxy_cache`,
  `0004_npm_metadata_variants`, `0005_auth_tokens`, `0006_pypi_proxy_cache`,
  `0007_cargo_proxy_cache`, `0008_go_proxy_cache`, `0009_publishing`,
  `0010_pypi_hosted`, `0011_blob_access`, `0012_npm_hosted`, `0013_npm_owners`,
  `0014_token_lifecycle` (`expires_at`, `last_used_at`), `0015_pypi_yank`,
  `0016_npm_owner_token_id`
- [x] Prometheus metrics endpoint and structured logging (`RUST_LOG`)
- [x] Repository management API: list, create, get, update and delete with validation
- [x] Bearer-token authentication for control and data planes, enabled by
  `VECTRA_ADMIN_TOKEN` or the first stored token
- [x] Admin and repository-scoped API tokens, stored as SHA-256 hashes only
- [x] Token management API (`GET`/`POST`/`DELETE /api/v1/tokens`)
- [x] Failed-credential limit per client (IPv6 per /64): `429` with
  `Retry-After` after `VECTRA_AUTH_FAILURE_LIMIT` failures in a minute
- [x] Name search and `limit`/`offset` paging for repository and token lists
- [x] CI workflow: locked check and tests on push/PR, plus an npm end-to-end job
- [x] Gated npm CLI integration test (`tests/npm_cli.rs`) with real `npm install`
- [x] Server-rendered admin UI: dashboard, repositories, tokens and maintenance
  actions with admin-token login and an HttpOnly session cookie; lists are
  searchable and paged 50 rows at a time
- [x] Dockerfile and Docker Compose deployment with persistent `/data`
- [x] Readiness check that pings the database

### Storage Engine
- [x] Filesystem content-addressed store (`sha256/<2>/<2>/<digest>`)
- [x] S3-compatible object storage (`VECTRA_S3_BUCKET`, `VECTRA_S3_PREFIX`,
  endpoint and keys from `AWS_*`, through `object_store`): local temporary
  file, then `PUT` or multipart upload with a size check before the catalog
  row; downloads streamed or redirected to a signed URL
  (`VECTRA_S3_REDIRECT_SECONDS`); GC, audit and repair over the bucket listing
- [x] Streaming writes in 256 KiB chunks with incremental SHA-256
- [x] `fsync` + atomic hard-link publish + read-back verification
- [x] Deduplication of identical bytes and idempotent blob references
- [x] Reference-aware garbage collection with grace period and crash-safe
  reconciliation of `blob_references`, `artifacts` and the proxy file caches
  (`npm_tarball_cache`, `pypi_file_cache`, `cargo_crate_cache`, `go_file_cache`)
  and published packages (`cargo_hosted_versions`, `pypi_hosted_files`)
- [x] Background GC worker plus an admin `POST /api/v1/maintenance/gc` trigger
- [x] Read-only audit (`POST /api/v1/maintenance/audit`): missing, corrupt,
  orphaned and temporary files
- [x] Admin `POST /api/v1/maintenance/repair`: repoints a wrong `storage_key`,
  prunes unreferenced broken blobs and sweeps aged orphans/temporary files
- [x] Audit and repair exported as Prometheus gauges and counters
- [x] Consistent database snapshots: `POST /api/v1/maintenance/backup` (also
  the admin UI and `vectra backup <directory>`) writes `VACUUM INTO` to
  `VECTRA_BACKUP_PATH`, verifies the copy with `PRAGMA integrity_check`, and
  holds garbage collection for `VECTRA_BACKUP_HOLD_SECONDS` (default: the GC
  grace period) with `POST /api/v1/maintenance/backup/release` to end it early
- [x] No generic unauthenticated blob endpoint (bytes served only by adapters)

### npm Proxy (read-only)
- [x] `GET`/`HEAD` metadata and tarballs; writes go to hosted repositories,
  other methods return 405
- [x] Metadata cache with configurable TTL and ETag / Last-Modified revalidation
- [x] Stale-while-error fallback on upstream transport errors and 5xx (can be disabled)
- [x] Per-key request coalescing for concurrent metadata and tarball misses
- [x] Scoped package names (`@scope%2Fname`)
- [x] Tarball streaming into the blob store, cached and reused afterwards
- [x] Cold tarballs fetched at their standard URL, without the package document
  (loaded on a miss there, or for `min_release_age_days`)
- [x] npm tarballs cached only if they match the published checksum
- [x] Broken or silent upstream downloads continued with `Range` / `If-Range`
  (all formats; the upstream must send a strong `ETag` and support ranges)
- [x] Absolute tarball URLs from `VECTRA_PUBLIC_URL`, or `X-Forwarded-Proto`,
  `X-Forwarded-Host` and `Host`
- [x] Path traversal rejection, configurable metadata byte cap, redirects disabled
- [x] HTTPS-only upstream with no embedded credentials
- [x] Metadata cached per `Accept` variant (default, full, abbreviated) with `Vary: Accept`
- [x] Upstream metadata fetched gzip-compressed; the byte cap counts decoded
  bytes while reading
- [x] Metadata sent gzip-compressed to clients that accept it; prepared
  documents (rewritten, hashed, compressed) kept in memory while fresh
- [x] `Accept` forwarded upstream for full and abbreviated metadata
- [x] DNS resolver rejects private, loopback, link-local and special-use addresses
- [x] Tarball URL policy checks scheme, host, port and credentials
- [x] `VECTRA_ALLOW_PRIVATE_UPSTREAMS` escape hatch for internal registries
- [x] Bounded retries with exponential backoff and jitter; `Retry-After` honoured
- [x] Per-`host:port` circuit breaker with a single half-open probe
- [x] Per-`host:port` concurrency limit shared by metadata and tarball requests
- [x] Named routes `/npm/<repository>/...` for any npm repository, including
  scoped packages and `-/` tarball paths, with tarball URLs below the prefix;
  the unnamed `/npm/...` route still needs exactly one npm proxy
- [x] Metrics: `vectra_proxy_cache_requests_total{format,kind,result}` and the
  `vectra_upstream_request_duration_seconds{upstream,outcome}` histogram

### npm Hosted (publishing)
- [x] Hosted npm repositories addressable by name at `/npm/<repository>/...`
- [x] `npm publish` (`PUT /<name>`): parses the single-version publish
  document, stores the base64 tarball as a blob, records the version manifest
  and updates dist-tags
- [x] Immutable versions: republishing the same version returns `409`
- [x] Generated packuments with registry-owned `dist.tarball`, `dist.shasum`
  and SHA-512 `dist.integrity`; tarballs served from stored blobs
- [x] Reads work through group repositories (hosted members first), and
  publishing to a group is refused
- [x] Per-repository publish/upload size limits: npm `max_publish_bytes`
  (default 64 MiB), Cargo `max_publish_bytes` (default 32 MiB), PyPI
  `max_upload_bytes` (default 100 MiB), all capped at 512 MiB
- [x] Minimal npm owner/access management: owners per package, matched by
  token id (first publish claims ownership inside the publish transaction;
  owner or admin required for publish, dist-tag, deprecate and `npm owner`
  mutation); `npm owner ls/add/rm` supported; a new token reusing a deleted
  token's name inherits nothing

### PyPI Proxy (read-only)
- [x] `/pypi/simple/<project>/`: PEP 691 JSON or PEP 503 HTML by `Accept`,
  PEP 503 name normalization with `301` to the canonical URL
- [x] Upstream PEP 691 document cached with TTL and ETag / Last-Modified
  revalidation, stale-on-error, per-project request coalescing
- [x] `/pypi/files/<project>/<filename>`: streamed into blob storage and cached
  only when the SHA-256 matches the published hash
- [x] File host policy: index host and port, or `upstream.file_hosts` on 443
  (default `files.pythonhosted.org` for `pypi.org`); HTTPS, no credentials
- [x] Files are GC owners through `pypi_file_cache` and `pypi_file` references
- [x] PEP 658/714 metadata files: declarations kept under both names (JSON
  keys, HTML attributes), `<file>.metadata` fetched next to the file,
  checked against the declared SHA-256 and cached

### PyPI Hosted (upload)
- [x] PyPI repositories addressable by name at `/pypi/<repository>/`
- [x] Legacy upload API (`twine upload`, `uv publish`): project and file name
  checked against each other, optional `sha256_digest` verified, files stored
  as blobs; per-request limit 100 MiB
- [x] Immutable file names (`409` on a repeat upload)
- [x] Generated PEP 503/691 project pages with SHA-256 and `requires-python`

### Cargo Hosted (publishing)
- [x] `publish` token scope: reads and publishes to one repository
- [x] Cargo repositories addressable by name at `/cargo/<repository>/`
- [x] `cargo publish` (`PUT /api/v1/crates/new`): index line built from the
  metadata (`registry`, `package`, `features2` with `v: 2`, `rust_version`),
  `.crate` stored as a blob whose SHA-256 is the `cksum`
- [x] Immutable versions: build-metadata duplicates `409`; a name keeps its
  first spelling with `-`/`_` equivalence; per-crate publish lock
- [x] `cargo yank` / `--undo` flip a flag rendered into the index
- [x] Generated `config.json` with `dl`, `api` and `auth-required`

### Cargo Proxy (read-only sparse registry)
- [x] Generated `config.json` with `dl` pointing at Vectra and `auth-required`
  when authentication is on; cargo works with a `Bearer` repository token
- [x] Index files cached as sent, with TTL, ETag / Last-Modified revalidation
  and stale-on-error, through the index cache shared with PyPI
- [x] `.crate` downloads cached only when the SHA-256 matches the index `cksum`
- [x] Upstream defaults to crates.io; for other registries the `dl` template
  comes from their `config.json` (cached) or `download_url`; downloads start
  on its host and port and follow up to three HTTPS redirects (checked
  against `cksum`)

### Go modules (proxy, hosted, group)
- [x] `@v/list`, `@latest`, `.info`, `.mod`, `.zip` forwarded with the go
  command's case escaping, percent-encoded `!` included
- [x] Mutable answers (`list`, `@latest`, branch `.info`) in the shared index
  cache; canonical-version files cached as blobs
- [x] Upstream `404`/`410` answered as `404`
- [x] Named routes `/go/<repository>/...` (a name wins over a module path with
  the same first segment; `sumdb` reserved); `/go/...` keeps the single-proxy
  rule
- [x] Checksum database through a proxy: `sumdb/sum.golang.org/supported`
  answered locally, lookups and tiles fetched from `https://sum.golang.org/`
  and cached as blobs, `latest` with the TTL; other names `404`
- [x] Hosted modules: `PUT <module>/@v/<version>.zip` with a publish token;
  prefix, path, duplicate and size checks, `go.mod` module directive must
  match; immutable versions; `.info` time is the upload time
- [x] Go groups: hosted members shadow proxies per module, `@v/list` merged,
  files from the first member, checksum database from the first proxy
- [x] Admin UI lists uploaded versions of a hosted Go repository

### Shared data plane
- [x] `Authorization: Basic` with the token as password, for pip and go
- [x] One index cache (`load_index`) and one upstream-to-blob download with
  optional SHA-256 check (`fetch_to_blob`) shared by PyPI, Cargo and Go

### Group repositories (npm, PyPI, Cargo, Go)
- [x] `kind: "group"` with `config.members`, an ordered list of repository ids
  of the same format; validated on create and update (existence, format, no
  nested groups, no duplicates, no self, at most 32)
- [x] Reads resolve members at request time, hosted first, then proxies in the
  configured order; a deleted or changed member is skipped and cannot break the
  group
- [x] npm metadata merges `versions`, `dist-tags` and `time` from every proxy
  member, first member wins on conflict; the prepared document cache is keyed by
  the group id and includes the group prefix in tarball URLs
- [x] PyPI project pages union files by name and Cargo index files union lines
  by `vers`; a package name present in a hosted member is served from hosted
  members only, so a public package cannot shadow a private one
- [x] Tarballs, distribution files and crates come from the first member that
  has them; a member's `404` is passed over
- [x] Writes on a group return `405`; a group token reads through the group
- [x] Admin UI creates a group from member names and edits the member list;
  the list shows member names instead of ids
- [x] Admin UI repository page: effective upstream, client setup per format and
  an editor for the whole `config` JSON, validated like the API; the list tags
  `exclude`, upstream `auth` and minimum release age; editing members keeps the
  rest of a group's config; new tokens default to the `repository` scope
- [x] `config.exclude` on proxies of every format: names matching a `*`
  pattern answer `404` without an upstream request or a cached copy, so a
  private scope cannot be filled from a public registry before its first
  hosted publish; Go checksum lookups for such modules are refused too
- [x] `upstream.auth` on proxies of every format: `bearer` or `basic`
  credentials from a `VECTRA_UPSTREAM_*` variable, sent only to the upstream's
  own origin (index, metadata and same-origin downloads)
- [x] `npm audit` through npm proxies and groups: the bulk advisory request
  is forwarded to the (first) proxy's upstream with names published to any
  hosted npm repository and excluded names removed; quick audit answers `404`
- [x] `min_release_age_days` on npm proxies: versions younger than that are
  removed from metadata and their uncached tarballs answer `404`; `latest`
  moves to the highest remaining release below it by version, other tags to
  removed versions are dropped; full documents are fetched for it;
  `min_release_age_allow` exempts packages (`name`) or versions
  (`name@version`), both with `*`
- [x] `VECTRA_REPOSITORIES_FILE`: repositories (group members by name)
  created or updated at startup through the API validation; others kept; an
  invalid file stops startup

### Reverse proxy deployment
- [x] `VECTRA_PUBLIC_URL`: one origin for every link (npm, PyPI, Cargo), path
  prefixes rejected at startup; the admin cookie is `Secure` behind HTTPS
- [x] `VECTRA_TRUSTED_PROXIES` (addresses or CIDR ranges): the failed-credential
  limit keys on the nearest untrusted `X-Forwarded-For` hop; other peers'
  headers are ignored
- [x] `X-Forwarded-Host` honoured for links when no public URL is set
- [x] Invalid proxy or URL settings stop the server at startup

### Proxy cache eviction
- [x] `VECTRA_CACHE_MAX_BYTES`: least recently served proxy files dropped until
  the cache fits; `VECTRA_CACHE_MAX_IDLE_DAYS`: files and index documents
  unused that long dropped
- [x] Only proxy-cache-owned files count and can go; hosted packages,
  artifacts and other references pin a file
- [x] Access times batched in memory and written by the maintenance pass
  (`blobs.last_accessed_at`); eviction runs before garbage collection
- [x] `POST /api/v1/maintenance/evict`, an admin UI button and the
  `vectra_proxy_cache_bytes` / `vectra_proxy_cache_evicted_bytes_total` metrics
- [x] Server-wide cache defaults from `VECTRA_METADATA_TTL_SECONDS`,
  `VECTRA_METADATA_MAX_BYTES`, `VECTRA_CLIENT_MAX_AGE_SECONDS`,
  `VECTRA_STALE_ON_ERROR`; `VECTRA_PREPARED_CACHE_BYTES` for prepared npm metadata

### Verification performed
- `cargo build`, `cargo check`, `cargo test` pass; 134 unit tests green,
  on SQLite and on PostgreSQL (`VECTRA_TEST_POSTGRES_URL`), with blobs on the
  filesystem and in S3 (`VECTRA_TEST_S3_BUCKET`)
  (1 database connection settings, 1 S3 storage, 13 storage, GC, eviction and repair, 3 backup, 2 configuration, 7 upstream
  resilience, 27 npm adapter, cold tarballs and their checksums, broken downloads and documents, group resolution, proxy exclusion, upstream credentials, audit, release age and download redirects, 4 hosted npm publishing/group,
  9 PyPI adapter, 3 hosted PyPI, 7 Cargo adapter, 3 hosted Cargo, 4 Go adapter and group, 1 hosted Go,
  3 cache policy, 4 upstream network policy, 10 authentication, 13 repository,
  token and maintenance API, 1 observability, 10 admin UI) plus one gated npm CLI
  end-to-end test
- Real upstream `registry.npmjs.org`: metadata 200, `If-None-Match` 304,
  unknown package 404, `POST` 405, `../etc/passwd` 400, scoped package 200
- Real `pip install requests` (five packages) and `uv pip install attrs`
  through the PyPI proxy against pypi.org; a second `pip install` served all
  five files from the cache; GC then deleted nothing and audit verified every
  object
- Real `cargo run` of a project depending on `log`, `itoa` and `cfg-if` with
  crates.io replaced by Vectra; a refetch with an empty cargo cache was served
  entirely from Vectra's cache. With auth on, `cargo fetch` succeeds with
  `CARGO_REGISTRIES_VECTRA_TOKEN="Bearer <repository token>"` and gets 401 with
  a wrong token
- Real `go get` and `go run` of a module depending on
  `github.com/BurntSushi/toml` (case escaping) and `golang.org/x/text` with
  `GOPROXY` pointing at Vectra; after `go clean -modcache` everything was served
  from Vectra's cache. The live run found that the go command percent-encodes
  `!`, now covered by a test
- Basic credentials: `pip install` with a repository token in the index URL
  succeeds under auth; the same scheme with another repository's token gets
  403. The go command refuses credentials over plain HTTP (its own policy), so
  authenticated Go access was not run end to end
- A real package built with `python -m build` (tools installed through the
  Vectra PyPI proxy) uploaded with `twine upload` using a publish token; a
  read token got 403 and a repeat upload 409. `uv publish --check-url`
  uploaded a new version and then skipped both files. pip installed it from
  the hosted index; uv installed it with its PyPI dependency from the hosted
  index plus the proxy. GC deleted nothing and audit verified every object
- Real `cargo publish --registry internal` of a library depending on `itoa`
  and an optional `cfg-if` (`dep:` feature) succeeded with a publish token and
  got 403 with a read token; cargo itself refused the duplicate. A consumer
  depending on it from the hosted registry, with crates.io replaced by the
  Vectra proxy, built and ran. `cargo yank` and `cargo yank --undo` updated the
  index; GC then deleted nothing and audit verified every object
- Group live check with real clients against real upstreams (`registry.npmjs.org`,
  `pypi.org`, `index.crates.io`) and one authenticated Vectra process:
  - npm group `all` (one proxy member): `npm install left-pad
    @isaacs/string-locale-compare` through
    `/npm/all/` with a group token installed both, and the tarball URL stayed
    below the group prefix (`/npm/all/left-pad/-/left-pad-1.3.0.tgz`); `PUT`
    to the group returned `405`
  - PyPI group `packages` (hosted `internal` first, then the pypi.org proxy):
    `pip install twine` through the group used the proxy member; a hand-built
    wheel uploaded with `twine upload` to the hosted member; then
    `pip install group-demo six` from the same group URL with one token
    installed the hosted file and the proxied package. Uploading `six 99.0`
    to the hosted member made the group's project page list only that file
    (hosted shadowing); upload to the group returned `405`
  - Cargo group `crates` (hosted `crates-internal` first, then crates.io):
    `cargo publish` of `vectra-group-demo` to the hosted member, then a
    consumer depending on it and `log` from the group's single sparse index
    with one token built and ran; publish to the group returned `405`
  - Deleting one of two npm proxy members left the group serving from the
    remaining member; the stale id stayed in `config.members`
- Load test (`examples/load.rs`, release build, the `next` + `react` lock file:
  30 tarballs and 140 MB per install, warm cache, client and server on one
  16-core machine). Tarballs, 50 concurrent runners with 16 requests each:
  ~2.9 GB/s, 624 req/s, every install done within 2.4 s, server ~4.3 cores and
  219 MiB peak, no errors. Serving blobs in 4 KiB chunks (the `ReaderStream`
  default) had capped this at ~1 GB/s with 6.4 cores and 7 s installs; 64 KiB
  chunks fixed it. Metadata, 50 runners: 2716 req/s, 0.5 s per install, 0.48 s
  of server CPU for 1500 requests (prepared documents). SQLite (5
  connections) was not a bottleneck. Three real `npm ci` in parallel took
  3.7 s each, against 3.4 s alone
- Load test of 2026-12-18 (same setup, lock file re-resolved: `next` 16.5.3,
  30 tarballs and ~141 MB per install; server peak RSS and CPU from
  `/usr/bin/time`, upstream `registry.npmjs.org` at ~6 MB/s from this machine):

  | Scenario, 50 runners | Before | After |
  |---|---|---|
  | Warm metadata, 3 rounds | 109 req/s, 11.6 s per install, 60 s CPU, 1.87 GB | 2805 req/s, 0.43 s per install, 1.4 s CPU, 186 MB |
  | Cold metadata | 15.5 s per install, 18 s CPU, 1.78 GB | 3.0 s, 1.1 s CPU, 204 MB |
  | Cold tarballs (1 runner) | 761 MB | 204 MB |
  | Cold tarballs | 23.4 s per install, 935 MB | 24.7 s, 269 MB |
  | Warm tarballs, 3 rounds | 2574 MiB/s, 547 req/s, 2.3 s per install, 9.8 s user + 27.7 s system CPU, 354 MB | 3829 MiB/s, 814 req/s, 1.6 s per install, 1.6 s user + 16.9 s system CPU, 28 MiB anonymous memory |

  Causes: since `37ce3bb` every npm metadata request loaded the package
  document (from SQLite, or upstream once stale) and merged it before looking
  at the prepared cache, so a hit cost a 26 MB row read and copy; each cold
  metadata fetch parsed and re-serialized the document as a JSON tree; each
  cold tarball parsed the whole document as a tree to find one URL; a group of
  one member did the same in `merge_metadata`. Cold tarball installs are bound
  by the upstream (~141 MB at ~6 MB/s), not by Vectra

  Warm tarballs: `strace -c` showed ~23 `futex` calls per 64 KiB read (each
  read was a round trip to tokio's blocking pool) and a fresh buffer per
  chunk. Larger chunks barely helped (256 KiB: 22 s system CPU, more memory;
  1 MiB: slower). `socat` sending the same 21.3 GB over loopback in 64 KiB
  writes needs 13.8 s system CPU, so that much is the copy and loopback TCP.
  Blobs are now memory-mapped (prefaulted, one blocking-pool trip per
  response) and written from the page cache; the peak RSS that
  `/usr/bin/time` reports (1.1 GB) is mapped page cache, not heap
- PyPI and Cargo load test (2026-12-18, release, 50 runners x 3 rounds, path
  lists from a real `uv pip install` of django, requests, pandas, numpy,
  boto3, pytest, fastapi, sqlalchemy, pydantic, httpx (35 projects, 65 MB) and
  a real `cargo fetch` of tokio, serde, serde_json, reqwest, clap, axum, sqlx,
  tracing, anyhow (260 index files, 276 crates, 48 MB)):

  | Scenario | Result |
  |---|---|
  | PyPI project pages (JSON), before | 421 req/s, 3.6 s per install, 41.6 s CPU, 1.5 GB |
  | PyPI project pages (JSON), after | 4190 req/s, 0.26 s per install, 1.1 s CPU, 264 MB |
  | PyPI files | 2261 req/s, 4.0 GB/s, 0.6 s per install |
  | Cargo sparse index | 15973 req/s, 0.73 s per install |
  | Cargo crates | 11432 req/s, 1.9 GB/s, 0.8 s per install |

  PyPI project pages were read from SQLite, parsed and rewritten on every
  request (`pydantic-core` is 10 MB); they now go through the npm prepared
  cache (generalized to `data_plane::prepared`). Real clients through the warm
  proxy: `uv pip install` of the same set 1.04 s (11.8 s through a cold one),
  `pip install requests` 1.12 s. `cargo fetch` through the warm proxy: 4.2 s
  while index rows are fresh, 14.0 s once they are past the 300 s TTL (each of
  259 index files revalidated upstream in turn as cargo walks the graph),
  against 11.2 s straight from crates.io
- Version 0.2.0 packaging (2026-12-18): `vectra --version` and `/health`
  report 0.2.0; the steps of `.github/workflows/release.yml` run locally
  accepted tag `v0.2.0`, rejected `v0.3.0` against Cargo.toml and packed a
  4.5 MB archive (binary, LICENSE, README, `.env.example`) whose SHA-256
  checked. The release binary needs glibc 2.34 at most. The binary with the
  image's environment (empty `VECTRA_ADMIN_TOKEN` etc.) started in open mode;
  with a token, `/api/v1/repositories` gave 401 without it and 200 with it;
  `vectra healthcheck` exited 0 in both and 1 with nothing listening. The
  image itself was not built here: Docker Hub layer downloads stall on this
  machine (0 B after 100 s) and podman is sandboxed, so the Dockerfile awaits
  its first build in CI or on a deploy host
- Stale-while-revalidate (2026-12-18, release, same data as the PyPI and
  Cargo load test, index rows moved 600 s past their TTL, one binary with
  `VECTRA_STALE_WHILE_REVALIDATE_SECONDS=0` against the default):
  `cargo fetch` 14.0 s -> 4.18 s (the same as with fresh rows; 259 answers
  `stale_revalidating`, then 259 background `revalidated`), `uv pip install`
  of the ten-package set 1.70 s -> 0.85 s (35 pages)
- Behind a simulated proxy (`VECTRA_TRUSTED_PROXIES=127.0.0.1`, limit 3):
  runner A got 401 three times and then 429, also with the right token and
  with a forged leftmost `X-Forwarded-For`, while runner B through the same
  proxy got 200. With `VECTRA_PUBLIC_URL=https://vectra.example.com` npm
  tarball URLs and the Cargo `config.json` used that origin despite a forged
  `Host`, and the admin login cookie was `Secure`. Invalid settings stopped
  startup with a message
- Eviction on a live server with the demo data: with a 100 MiB cap the
  148 MB npm cache of the `next` install shrank to 62 MiB (two least recently
  used files dropped and collected); a hosted PyPI file was kept; `npm ci`
  then refetched what was missing. `VECTRA_METADATA_TTL_SECONDS=3600` gave new
  metadata rows an hour of freshness. The migration applied to the existing
  database
- CI benchmark, `next` + `react` + `react-dom` (66 packages in the lock
  file), release build, empty npm cache and `node_modules` on every run:
  `npm ci` 20–22 s from registry.npmjs.org, 3.5 s through a warm Vectra
  (npm alone from its own offline cache: 3.2 s); `npm install` without a lock
  file 19–22 s direct, 4.7–6.5 s through Vectra; the first install through an
  empty Vectra 22–25 s. Two fixes came out of it: `next`'s 26 MB abbreviated
  packument exceeded the old 16 MiB metadata limit (`413`), and upstream
  metadata was fetched uncompressed (25.8 MB instead of 2 MB for `next`), which
  made a cold install take 36–38 s. Serving prepared, gzip-compressed metadata
  then cut a warm `next` metadata hit from ~0.25 s and 26 MB to ~1 ms and
  2.1 MB, and `npm install` without a lock file to 4.2–4.3 s
- Cold tarballs without the package document (2026-12-24, release build, npm
  11.8.0, `npm ci` of `next` + `react` + `react-dom` with `--ignore-scripts`,
  32 tarballs, 144 MB, empty Vectra and npm caches, three alternating runs):
  10.7-11.5 s -> 10.0-10.2 s (one direct run from registry.npmjs.org: 9.8 s),
  package documents loaded 33 (84 MB decoded) -> 1 (2.5 MB), peak RSS
  199-219 MB -> 30 MB
- Cache warming from a lock file (2026-12-25, the published 0.4.0 binary, npm
  11.8.0, curl 8.21, next + jest + eslint + express): the README command cached
  421 tarballs in 12.4 s with a token, a repeat over cached files took 0.05 s;
  `npm ci` 12.2 s cold, 5.0 s after warming; one missing file: exit code 22,
  the rest fetched
- npm checksums and a silent upstream (2026-12-25, release build, npm 11.8.0,
  459-package lock file, alternating runs): cold `npm ci` 4.8-5.4 s before,
  5.2-5.7 s with the checksum lookup, 442 tarballs cached either way, none
  refused. Install without a lock file on metadata expired 9 days ago with a
  silent upstream: 65.8 s -> 6.0 s
- Failure scenarios (2026-12-25, release build, npm 11.8.0, SQLite, local disk,
  `express` + `typescript` + `lodash`, outbound traffic through a scratch proxy
  that can refuse, fall silent or cut). Upstream refused or silent: `npm ci`
  from the cache 0.6 s, install without a lock file on metadata expired an hour
  ago 0.8-0.9 s, uncached files `503` after 0.4 s / 15 s. 20 s of silence during
  a cold install: succeeded in 24 s. `kill -9` at three points of an install:
  audit clean except one `.part` file, next install fine. Client gone
  mid-download: file cached. SIGTERM with a stuck download: exit after 5 s.
  Database header destroyed: start refused. Fixed here: a truncated or emptied
  cache file broke every later request and a corrupt one survived repair (now
  refetched); uncached metadata answered `500` while the database was locked,
  and installs hung on a full disk (now 0.9 s with 0 bytes free, nothing cached)
- Broken downloads (2026-12-24, release build, npm 11.8.0, cold `npm ci` of
  `next` + `react` + `react-dom`, outbound traffic through a scratch proxy that
  cuts every connection after 8-25 MB, three alternating runs): before, 3 of 3
  failed (`ECONNRESET`); after, 3 of 3 succeeded in 12.6-13.4 s with 8-9 cuts
  each, all continued. `Range` with `If-Range` answered `206` on
  registry.npmjs.org, files.pythonhosted.org and proxy.golang.org;
  static.crates.io answered `200`, so a broken crate download still fails
- Upstream over HTTP/1.1 and gzip level 4 (2026-12-24, release build, npm
  11.8.0, `npm install --package-lock-only` of 13 packages such as next, jest,
  eslint, webpack and @mui/material: 706 documents, no lock file, empty npm
  cache, alternating runs through an outbound HTTP proxy). Empty Vectra:
  24.4-25.5 s -> 21.9-23.1 s, with 17 upstream connections instead of one
  HTTP/2 connection (direct from registry.npmjs.org: 19.4-19.8 s; warm Vectra:
  6.1 s). HTTP/1.1 alone: mean time to upstream headers 139-146 ms ->
  107-111 ms. Gzip level alone, Vectra restarted with a warm database:
  7.0 s -> 6.1 s; `next` compresses in 106 ms instead of 187 ms, 5% larger.
  Raising the limit of two concurrent preparations to six changed nothing.
  PyPI, Cargo and Go proxies answered single requests over HTTP/1.1
- Real `npm install left-pad` and `npm install @isaacs/string-locale-compare`
  succeed through the proxy; second requests are served from the cache
- Real `npm publish` of a scoped package (`@vectra-test/hello`) to a hosted npm
  repository succeeded with `npm` 11.8.0; a repeat publish was refused
  (`E409`, "cannot publish over the previously published versions"); the
  generated packument exposed a registry-owned tarball URL, SHA-1 shasum and
  SHA-512 integrity; `npm install` from the same hosted repository installed
  the package
- Real npm dist-tag/deprecate/unpublish check on a scratch Vectra (release,
  npm 11.8.0, hosted repo): `npm dist-tag add/rm/ls` worked; `npm deprecate`
  set the `deprecated` field in the served packument; `npm unpublish --force`
  was refused by Vectra with `403` (immutable versions)
- Real npm publish size-limit check on a scratch Vectra (release, npm 11.8.0):
  hosted repo configured with `config.max_publish_bytes=200`; `npm publish`
  of a small package was rejected with `413 Payload Too Large`.
- Real npm owner/access check on a scratch Vectra (release, npm 11.8.0, admin
  token + publish tokens): first publish by `alice` claimed ownership; `bob`
  publish was denied (`403`) before ownership; `npm owner ls/add` worked
  (alice added bob); `bob` publish succeeded after being added as owner.
- Real token lifecycle check on a scratch Vectra (release, curl/admin API):
  created an expired admin token (`expires_at=2000-01-01T00:00:00Z`) and an
  active token (`expires_at=2099-01-01` normalized to end-of-day UTC); expired
  token got `401`, active got `200`. Rotated the active token via
  `POST /api/v1/tokens/{id}/rotate`: old secret returned `401`, new secret
  returned `200`.
- Hotfix check on a scratch Vectra (release, uv 0.13.5 `uv publish`, curl): a
  package with a 136 KB README (sent as `description`) uploaded to a hosted
  PyPI repository (before the fix: `400 form field too large`);
  `expires_at=2099-01-01T00:00:00+03:00` stored as `2098-12-31T21:00:00.000Z`,
  `abcd-ef-ghTij:kl:mnZ` rejected with `422`; a cold npm tarball through the
  proxy (`is-number-7.0.0.tgz`) matched the metadata `shasum` on the cold and
  the warm request.
- Real hosted PyPI yank/delete check on a scratch Vectra (release, uv build + twine
  6.2.0 upload, uv pip install, curl/admin API): uploaded `demo-lib==1.0.0`
  (wheel+sdist) to hosted repo; project index listed both files. Admin
  `POST .../admin/demo-lib/demo_lib-1.0.0.tar.gz/yank` set `yanked:true` in
  JSON simple index; `.../unyank` cleared it; `DELETE .../admin/.../demo_lib-1.0.0.tar.gz`
  returned `204`, file download became `404`, index listed only wheel.
  `uv pip install --index-url ... demo-lib==1.0.0` installed the remaining wheel.
- Proxy exclusion (2026-12-19, release build, SQLite, npm 11 against
  registry.npmjs.org): a proxy with `exclude: ["@acme/*", "left-pad"]`
  answered `404` for `left-pad` and `@acme/ui` and `200` for `is-number`;
  `npm install is-number` succeeded and `npm install left-pad` failed with
  `E404`. A unit test covers all four formats (npm metadata and tarball, PyPI
  page and file, Cargo index and download, Go list, zip and checksum lookup)
  with no connection reaching the upstream, cached documents included
- Upstream credentials (2026-12-19, release build): an npm proxy on
  `https://httpbin.org/` with `auth: {type: bearer, env:
  VECTRA_UPSTREAM_HTTPBIN}` served `/bearer` as `200` with
  `"authenticated": true` and the token; the same proxy without `auth` got
  httpbin's `401` and answered `502`. Creating a proxy whose `auth.env` is
  `AWS_SECRET_ACCESS_KEY` was refused with `422`. A unit test checks the
  header on index documents and downloads and its absence on other origins
- npm audit (2026-12-19, release build, npm 11.8 against registry.npmjs.org):
  `npm install lodash@4.17.15` through a Vectra proxy ran its audit and
  reported the vulnerabilities, and `npm audit` listed the lodash advisories
  (GHSA-35jh-r3h4-6jhm and others). A unit test checks that hosted and
  excluded names are dropped (answered `{}` with no upstream connection),
  gzip bodies are decoded, quick audit and hosted-only repositories answer
  `404`
- Minimum release age (2026-12-19, release build, npm 11.8 against
  registry.npmjs.org): through a proxy with `min_release_age_days: 30`,
  `npm view typescript dist-tags` showed `latest: 7.0.2` and no `rc` or
  `next` (directly: `latest: 7.1.2`, `next: 7.2.0-dev.20261217.1`), and
  `npm install typescript` installed 7.0.2. Cold abbreviated `next` metadata
  through it: peak RSS 291 MB against 117 MB through a plain proxy; warm hits
  come from the prepared cache as before. After comparing with Verdaccio's
  `package-filter`: `typescript-7.1.2.tgz` answered `404` and `7.0.2` `200`
  through the same proxy, and `npm install typescript@7.1.2` failed with
  `ETARGET`. Choosing `latest` by publish date was replaced by version
  order: replaying express's and node-fetch's history, the newest release by
  date was an older major at 68 of 246 and 12 of 72 cutoffs. With
  `min_release_age_allow: ["typescript@7.1.*"]` the same proxy served
  `latest: 7.1.2` and `rc: 7.1.1-rc` and their tarballs, while
  `7.2.0-dev.20261217.1` still answered `404`
- PostgreSQL 17 (2026-12-19, local `postgres:17-alpine` container): the
  126 unit tests, including those for exclusion, credentials, audit, release
  age and the repositories file, pass with `VECTRA_TEST_POSTGRES_URL`
  (62 test schemas created)
- PEP 658 and Cargo `config.json` (2026-12-19, release build, uv 0.9 and
  cargo against pypi.org and rsproxy.cn): `uv pip compile` of `requests==2.32.3`
  and `flask` through a cold PyPI proxy resolved 12 packages and cached 12
  `.metadata` files and no distribution; the JSON page carried
  `core-metadata` with the SHA-256 and the HTML page `data-core-metadata`;
  `uv pip install` of the result then worked. A Cargo proxy on
  `https://rsproxy.cn/index/` without `download_url` read `dl` from its
  `config.json`; downloads first failed because rsproxy answers `307` to its
  CDN and Vectra followed no redirects, so checked downloads now follow up to
  three HTTPS hops: `cargo run` of a crate using `itoa` and `cfg-if` then
  built and ran, both crates cached after the `cksum` check
- Repositories file (2026-12-19, release build): a file with an npm proxy
  (exclude and release age), a hosted npm repository, a group of both by name,
  and PyPI, Cargo and Go proxies created all six on the first start and
  changed nothing on the second (startup log). `npm install is-number`
  (including its audit) through the group and `uv pip install six` through the
  PyPI proxy worked. A file whose group names a missing member stopped the
  server with exit code 1 and the entry in the message
- Go improvements (2026-12-18, go 1.25.5, release build, SQLite): 120 unit
  tests pass on SQLite, PostgreSQL and with blobs in S3. Live, with a proxy
  `gopub`, a hosted `gopriv` and a group `goall` (proxy first in the member
  list): `go get github.com/google/uuid` through `/go/gopub/` with
  `GOSUMDB=sum.golang.org` (`go get -x` shows `supported`, lookups and tiles
  through Vectra and no request to `sum.golang.org`, also through the group and
  with an empty `GOPATH`); two versions of `example.com/vectra/hello` made with
  `git archive --prefix` and uploaded with curl (`201`, the same again `409`);
  `go get example.com/vectra/hello@latest` through the group picks v1.1.0 from
  the merged list, `go build` of a program using it and uuid runs, `go list -m
  -versions` shows both; the unnamed `/go/` route still serves the single
  proxy. With authentication on and TLS in front (socat): uploads `401`
  without a token and `201` with a publish token; `go mod download` works with
  the token in `GOPROXY` user info and with `.netrc` once its machine is
  `127.0.0.1:18772` (host alone is not matched); plain HTTP is refused by the
  go command. Found on the way: proxy.golang.org answers `404` to `/sumdb/`,
  so lookups go to sum.golang.org itself, and `supported` must be answered
  locally. Load (50 clients, 20 rounds over 11 cached module files):
  6.2-6.3k req/s on `/go/`, 6.3-6.4k by name, 6.1k through the group, about
  4.7 GiB/s, no errors; the extra name lookup of the unnamed route costs about
  2%.
- S3-compatible storage (2026-12-18, release build, SeaweedFS 4.58 S3 gateway in a
  local container, SQLite catalog): 118 unit tests pass with
  `VECTRA_TEST_S3_BUCKET` (also together with PostgreSQL), including an S3
  storage test of dedup, a 9 MiB multipart upload, streamed and signed-URL
  reads, audit, repair of a lost object and orphan sweep. Live, each client
  cold and warm: `npm install express@4` (67 packages), `uv pip install
  requests`, `cargo fetch` (serde_json, 11 crates) and `go mod download
  github.com/google/uuid` with objects streamed through Vectra and with
  redirects to signed URLs; with authentication on and redirects, npm, uv and
  cargo too. 84-87 objects in the bucket, none on local disk, no temporary
  leftovers, audit clean. A logging proxy in front of the bucket showed cargo
  and uv never send `Authorization` to the signed URL; npm does when the
  bucket has the same host name as Vectra (port ignored) and does not with a
  different host name. Tarball load (50 clients, warm): 16k req/s from disk,
  6.4k req/s streamed from the bucket. Fixed on the way: npm, PyPI and Cargo
  member loops treated a redirect as a failed member.
- PostgreSQL backend (2026-12-18, PostgreSQL 14.11, release build): all 117
  unit tests and the npm CLI end-to-end test pass on PostgreSQL (and on
  SQLite). Live clients on PostgreSQL: `npm install express@4` (67 packages),
  `uv pip install requests` (5 packages), `cargo fetch` of `serde_json`,
  `go mod download github.com/google/uuid` through the proxies; hosted npm
  publish with owners (`403` for a non-owner, `npm owner add`, then publish),
  `uv publish` + yank with reason (uv warned with it), `cargo publish` +
  `cargo yank`; GC and audit clean; backup `501`. An existing SQLite database
  from the previous build opened unchanged (same migration checksums), and a
  SQLite path with spaces, `%`, `?` and `#` works.
  Load (`examples/load.rs`, 500-entry lock file, 50 clients, warm cache,
  three rounds each): SQLite before -> after, tarballs 17.5-18.3k req/s ->
  17.4-18.3k, abbreviated metadata 4.1-4.3k -> 4.3-4.8k; PostgreSQL (in a
  local container behind docker-proxy) tarballs 7.3k req/s with 5 connections,
  11k with 32, metadata 4.7k. Occasional rounds with one ~1.06 s request on
  both builds are TCP SYN retransmits after listen-queue overflows of the
  800 connections the load generator opens at once (`TcpExtListenOverflows`),
  not the server.
- Real npm owner-by-token-id and PyPI yank-reason check on a scratch Vectra
  (2026-12-18, release, npm 11.8.0, uv): `alice` published `livedemo`, `bob`
  got `403`; `npm owner add bob` worked, `npm owner add nobody` got `404`;
  after deleting `alice`'s token and creating a new token named `alice`, its
  publish and `npm owner rm bob` got `403` while `bob` still published.
  `POST .../admin/demo-lib/<wheel>/yank` with body `CVE-2026-0001: broken build`
  set that string as `yanked` (JSON) and `data-yanked` (HTML), and
  `uv pip install` warned `is yanked (reason: "CVE-2026-0001: broken build")`.
- Real PyPI streaming-upload/limit check on a scratch Vectra (release, uv build + twine):
  hosted repo configured with `max_upload_bytes=200`; `twine upload` was rejected
  with `413 Payload Too Large` (file larger than limit). A normal twine upload to
  the same (default-limit) hosted repo succeeded and `uv pip install` installed the package.
- Real npm metadata-rewrite smoke after the no-DOM tarball URL rewrite (scratch release Vectra,
  npm 11.8.0): `npm install is-number@7.0.0` through a proxy npm repo succeeded; package
  metadata tarball URL pointed at local Vectra (`http://127.0.0.1:18200/npm/npmjs/is-number/-/is-number-7.0.0.tgz`).
- Real npm cold-path tee smoke (scratch release Vectra, npm 11.8.0, curl): `npm install is-number@7.0.0`
  succeeded through proxy; interrupted cold tarball download (client aborted mid-stream) did not poison cache —
  subsequent full download returned `200` with complete gzip tarball (`3730` bytes).
- Slow-client check after the cold tarball stream moved to following the
  temporary file (scratch release Vectra, curl, npm CLI e2e): one client read a
  cold `typescript-5.6.3.tgz` (4.2 MB) at 200 KB/s; a second request for the
  same tarball finished in 2.0 s (upstream speed) while the slow one had
  0.6 MB, instead of waiting for it. The slow client finished in 21.6 s; both
  files matched the metadata `shasum`. A client aborted after 1 s on a cold
  `lodash-4.17.21.tgz` still left it cached (next request a hit in 1.5 ms).
- Tarball URL rewrite back on URL parsing (scratch release Vectra, npm CLI
  e2e): `typescript` metadata (16 MB, 3918 versions) served in 2.1 s cold;
  every tarball URL pointed at Vectra and ended in `.tgz`, and the 5.6.3 one
  downloaded with `200`.
- Repository API: create 201, list/get 200, patch 200, delete 204, duplicate 409,
  invalid format 422; the npm proxy picks up a repository created through the API
  and returns 503 after it is deleted
- Tarball absolute URL honors `VECTRA_PUBLIC_URL`, `X-Forwarded-Proto`, `X-Forwarded-Host` and `Host`
- Cache policy from repository config: metadata `Cache-Control` honors
  `client_max_age_seconds`, a 4 KiB cap returns 413, TTL expiry triggers
  revalidation, and an out-of-range TTL is rejected with 422
- npm CLI integration test (`VECTRA_NPM_E2E=1 cargo test --test npm_cli`)
  enables `VECTRA_ADMIN_TOKEN`, installs `left-pad` and a scoped package with a
  repository token from `.npmrc`, validates the 304 ETag path and asserts two
  cached tarballs and blobs
- Auth: anonymous control-plane and npm requests return 401 with
  `WWW-Authenticate: Bearer`; a repository token gets 403 on the control plane
  and 200 on its own data plane; the stored `token_hash` is 64 hex characters
  and differs from the plaintext token
- Restarting without `VECTRA_ADMIN_TOKEN` but with stored tokens keeps
  enforcement on, and the environment token stops working
- GC runtime: after deleting the npm repository, a pass with the default
  3600 s grace pruned the orphaned reference but kept the young blob; a restart
  with grace 0 and a 1 s interval deleted the blob, an uncatalogued object and
  a leftover `.tmp` upload
- GC unit tests cover references, artifacts and npm cache roots, the grace
  window, missing objects, stale reference pruning and crash recovery
- Audit/repair runtime: deleting an unreadable cached tarball object makes audit
  report it as missing; with live cache/reference rows repair leaves the row and
  lists it under `unrepaired`; after removing the owners it prunes the row and
  increments `vectra_storage_repair_actions_total`
- Repair unit tests cover pruning unreferenced missing/corrupt blobs, keeping
  referenced breakage, repointing a wrong `storage_key`, and grace-gated orphan
  and temporary-file sweeps; `/metrics` exposes the audit gauges and counters
- Admin UI runtime: open mode serves `/admin`; creating a token enables auth and
  signs the browser in; without the cookie pages redirect to `/admin/login`;
  a repository token gets 403; repository create/delete and maintenance forms
  work; token plaintext is shown once and never listed again
- Admin UI config editor, live on a release build: `min_release_age_days: 999`
  is refused with the API message and the text kept, `14` saves and the list
  tags the proxy. The client setup shown on the pages, with a repository token
  pasted in, worked as given for `npm install` (`.npmrc`), `uv pip install`
  and `cargo fetch`; `go` refuses credentials over plain `http`, which the page
  now says, and needs Vectra behind https
- The upstream retry test checks that every attempt lands in the latency
  histogram (two `5xx`, one `2xx`); the observability test checks the cache
  counter and histogram are exported
- Failed-credential limit tests: ten bad bearer tokens lock out that /64 even
  for the right token (`429` with `Retry-After`), while credential-free
  requests and other clients pass; windows expire and `0` disables the limit
- Live check: with a limit of 3, the fourth bearer attempt, a valid token and
  the login form all get `429`, `/health` stays `200`
- Admin UI tests cover login guards, form validation errors, token creation and
  session start, repository-token rejection at the guard and at login,
  cross-site form rejection in open mode, maintenance actions, list paging
  and search, and the cookie value codec; the API test checks that `q`
  escapes `LIKE` wildcards and that `total` counts every match
- Full and abbreviated metadata are cached under separate variants and returned
  with the matching `Content-Type`, `Vary: Accept` and a variant `ETag`
- An upstream URL pointing at a literal private address is rejected with 422;
  a hostname that resolves to loopback fails at fetch time with 502;
  `VECTRA_ALLOW_PRIVATE_UPSTREAMS=1` accepts it again
- A tarball URL that changes host, port or carries credentials is rejected with
  502 instead of being fetched
- Resilience runtime with an unreachable upstream and 2 retries: the first two
  requests take ~140–180 ms (attempts plus backoff) and return 502, while the
  request after the circuit opens returns 503 in ~10 ms; after the cooldown a
  half-open probe reaches the upstream again, fails, and reopens the circuit
- Resilience unit tests cover retrying transient 5xx, opening the circuit,
  half-open single-probe semantics, bounded backoff, status classification and
  the concurrency semaphore
- Backup: a snapshot taken while a writer keeps inserting rows opens and passes
  `PRAGMA integrity_check`; the endpoint requires the admin token and returns
  the path, size and hold, and the release endpoint clears the hold. Unit tests
  cover the hold starting, expiring, extending only forward and releasing;
  `/metrics` exposes `vectra_backup_last_success_timestamp_seconds`,
  `vectra_backup_database_bytes` and `vectra_gc_collection_paused`
- Backup runtime: with an npm tarball and two hosted PyPI files in the store,
  `POST /maintenance/backup?hold_seconds=120` returned `integrity: ok` and
  raised `vectra_gc_collection_paused` to `1`. The blob directory was copied
  while held, the hold released, the server stopped, the data directory wiped,
  and the snapshot plus blob copy restored. A fresh `npm ci` (empty npm cache,
  no `node_modules`) and `pip install` from the hosted index then served
  everything from the restored store; audit verified all three objects with no
  missing, corrupt or orphaned files. `vectra backup <dir>` and the admin UI
  buttons produced the same snapshot

## Known limitations and gaps

| Area | Gap |
|---|---|
| Auth | Bearer tokens only: no user accounts, RBAC or OIDC; repository tokens read and publish tokens also publish, each for one repository |
| Cache | Preparing a large npm document holds the document, its rewrite and gzip (two at once at most); proxy files evicted by size (LRU) and idle age; index documents only by idle age, not by size; access times are rounded to the maintenance interval; no shared cache engine across nodes |
| SSRF | IP-based egress filtering only: no allowlist per upstream, no proxy/egress firewall, and the private-address check can be disabled process-wide |
| Resilience | Retries, circuits and concurrency limits are per process and keyed by `host:port`; no cross-node coordination, health checks or request hedging |
| npm | The unnamed `/npm/...` route needs exactly one npm proxy (zero or several yield 503); use `/npm/<repository>/...` for several proxies or a group. `npm audit` offers only the bulk endpoint; `min_release_age_days` exists for npm only |
| Deletion | Repository deletion cascades metadata; blob bytes become collectable only after the grace period, and generic owner types other than `npm_tarball`, `pypi_file`, `cargo_crate` and `go_file` are never reference-pruned |
| Integrity | Repair refetches proxy cache files but cannot restore hosted ones, which are reported as unrepaired; a cached file with the right size but wrong bytes is served until a repair finds it, and repair has to re-hash every catalogued object |
| Backup | The collection hold lives in the running process, so a restart clears it; snapshots are never pruned automatically, and blob bytes are copied by the operator; snapshots are SQLite-only (PostgreSQL: `pg_dump`) |
| S3 storage | Audit downloads every object; GC and audit keep the bucket listing in memory; no move of existing local blobs into a bucket; redirect mode needs clients that can reach the bucket (and, for npm with auth, a bucket host name other than Vectra's); go not checked with authentication |
| PostgreSQL | One node per database: per-key locks, the collection hold, limiters and background workers are per process; no SQLite-to-PostgreSQL data migration; list ordering follows the database collation |
| Protocols | Go hosted has no delete, retraction or `@latest` and checks zips less strictly than the go command, only sum.golang.org is proxied, and authenticated go clients need HTTPS; Cargo hosted has publish and yank but no owners or search API and does not inspect `.crate` contents; PyPI hosted supports upload, yank/unyank (with an optional reason), and admin delete but does not inspect uploaded metadata; the PyPI proxy has no root project list, and the upstream must support PEP 691 JSON |
| Groups | A cold group read queries every proxy member that is not shadowed by a hosted member, and the merged npm/PyPI/Cargo answer is not cached as one row; a package name in a hosted member hides the same name from proxies for every version; deleting a member leaves its id in the config, skipped at read time |
| UI | No user accounts or CSRF tokens; the session cookie carries the admin token and HTMX is not used yet |
| Auth limit | Keyed by the TCP peer or, behind `VECTRA_TRUSTED_PROXIES`, the `X-Forwarded-For` client (RFC 7239 `Forwarded` is not read); kept per process, so a restart resets the counters |
| Tests | npm CLI e2e requires network and runs in CI; the load generator is run by hand, not in CI; no crash-recovery suite |
| Upstreams | HTTPS with a certificate from a public CA only (no custom CA); credentials are `bearer` or `basic` from `VECTRA_UPSTREAM_*` variables, no custom headers |
| Ops | No retention policy or OpenTelemetry; the repositories file does not declare tokens and is applied without a transaction |

## Next steps

The ordered plan, with approach, touch points and done criteria for each
stage, is in [docs/next-steps.md](next-steps.md): several nodes, then the
rest of production and scale.

## Phase map (from `docs/vectra-technical-specification.md`)

| Phase | Scope | Status |
|---|---|---|
| 1 | Core infrastructure (server, router, storage, repos API, auth, metrics, logging, Docker) | Done except a shared cache engine across nodes |
| 2 | npm / PyPI / Go / Cargo ecosystems | Proxies, hosted repositories and groups for all four done |
| 3 | Performance and reliability | Mostly done: coalescing, prepared gzip npm metadata, cache eviction, load generator and a measured run; no cross-node coordination |
| 4 | Management and production hardening | Not started |
| 5 | Maven, OCI, NuGet | Not started |
| 6 | Enterprise (cluster, S3, OIDC, OTel, k8s) | PostgreSQL and S3-compatible storage done; several nodes, OIDC, OTel, k8s not started |

## How to verify

```bash
cargo check --all-targets
cargo test
VECTRA_TEST_POSTGRES_URL=postgres://user:pass@127.0.0.1:5432/scratch cargo test   # the same on PostgreSQL
AWS_ENDPOINT_URL=http://127.0.0.1:9000 AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... \
  VECTRA_TEST_S3_BUCKET=scratch cargo test                                        # blobs in an S3 bucket
cargo clippy --all-targets   # style warnings only, not a gate
```

Load test: `examples/load.rs` replays what CI runners request for one lock
file (the tarballs `npm ci` downloads on linux/x64, or with `--metadata` each
package's abbreviated metadata) from many concurrent clients against a running
server, and prints throughput and latency percentiles:

```bash
cargo run --release --example load -- package-lock.json http://127.0.0.1:8080 <token> --clients 50
cargo run --release --example load -- package-lock.json http://127.0.0.1:8080 <token> --clients 50 --metadata
```

For other formats give a text file with one request path per line instead of
the lock file, and the client's `Accept` with `--accept`. A realistic list comes
from a real install through an empty Vectra: the rows of `pypi_project_cache`,
`pypi_file_cache`, `cargo_index_cache` and `cargo_crate_cache` are what the
client requested (`/pypi/simple/<project>/`, `/pypi/files/<project>/<file>`,
`/cargo/index/<sparse path>`, `/cargo/api/v1/crates/<name>/<version>/download`).

End-to-end npm check: run the `npm-proxy-smoke` skill
(`.opencode/skills/npm-proxy-smoke/scripts/smoke.sh`) or follow the manual steps
in `docs/storage-engine.md` and the npm section of `README.md`.

## Related documents

- `README.md` — run instructions, configuration, npm adapter behavior
- `docs/architecture.md` — runtime components and database policy
- `docs/storage-engine.md` — write/read protocol, audit, crash semantics
- `docs/next-steps.md` — the ordered plan for the remaining work
- `docs/vectra-technical-specification.md` — full specification and roadmap
- `.opencode/README.md` — project agents and skills for coding assistants
