# Vectra

A package registry and CI cache in one Rust binary: proxies, hosted repositories and groups for npm, PyPI, Cargo and Go.

## Included
- Tokio + Axum HTTP server and graceful shutdown
- Modular monolith: API, Data Plane, UI, configuration, state, observability
- Embedded server-rendered dashboard and admin UI; no separate frontend build
- `/health`, database-aware `/ready`, `/metrics`, and initial `/api/v1` routes
- SQLite metadata database using SQLx, WAL mode, foreign keys and automatic migrations; PostgreSQL as an alternative
- Filesystem content-addressed blob storage with streaming SHA-256, atomic publish, deduplication and read-back verification; S3-compatible buckets as an alternative
- SQLite blob catalog and idempotent logical blob references
- Reference-aware garbage collection with a grace period, orphan sweep and crash-safe reconciliation
- Read-only storage audit: verifies catalogued objects and reports missing, corrupt, orphaned and temporary files
- Admin audit/repair endpoints with Prometheus metrics for storage health
- Upstream resilience: bounded retries with jitter, per-host circuit breaker and concurrency limits
- Bearer-token authentication with admin, repository-scoped and publish tokens, expiry and rotation
- npm repositories: a caching proxy plus hosted repositories with `npm publish`
- PyPI (PEP 503 HTML and PEP 691 JSON): a proxy with hash-verified file
  caching and hosted repositories with `twine upload` / `uv publish`
- Cargo sparse registries: a proxy with checksum-verified crate caching and
  hosted repositories with `cargo publish` and `cargo yank`
- Go modules (`GOPROXY` protocol): a proxy that also serves the checksum
  database, and hosted repositories with zip uploads
- Group repositories for npm, PyPI, Cargo and Go: one URL per format, host-first
  resolution and merged package metadata
- Proxy controls: excluded name patterns, credentials for private upstreams,
  `npm audit` without private names, a minimum release age for npm versions
- Repositories declared in a JSON file applied at startup
- Dockerfile and Docker Compose deployment with persistent `/data` volume

**Important:** one Vectra process per database for now (several nodes are the
next stage), and there are no user accounts, RBAC or OIDC: access is by
tokens. See the known limitations in [docs/status.md](docs/status.md).
Storage Engine is an internal service; no unauthenticated generic blob HTTP
endpoint is exposed.

## Project status

See [docs/status.md](docs/status.md) for what is implemented and verified limitations, and [docs/next-steps.md](docs/next-steps.md) for the ordered plan of what is left. Project-specific agents and skills for coding assistants live in [.opencode](.opencode/README.md).

## Database

Vectra uses SQLite by default. No database server or separate container is required.

```bash
VECTRA_DATABASE_PATH=./data/vectra.db cargo run
```

The database directory is created automatically. SQLx migrations run at startup. SQLite is configured with WAL journaling, foreign-key enforcement, NORMAL synchronous mode and a five-second busy timeout. The connection pool is intentionally small because SQLite serializes writers.

Do not put the SQLite database on a shared network filesystem or use one database file from multiple Vectra nodes.

### PostgreSQL

Set `VECTRA_DATABASE_URL` to a PostgreSQL URL (version 14 or later) and Vectra uses it instead of SQLite; the migrations in `migrations/postgres` run at startup against an empty database. Schema options go in the URL, for example `?options=-c%20search_path%3Dvectra`. The pool holds up to 32 connections. The password is masked in logs.

```bash
VECTRA_DATABASE_URL=postgres://vectra:secret@db:5432/vectra cargo run
```

Behaviour is the same on both databases; one set of queries serves both, and the PostgreSQL schema defines the three SQLite functions they use (`strftime`, `julianday`, `json_each`). Differences:

- `POST /api/v1/maintenance/backup` and `vectra backup` take SQLite snapshots only and answer `501` on PostgreSQL: back it up with `pg_dump`.
- There is no migration of an existing SQLite database into PostgreSQL; a proxy cache refills itself, hosted packages must be published again.
- Several Vectra nodes on one PostgreSQL database are not supported yet: per-key locks, the collection hold and the background workers are still per process (see `docs/next-steps.md`).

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
Duplicate names return `409`. A group needs `config.members` (see below).

`GET /api/v1/repositories` and `GET /api/v1/tokens` accept `q` (case-insensitive
substring of the name), `limit` and `offset`. Without `limit` every match is
returned; `total` is always the number of matches across all pages. Deleting a repository cascades to its npm cache
rows and API tokens; orphaned blobs are left for the future garbage collector.

### Repositories from a file

`VECTRA_REPOSITORIES_FILE` names a JSON file applied at every startup, so a
deployment can keep its repositories in version control instead of scripting
the API:

```json
{"repositories": [
  {"name": "npmjs", "format": "npm", "kind": "proxy", "config": {"exclude": ["@company/*"]}},
  {"name": "internal", "format": "npm", "kind": "hosted"},
  {"name": "npm", "format": "npm", "kind": "group", "config": {"members": ["internal", "npmjs"]}}
]}
```

- Each entry has the fields of `POST /api/v1/repositories` and goes through the
  same validation. Group members are repository names of the group's format,
  not ids; groups are applied after the other entries.
- A repository is matched by name: a missing one is created, one whose format,
  kind or config differs is updated, an identical one is left alone. The
  startup log lists what changed.
- Repositories absent from the file are kept, and changes made through the API
  or admin UI stay until the next startup overwrites them for repositories the
  file lists.
- An unreadable file or an invalid entry stops startup with a message naming
  the entry. Entries are applied in order, so those before a failing one are
  already applied.

### Hosted npm

Create a hosted npm repository and publish to it by name:

```bash
curl -X POST http://127.0.0.1:8080/api/v1/repositories \
  -H 'Content-Type: application/json' \
  -d '{"name":"local-npm","format":"npm","kind":"hosted","config":{}}'
```

Configure npm to publish to and install from that repository:

```ini
registry=http://127.0.0.1:8080/npm/local-npm/
//127.0.0.1:8080/npm/local-npm/:_authToken=vct_...
```

`npm publish` stores the tarball as a blob and records the version manifest.
Republishing the same version returns `409`; `dist-tags` from the publish
request are updated. `npm dist-tag add/rm/ls` and `npm deprecate`/undeprecate
are supported; `npm unpublish` is refused (versions are immutable). The
publish body limit defaults to 64 MiB and can be set per hosted repository with
`config.max_publish_bytes` (max 512 MiB). Package owners are tracked per
hosted package: the first publish by a publish/repository token records that
token as owner; further publishes, dist-tag changes, deprecations and
`npm owner` mutations require an owner (or an admin token). Owners are shown by
token name but matched by token id: a new token that reuses a deleted token's
name owns nothing, and `npm owner add <name>` needs an existing token by that
name (`404` otherwise).

### Group repositories

A `group` puts several repositories of one format behind a single URL:

```json
{"name": "all", "format": "npm", "kind": "group", "config": {"members": ["<internal id>", "<npmjs id>"]}}
```

- `config.members` is an ordered list of repository ids of the group's own
  format. Members must exist, must not be groups and must not repeat; the list
  is validated on create and update. The admin UI creates a group from member names and edits the list in place.
- Reads consult hosted members first, then proxy members in the configured
  order. `versions`, `dist-tags` and `time` from every npm member that has the
  package are merged, keeping the first member's value on conflict; PyPI files
  and Cargo index lines are merged the same way, by file name and `vers`, and Go
  `@v/list` by version. A
  package name present in a hosted member is served from hosted members only,
  so a public package cannot shadow a private one with the same name.
- The first member that has a tarball, distribution file, crate or module file
  serves it; a
  member answering `404` is passed over, and other failures are reported only
  when no member could serve.
- Writes are refused with `405`: upload or publish to the hosted member
  directly.
- A token for the group reads through it, so member tokens are not needed. This
  also works around uv sending one credential per host and npm allowing only
  one proxy.
- Deleting a repository that is a member leaves the group working with its
  remaining members; the stale id is skipped.

Address a group by name, exactly like any other repository:
`/npm/<group>/...`, `/pypi/<group>/simple/...`, `/cargo/<group>/index/...`,
`/go/<group>/...`.
Tarball, file, `dl` and `api` links stay below that prefix.

### Names a proxy never fetches

A group stops a public package from shadowing a private one only once the
private name exists in a hosted member. Until the first publish, a request for
`@company/ui` would go to the public registry, where anyone can register it
(dependency confusion). `config.exclude` on a proxy closes that gap:

```json
{"name": "npmjs", "format": "npm", "kind": "proxy", "config": {"exclude": ["@company/*", "company-*"]}}
```

- A name matching a pattern is answered `404` by that proxy without asking the
  upstream or serving what it cached earlier; a group passes over it and serves
  hosted members only.
- `*` matches any run of characters, `/` included; any other character matches
  itself. Matching ignores ASCII case. PyPI names are compared in normalized
  form (`acme_tools` and `acme-tools` are the same), Cargo names treat `-` and
  `_` alike, Go module paths are compared unescaped (`github.com/company/*`),
  and Go checksum lookups for those modules are refused too.
- Only proxy repositories accept `exclude`: up to 256 patterns of 1–256
  characters.

### Upstreams that need credentials

A proxy can front a private registry (GitHub Packages, GitLab, Artifactory,
another Vectra). The credentials stay in the environment; the repository names
the variable:

```json
{"name": "github", "format": "npm", "kind": "proxy",
 "config": {"upstream": {"url": "https://npm.pkg.github.com/", "auth": {"type": "bearer", "env": "VECTRA_UPSTREAM_GITHUB"}}}}
```

- `type` is `bearer` (`Authorization: Bearer <value>`) or `basic` (the variable
  holds `user:password`).
- The variable name must start with `VECTRA_UPSTREAM_`, so an admin token
  cannot be used to send other secrets of the process to a server of its
  holder's choosing. It must be set when the repository is created or changed,
  and is read again on each request (a missing one answers `502`).
- The header goes only to the upstream's own origin (scheme, host and port):
  metadata, index files and downloads on that origin get it; files on another
  host (`files.pythonhosted.org`, a Cargo `download_url` elsewhere, the Go
  checksum database) do not.
- A private upstream on an internal address also needs
  `VECTRA_ALLOW_PRIVATE_UPSTREAMS=true`. Upstreams must use HTTPS with a
  certificate from a public CA (the bundled roots).

## Authentication and API tokens

Authentication is disabled until a credential exists: when
`VECTRA_ADMIN_TOKEN` is unset and the database holds no tokens, every endpoint
is open (the local-development default). Setting `VECTRA_ADMIN_TOKEN` or
creating the first token enables enforcement immediately:

- `Authorization: Bearer <token>` on every control-plane and data-plane request.
  `Authorization: Basic` is accepted too, with the token as the password and
  any user name, for clients that only speak Basic (pip credentials in an index
  URL, the go command's `.netrc`).
- The environment token is a bootstrap admin credential and is not stored.
- `401` responses carry `WWW-Authenticate: Bearer`.

Admin tokens manage repositories and tokens. Repository tokens only read the
data plane of their repository; publish tokens read it and publish to it
(hosted repositories). Both get `403` from the control plane. Only a
SHA-256 hash of each token is stored, so a token value is shown once at
creation.

| Method | Path | Result |
|---|---|---|
| `GET` | `/api/v1/tokens` | `{items, total}` without token values (`expires_at`, `last_used_at` included) |
| `POST` | `/api/v1/tokens` | `201` with the plaintext `token` |
| `POST` | `/api/v1/tokens/{id}/rotate` | `200` with a new plaintext `token` (old secret invalidated) |
| `DELETE` | `/api/v1/tokens/{id}` | `204` or `404` |

```json
{"name": "ci", "scope": "admin"}
{"name": "npm-reader", "scope": "repository", "repository_id": "<repo id>"}
{"name": "ci-publisher", "scope": "publish", "repository_id": "<repo id>"}
{"name": "temp-ci", "scope": "publish", "repository_id": "<repo id>", "expires_at": "2026-12-31T23:59:59Z"}
```

`expires_at` accepts an RFC 3339 timestamp (e.g. `2026-12-31T23:59:59Z`; offsets are converted to UTC) or `YYYY-MM-DD` (end of day UTC); anything else is rejected with `422`. Expired tokens are rejected with `401`. `last_used_at` is recorded in batches (updated on maintenance/access flush), so it may lag slightly.

Point npm at a repository token through `.npmrc`:

```ini
registry=http://127.0.0.1:8080/npm/
//127.0.0.1:8080/npm/:_authToken=vct_...
```

Deleting the last token keeps enforcement on for the current process; clear
stored tokens and unset `VECTRA_ADMIN_TOKEN` to return to open mode.

## Admin UI

`/admin` is a server-rendered management interface with no frontend build:
dashboard counters, repository create/delete, API token create/rotate/delete, and
maintenance buttons for garbage collection, audit and repair. The repository and
token lists are searchable by name and paged 50 rows at a time. Each repository
has a detail page (`/admin/repositories/{id}`) showing its stored contents:
hosted npm/PyPI packages and Cargo versions, or cached proxy files, crates,
tarballs and module paths, with search and pagination. Group repositories show
their members (editable) and have no stored contents of their own.

The detail page also shows the upstream a proxy fetches from (the default
included), ready-to-paste client setup for the repository (`.npmrc`, `pip`/`uv`
index URL, `GOPROXY`, `~/.cargo/config.toml`; with `vct_...` in place of a
token when authentication is on), and the repository `config` as JSON in an
editor. Saving it goes through the same validation as
`PATCH /api/v1/repositories/{id}`; a rejected config stays in the editor with
the error. The repository list marks proxies that use `exclude`, upstream
`auth` or a minimum release age. A repositories file still wins at the next
startup for the repositories it lists.

When authentication is enabled, `/admin/login` exchanges an admin token for an
HttpOnly, `SameSite=Strict` cookie scoped to `/admin` and valid for 12 hours.
`Authorization: Bearer` still works for scripts. The token form defaults to the
`repository` scope. Creating an admin token from
the UI signs the browser in automatically; repository-scoped tokens get `403`.
The cookie is marked `Secure` when Vectra is reached over HTTPS: `VECTRA_PUBLIC_URL` starts with `https://`, or `X-Forwarded-Proto: https` is present.

CSRF protection comes from the SameSite cookie and, also in open mode, from
rejecting browser `POST`s whose `Sec-Fetch-Site` is not `same-origin`. There
are no user accounts or CSRF tokens yet, and the session cookie stores the
admin token itself. A revoked or expired session gets the sign-in page with
`401` and the cookie cleared.

### Failed-credential limit

Every request that presents a credential (a bearer header, the admin session
cookie or the login form) and gets `401` counts as a failure of its client
address. After `VECTRA_AUTH_FAILURE_LIMIT` failures (default `10`, `0`
disables) within a minute, that client's credentialed requests get `429` with
`Retry-After` until the minute ends, even with a valid token. Requests without
a credential, such as `/health` and `/metrics`, are never refused. IPv6 clients
are counted per /64. The address is the TCP peer, or, behind a proxy listed
in `VECTRA_TRUSTED_PROXIES`, the client named by `X-Forwarded-For` (see
[Behind a reverse proxy](#behind-a-reverse-proxy)).

### Behind a reverse proxy

CI runners usually reach Vectra through nginx, a load balancer or an ingress
that terminates TLS. Two settings make that work:

- `VECTRA_PUBLIC_URL=https://vectra.example.com` fixes the origin of every link
  Vectra hands out (npm tarballs, PyPI files, Cargo `dl` and `api`), whatever
  `Host` the proxy forwards. Vectra must be served from the root of that host;
  a path prefix is rejected at startup. Without it the origin comes from
  `X-Forwarded-Proto`, `X-Forwarded-Host` and `Host`, which any client may set,
  but they only shape that client's own links.
- `VECTRA_TRUSTED_PROXIES=10.0.0.0/8,fd00::/8` lists the proxies (addresses or
  CIDR ranges). For a request from one of them the client is the nearest
  `X-Forwarded-For` hop that is not a trusted proxy, so each runner gets its own
  failed-credential budget. Entries to the left of that hop are ignored because
  a client could forge them, and requests from other peers never use the header.
  Without the setting all clients behind a proxy share one budget, and one
  runner with a wrong token can lock out the rest for a minute.

An invalid value in either variable stops the server at startup.

```nginx
location / {
    proxy_pass http://vectra:8080;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    client_max_body_size 128m;   # PyPI uploads up to 100 MiB, crates up to 32 MiB
    proxy_buffering off;         # stream large tarballs
}
```

## Storage Engine

The filesystem backend stores immutable objects under `VECTRA_STORAGE_PATH/sha256/<2>/<2>/<digest>` and incomplete uploads under `.tmp`. Uploads are streamed in 256 KiB chunks, hashed with SHA-256, fsynced, atomically published with a same-filesystem hard link, and verified before catalog registration. SQLite stores blob metadata and logical references, not artifact bytes. See [docs/storage-engine.md](docs/storage-engine.md).

### S3-compatible storage

Set `VECTRA_S3_BUCKET` and blob objects go to that bucket instead, under the same keys (`sha256/<2>/<2>/<digest>`, after `VECTRA_S3_PREFIX/` when set); `VECTRA_STORAGE_PATH` then only holds temporary files. Endpoint, region and credentials come from the standard variables: `AWS_ENDPOINT_URL` (for MinIO, SeaweedFS, Ceph and other non-AWS servers; an `http://` endpoint is allowed), `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` (or the usual AWS credential sources). Requests use path-style URLs unless `AWS_VIRTUAL_HOSTED_STYLE_REQUEST=true`. The bucket must exist; Vectra checks that it can reach it at startup and exits otherwise.

```bash
AWS_ENDPOINT_URL=http://minio:9000 AWS_ACCESS_KEY_ID=vectra AWS_SECRET_ACCESS_KEY=... \
VECTRA_S3_BUCKET=vectra VECTRA_S3_PREFIX=prod cargo run
```

- Writes still go to a local temporary file first (hashing, and cold npm tarballs streamed to the waiting client), then up to the bucket: one `PUT` up to 8 MiB, a multipart upload above. The catalog row is written only after the object's size in the bucket matches; an object of that digest already there is not uploaded again.
- Downloads stream from the bucket through Vectra. With `VECTRA_S3_REDIRECT_SECONDS=<n>` Vectra answers `302` to a URL signed for `n` seconds instead, so the bytes go from the bucket to the client directly; the clients must be able to reach the endpoint. npm keeps sending its `Authorization` header after a redirect to the same host name (it ignores the port), which S3 rejects next to a signed URL: give the bucket endpoint a different host name than Vectra. cargo and pip/uv drop the header; go was checked only without authentication.
- Garbage collection, audit and repair list the bucket (`sha256/` under the prefix) instead of the directory; audit downloads every object to hash it.
- Existing local blobs are not moved into a bucket.

Blobs stay alive while any `blob_references`, `artifacts`, `npm_tarball_cache`, `pypi_file_cache`, `cargo_crate_cache`, `go_file_cache`, `cargo_hosted_versions` or `pypi_hosted_files` row owns them. The background collector runs at startup and then every `VECTRA_GC_INTERVAL_SECONDS`; it removes a blob only when it is unreferenced and older than `VECTRA_GC_GRACE_SECONDS`. The grace window protects a freshly written object whose owner row has not landed yet.

Garbage collection is crash-safe: the blob row is deleted first, then the file, so a crash never leaves a catalogued object that cannot be downloaded. Files that lost their row, leftover `.tmp` uploads and `npm_tarball`, `pypi_file`, `cargo_crate` and `go_file` references whose cache row vanished are reconciled on the next pass. Admins can trigger a pass synchronously with `POST /api/v1/maintenance/gc`, which returns the counters (pruned references, deleted blobs and objects, swept orphans, removed temporary files, failures).

### Proxy cache eviction

Proxy caches can be kept within a size and an idle age. Each maintenance pass
(the same worker and interval as garbage collection) runs eviction first:

- `VECTRA_CACHE_MAX_IDLE_DAYS`: cached proxy files not served for that many
  days are dropped, and so are cached index documents (npm metadata, PyPI
  project pages, Cargo index files, Go lists) that were not refreshed for
  that long.
- `VECTRA_CACHE_MAX_BYTES` (for example `50GiB`): least recently served proxy
  files are dropped until the rest fits. A file larger than the cap on its
  own is dropped too.

Only files held by a proxy cache count and can go; a file that a hosted
package, an artifact or another reference also owns is kept and not counted.
Eviction drops cache rows, and the garbage collector then deletes the bytes, so
files younger than `VECTRA_GC_GRACE_SECONDS` stay until the grace period ends.
An evicted file is fetched from the upstream again on its next request.
Serving a file records its use in memory; the times are written to
`blobs.last_accessed_at` at the next pass, so they are rounded to the interval
and lost if the process crashes. `POST /api/v1/maintenance/evict` (and the
admin UI) runs eviction and collection at once and returns both reports.
`vectra_proxy_cache_bytes` is the cache size after the latest pass and
`vectra_proxy_cache_evicted_bytes_total` counts released bytes.

Storage integrity is checked with `POST /api/v1/maintenance/audit`, which hashes every catalogued object and returns missing, corrupt, orphaned and temporary files. `POST /api/v1/maintenance/repair` runs the same scan and repairs what is safe: a wrong `storage_key` is repointed when the expected object verifies, and an unreferenced broken blob loses its catalog row and file. A broken file that only a proxy cache holds is dropped from the cache and fetched again on its next request. Broken blobs of hosted packages are listed in `unrepaired` and left untouched, because their bytes cannot be fetched again. Without a repair, a cached file that is missing or has the wrong size is fetched again when it is requested; one with the right size but wrong bytes is only found by the scan. Orphan files and `.tmp` leftovers are removed only after `VECTRA_GC_GRACE_SECONDS`. Both endpoints are admin-only.

The last audit/repair publishes `vectra_storage_audit_objects{state=...}` (verified, missing, corrupt, orphan, temporary), `vectra_storage_audit_last_run_timestamp_seconds` and the repair counter `vectra_storage_repair_actions_total{action=...}` on `/metrics`.

### Backup and restore

`POST /api/v1/maintenance/backup` (admin-only) writes a consistent copy of the database with SQLite's `VACUUM INTO` into `VECTRA_BACKUP_PATH`, then opens the copy and runs `PRAGMA integrity_check` before returning it. Blob bytes are immutable and are copied separately. Because that copy takes time, a snapshot pauses garbage collection for `VECTRA_BACKUP_HOLD_SECONDS` (by default the `VECTRA_GC_GRACE_SECONDS` value); `POST /api/v1/maintenance/backup/release` ends the hold early. The hold lives in memory, so a restart clears it, and the admin UI shows the remaining time.

```bash
# Snapshot, copy the blobs, then release the hold.
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8080/api/v1/maintenance/backup
rsync -a /data/blobs/ /backup/blobs/
curl -X POST -H "Authorization: Bearer $TOKEN" \
  http://localhost:8080/api/v1/maintenance/backup/release

# Or from a shell, without the HTTP API (configuration still comes from the
# environment):
vectra backup /backup
```

Restore: stop Vectra, put the snapshot database and the blob directory back, start Vectra, and run `POST /api/v1/maintenance/audit`. Missing proxy cache objects heal on their next request; a missing hosted blob is real loss and the audit reports it. The latest snapshot size, time and hold state are exported as `vectra_backup_database_bytes`, `vectra_backup_last_success_timestamp_seconds` and `vectra_gc_collection_paused` on `/metrics`.

Proxy traffic is exported too. `vectra_proxy_cache_requests_total{format,kind,result}`
counts how index and file lookups (`npm` metadata and tarballs; `pypi`,
`cargo` and `go` index and files) were answered: `hit` (fresh cache),
`miss` (fetched and stored), `revalidated` (upstream `304`) or `stale` (expired
entry served after an upstream failure); lookups that end in an error are not
counted. `vectra_upstream_request_duration_seconds{upstream,outcome}` is a
histogram of time to response headers for every upstream attempt, retries
included, labelled by `host:port` and `2xx`/`3xx`/`4xx`/`5xx`/`error`.

## Run locally

Requires stable Rust.

```bash
cargo run
```

Open http://localhost:8080. Check `/health`, `/ready`, `/metrics`, and `/api/v1/repositories`.

## Docker

```bash
docker build -t vectra .
cp .env.example vectra.env        # set VECTRA_ADMIN_TOKEN at least
docker run -d --name vectra -p 8080:8080 -v vectra-data:/data --env-file vectra.env vectra
```

Or with Compose (reads `VECTRA_ADMIN_TOKEN`, `VECTRA_PUBLIC_URL` and the
other variables it lists from the environment or a `.env` next to it):

```bash
docker compose -f deployments/compose/docker-compose.yml up --build
```

The `/data` volume holds the SQLite database, the blobs and the backups. The
image sets the paths, host and port for it; everything else is an environment
variable from the [configuration table](#configuration), and `.env.example`
lists them all with their defaults (its relative `./data/...` paths resolve
to the same `/data` locations inside the container). The container runs as an unprivileged user and
reports its health with `vectra healthcheck` (a request to `/ready`).

## Release binaries

Pushing a tag `vX.Y.Z` that matches the version in `Cargo.toml` runs
`.github/workflows/release.yml`: tests, a release build for Linux x86_64
(glibc 2.35 or newer: Debian 12, Ubuntu 22.04, RHEL 9 and later; SQLite and
TLS are built in) and a GitHub release with
`vectra-X.Y.Z-x86_64-unknown-linux-gnu.tar.gz` and its SHA-256. A manual run of
the workflow keeps the archive as a workflow artifact instead. `vectra
--version` prints the version, and `/health` reports it.

## Configuration

| Variable | Default | Description |
|---|---|---|
| `VECTRA_HOST` | `0.0.0.0` | HTTP bind address |
| `VECTRA_PORT` | `8080` | HTTP port |
| `VECTRA_STORAGE_PATH` | `./data/blobs` | Blob storage directory (temporary files only with S3) |
| `VECTRA_S3_BUCKET` | unset | Store blob objects in this S3-compatible bucket; see [S3-compatible storage](#s3-compatible-storage) |
| `VECTRA_S3_PREFIX` | empty | Key prefix inside the bucket |
| `VECTRA_S3_REDIRECT_SECONDS` | `0` | Answer downloads with a redirect to a URL signed for this long; `0` streams through Vectra |
| `VECTRA_DATABASE_PATH` | `./data/vectra.db` | SQLite database file |
| `VECTRA_DATABASE_URL` | unset | `postgres://user:password@host:5432/db` to use PostgreSQL instead of SQLite |
| `VECTRA_ALLOW_PRIVATE_UPSTREAMS` | unset | Allow upstreams on private/loopback addresses (internal registries only) |
| `VECTRA_ADMIN_TOKEN` | unset | Bootstrap admin bearer token; enables authentication when set |
| `VECTRA_REPOSITORIES_FILE` | unset | JSON file of repositories created or updated at startup; see [Repositories from a file](#repositories-from-a-file) |
| `VECTRA_UPSTREAM_*` | unset | Upstream credentials named by `upstream.auth.env`; see [Upstreams that need credentials](#upstreams-that-need-credentials) |
| `VECTRA_GC_ENABLED` | `true` | Run the background garbage-collection worker |
| `VECTRA_GC_GRACE_SECONDS` | `3600` | Age before an unreferenced object may be deleted |
| `VECTRA_GC_INTERVAL_SECONDS` | `3600` | Delay between background maintenance passes (eviction, then collection) |
| `VECTRA_BACKUP_PATH` | `./data/backups` | Directory for database snapshots taken by the API and the CLI |
| `VECTRA_BACKUP_HOLD_SECONDS` | `VECTRA_GC_GRACE_SECONDS` | How long a snapshot pauses garbage collection; `0` disables the hold |
| `VECTRA_CACHE_MAX_BYTES` | `0` | Cap on proxy cache files, e.g. `50GiB` or `512M` (binary units); `0` means no cap |
| `VECTRA_CACHE_MAX_IDLE_DAYS` | `0` | Drop proxy cache files and index documents unused for this many days; `0` keeps them |
| `VECTRA_METADATA_TTL_SECONDS` | `300` | Default `metadata_ttl_seconds` for repositories |
| `VECTRA_METADATA_MAX_BYTES` | `64MiB` | Default `metadata_max_bytes` for repositories |
| `VECTRA_CLIENT_MAX_AGE_SECONDS` | `60` | Default `client_max_age_seconds` for repositories |
| `VECTRA_STALE_ON_ERROR` | `true` | Default `stale_on_error` for repositories |
| `VECTRA_STALE_WHILE_REVALIDATE_SECONDS` | `86400` | Default `stale_while_revalidate_seconds` for repositories |
| `VECTRA_PREPARED_CACHE_BYTES` | `256MiB` | Memory for npm metadata kept ready to send |
| `VECTRA_UPSTREAM_CONCURRENCY` | `32` | Concurrent requests per upstream `host:port` |
| `VECTRA_UPSTREAM_RETRIES` | `2` | Extra attempts for transient upstream failures |
| `VECTRA_UPSTREAM_RETRY_BASE_MS` | `100` | Base delay for exponential retry backoff |
| `VECTRA_UPSTREAM_CIRCUIT_THRESHOLD` | `5` | Consecutive failed requests before the circuit opens |
| `VECTRA_UPSTREAM_CIRCUIT_COOLDOWN_SECONDS` | `30` | Open period before one half-open probe is allowed |
| `VECTRA_AUTH_FAILURE_LIMIT` | `10` | Failed credentials per client per minute before `429`; `0` disables |
| `VECTRA_PUBLIC_URL` | unset | Origin for every link Vectra hands out, e.g. `https://vectra.example.com` |
| `VECTRA_TRUSTED_PROXIES` | unset | Comma-separated proxy addresses or CIDR ranges whose `X-Forwarded-For` is read |
| `VECTRA_SHUTDOWN_TIMEOUT_SECONDS` | `5` | Seconds to wait for in-flight requests after `Ctrl-C`/`SIGTERM`; `0` waits without a limit |
| `RUST_LOG` | `info` | Logging filter |

Per hosted repository (`config` JSON): `max_publish_bytes` sets the npm/cargo publish body limit (defaults 64 MiB / 32 MiB, max 512 MiB); `max_upload_bytes` sets the PyPI upload limit (default 100 MiB, max 512 MiB).

## Layout

```text
src/{main,config,state,api,auth,backup,data_plane,pypi,pypi_hosted,cargo,cargo_hosted,go,net,upstream,storage,maintenance,cache,observability,ui}.rs
migrations/{0001_initial,0002_blob_references,0003_npm_proxy_cache,0004_npm_metadata_variants,0005_auth_tokens,0006_pypi_proxy_cache,0007_cargo_proxy_cache,0008_go_proxy_cache,0009_publishing,0010_pypi_hosted,0011_blob_access}.sql
deployments/compose/docker-compose.yml
docs/{status,architecture,storage-engine,vectra-technical-specification}.md
tests/npm_cli.rs
.github/workflows/ci.yml
.opencode/{agents,skills}
```

## Next implementation steps

See [docs/next-steps.md](docs/next-steps.md): group repositories, npm
publishing, then smaller CI items and production work.

## Tests

```bash
cargo test
VECTRA_NPM_E2E=1 cargo test --test npm_cli -- --nocapture
```

The first command runs unit tests and skips the gated npm end-to-end test. The
second needs `npm` and network access to `registry.npmjs.org`; it starts the
server on a random port, creates a repository through the API, installs
packages through the proxy and verifies the blob cache. CI runs it on Node 22.

## npm Proxy

The npm endpoint supports package metadata reads and tarball downloads for a proxy repository. `/npm/...` addresses the single proxy; every npm repository (proxy or group) is also reachable by name at `/npm/<repository>/...`, and a scoped `@scope/name` or a `-/` tarball path can never be mistaken for a repository name. Publishing goes to hosted repositories (see [Hosted npm](#hosted-npm)). Repository `config` may contain `{"upstream":{"url":"https://registry.npmjs.org"}}` (or `{"upstream_url":"https://registry.npmjs.org"}`). If no upstream is configured, the public npm registry is used. Non-HTTPS upstreams and upstreams on private or loopback addresses are rejected, redirects are disabled, and tarball URLs must use the configured upstream host and port.

Metadata is cached per `Accept` representation (default, full, abbreviated) with upstream `ETag` / `Last-Modified` revalidation. Each response carries `Vary: Accept` and a variant-specific `ETag`. Stale metadata is served when the upstream is unavailable or returns a server error. Concurrent misses for the same metadata or tarball key are coalesced with per-key locks. Client metadata responses include a Vectra-generated `ETag` and support `If-None-Match`. Upstream metadata is requested gzip-compressed (the size cap applies to the decoded document), and clients that send `Accept-Encoding: gzip` get it compressed with `Vary: Accept, Accept-Encoding` and a per-encoding `ETag`: `next`'s abbreviated document is 2 MB instead of 26 MB. Documents ready to send (tarball URLs rewritten, `ETag`, gzip copy) are kept in memory, up to 256 MiB oldest-first, while their cache row is fresh, so a hit does not re-parse or re-compress the document. Tarballs are streamed into the content-addressed Storage Engine and reused on subsequent requests. A tarball that is not cached yet is requested at its standard upstream address (`<package>/-/<file>.tgz`) without loading the package document; the document is loaded only when the upstream does not have the file there, or when the repository sets `min_release_age_days`. Before a tarball enters the cache its bytes are compared with the published checksum (`dist.integrity`, else `dist.shasum`), read from the small document of that version while the tarball downloads; one that differs is not cached. If the upstream has no such document the file is cached unchecked. The client receives the bytes as they arrive and does its own check. Scoped package names are supported. Only `GET` and `HEAD` are accepted.

Upstream requests go through a dedicated DNS resolver that drops private, loopback, link-local, multicast and documentation addresses, and validates the addresses returned to the connector, which blocks DNS rebinding. Tarball URLs from metadata are accepted only when they use HTTPS, the configured upstream host and port, and no embedded credentials. Set `VECTRA_ALLOW_PRIVATE_UPSTREAMS=1` to relax the address policy when proxying an internal registry.

Every outbound request (metadata and tarball) is wrapped by the resilience layer. A download (npm, PyPI, Cargo, Go) whose connection breaks, or stays silent for 15 seconds, is continued from the last byte with a `Range` request, so the client sees one complete response; this needs an upstream that sends a strong `ETag` and `Content-Length` and answers `206`, and stops after five attempts in a row that bring less than 1 MiB. An index document cut short is requested again, up to three times in all; then a stale copy is served if there is one. A document that cannot be written to the database (disk full, locked) is still served. With less than 64 MiB of free disk space an npm tarball that is not cached yet is passed through without caching. Transient transport errors and `408`, `429`, `500`, `502`, `503` and `504` responses are retried with exponential backoff and jitter; `Retry-After` is honoured up to 10 seconds. A `host:port` gets one circuit breaker: after `VECTRA_UPSTREAM_CIRCUIT_THRESHOLD` consecutive failed requests the circuit opens for the cooldown, requests fail fast, and a single half-open probe decides whether to close it again. Concurrency is bounded per `host:port` with `VECTRA_UPSTREAM_CONCURRENCY` permits. While a circuit is open, metadata and tarball requests return `503` (or stale cached metadata when enabled) instead of hammering the upstream.

Tarball URLs in metadata are rewritten to absolute URLs pointing at Vectra. The origin is `VECTRA_PUBLIC_URL` when set, otherwise taken from `X-Forwarded-Proto` (default `http`) and `X-Forwarded-Host` or `Host`; see [Behind a reverse proxy](#behind-a-reverse-proxy).

`npm audit`, and the audit `npm install` runs by default, work through any npm
proxy or group: `POST .../-/npm/v1/security/advisories/bulk` is forwarded,
uncached, to the upstream of the repository (for a group, its first proxy
member), with that proxy's credentials. Before it leaves, every name published
to any hosted npm repository of this Vectra and every name the proxy excludes
is removed, so private package names do not reach the public registry; a
request with only such names is answered `{}` locally. The legacy quick-audit
endpoint (which sends the whole dependency tree) answers `404`, as does a
repository with no proxy behind it. The request may be up to 16 MiB after gzip
decoding.

### Warming the cache from a lock file

A `HEAD` request for a tarball that is not cached makes Vectra download, check
and store it without sending it to the client. Run this where the lock file
changes (a merge to the main branch, a nightly job), so CI runs find every
tarball cached. It needs `jq` 1.6+ and `curl` 7.66+; files already cached cost
next to nothing.

```bash
REGISTRY=http://127.0.0.1:8080/npm/npmjs   # the repository or group CI installs from
TOKEN=vct_...                              # any value when authentication is off

jq -r --arg registry "$REGISTRY" '
  .packages | to_entries[] | select(.value.resolved // "" | test("^https?://.*[.]tgz$"))
  | select((.value.os // ["linux"] | index("linux")) and (.value.cpu // ["x64"] | index("x64")))
  | (.value.name // (.key | sub(".*node_modules/"; ""))) as $name
  | "url = \"\($registry)/\($name)/-/\(.value.resolved | sub(".*/"; ""))\"\noutput = \"/dev/null\""
' package-lock.json |
  curl --config - --header "Authorization: Bearer $TOKEN" \
    --head --fail --silent --show-error --parallel --parallel-max 16
```

Change `linux` and `x64` for other runners. A tarball that could not be fetched
prints an error and the rest are still fetched. Lock files of version 2 and 3
(npm 7 and later) are supported.

### Minimum release age

Most malicious npm releases are found and pulled within days. An npm proxy can
keep new versions away from its clients until they have aged:

```json
{"name": "npmjs", "format": "npm", "kind": "proxy", "config": {"min_release_age_days": 3, "min_release_age_allow": ["@company/*"]}}
```

- Versions published less than that many days ago (1–365), and versions
  without a publish time in `time`, are removed from the package document. A
  dist-tag pointing at a removed version is dropped, except `latest`, which
  moves to the highest remaining release below it by version number (not the
  most recent one: a backport such as node-fetch 2.6.x published after 3.0.0
  would be a major downgrade), and to a prerelease only if no release is left. Through a group the filter applies to that
  proxy's versions; hosted packages are never filtered.
- Only the full document has publish times, so this proxy always fetches and
  caches the full document, whatever the client asks for, and serves it to
  abbreviated requests too. It is larger (`next`: 31.7 MB instead of 26 MB)
  and is filtered as a JSON tree when the prepared document is rebuilt, once
  per TTL: a cold `next` took the server to 291 MB peak memory against 117 MB
  without the filter. Filtering shares the limit on concurrent preparations.
- A held-back version's tarball is not fetched (`404`), so a lock file bumped
  to a fresh release cannot pull it either. A tarball already in the cache is
  still served.
- `min_release_age_allow` exempts packages from the filter: `"@company/*"`
  or `"esbuild"` keeps every version of matching packages, `"esbuild@0.25.1"`
  or `"typescript@7.1.*"` keeps just matching versions however recent (an
  urgent fix). `*` works in both parts and matches prereleases too
  (`7.1.*` covers `7.1.1-rc`). Up to 256 entries; only with
  `min_release_age_days`.
- Compared with Verdaccio's `package-filter` (`minAgeDays`, `allow`): the
  same removal and tag cleanup, the same tarball rule; but versions without a
  publish time are hidden here (Verdaccio serves the whole document
  unfiltered when one is missing), only proxied packages are filtered (hosted
  ones never are), allow entries take name and version globs rather than
  semver ranges, and there is no `dateThreshold`.

### Cache policy

The repository `config.cache` object tunes the metadata cache. Each field it
leaves out takes the server default from the `VECTRA_METADATA_*`,
`VECTRA_CLIENT_MAX_AGE_SECONDS`, `VECTRA_STALE_ON_ERROR` and
`VECTRA_STALE_WHILE_REVALIDATE_SECONDS` variables, clamped
to the same bounds:

| Field | Default | Bounds |
|---|---|---|
| `metadata_ttl_seconds` | `300` | 0–86400 |
| `metadata_max_bytes` | `67108864` (64 MiB) | 1024–268435456 (256 MiB) |
| `client_max_age_seconds` | `60` | 0–31536000 |
| `stale_on_error` | `true` | boolean |
| `stale_while_revalidate_seconds` | `86400` | 0–2592000 (30 days) |

An index document (npm metadata, PyPI project page, Cargo sparse index file,
Go list) that expired less than `stale_while_revalidate_seconds` ago is
answered at once from the cache while one background task per document
revalidates it, so clients that walk a dependency graph do not wait for the
upstream level by level; `0` makes every expired document wait for its
revalidation. Metrics count these answers as `result="stale_revalidating"`.
Stale metadata is served after a transport failure or a 5xx response only when `stale_on_error` is enabled. With it, a document older than `stale_while_revalidate_seconds` waits at most 3 seconds for the upstream, then the stale copy is served and the refresh goes on in the background; for the next 30 seconds other expired documents of that format do not wait at all. Values are clamped when read from storage and rejected by the repository API when out of range. Tarball responses stay immutable (`max-age=31536000`) because their blob digest cannot change. Size and idle limits for cached files are described under [Proxy cache eviction](#proxy-cache-eviction).

This is still not production-complete: the SSRF policy is IP-based without a per-upstream allowlist, resilience state is per process, and upstream tarball host policy is intentionally restrictive. Run `cargo check` and `cargo test` in an environment with stable Rust before deployment.

## PyPI repositories (proxy and hosted)

`/pypi/simple/<project>/` serves the simple index for the single PyPI proxy
repository, and `/pypi/files/<project>/<filename>` serves distribution files.
Every PyPI repository, proxy, hosted or group, is also reachable by name at
`/pypi/<repository>/simple/<project>/` and `/pypi/<repository>/files/...`:

```bash
pip install --index-url http://127.0.0.1:8080/pypi/simple/ requests
uv pip install --index-url http://127.0.0.1:8080/pypi/simple/ requests
```

Without configuration the upstream is `https://pypi.org/simple/` with files
from `files.pythonhosted.org`. For another index set
`{"upstream":{"url":"https://mirror.example/simple/","file_hosts":["files.mirror.example"]}}`;
files are accepted from the index host and port or a listed host on port 443,
over HTTPS and without credentials. The same address policy, resilience layer
and `config.cache` settings as npm apply.

- The upstream must speak PEP 691 JSON (`application/vnd.pypi.simple.v1+json`);
  the document is cached as is and revalidated with `ETag` / `Last-Modified`.
- Clients get PEP 691 JSON when their `Accept` lists it (pip and uv do) and a
  PEP 503 HTML page otherwise, with `#sha256=` fragments,
  `data-requires-python` and `data-yanked`. Proxy pages are kept ready to
  send in memory (the same budget as npm documents) while the cached document
  is fresh, gzip-compressed for clients that accept it (`pydantic-core`: 955 KB
  instead of 10 MB), with `Vary: Accept, Accept-Encoding` and a per-encoding
  `ETag`.
- Names are normalized per PEP 503; any other spelling, or a missing trailing
  slash, gets `301` to the canonical URL.
- File URLs point at Vectra. A file is cached only when its SHA-256 matches
  the hash on the project page; a mismatch returns `502` and the bytes are
  left for garbage collection.
- PEP 658 metadata files are proxied: a file whose upstream entry declares
  its metadata (`core-metadata`, or the older `dist-info-metadata`) is listed
  with both keys in JSON and `data-core-metadata` / `data-dist-info-metadata`
  in HTML, and `<file>.metadata` is fetched from next to the file upstream,
  checked against the declared SHA-256 and cached like a file. Resolvers then
  read dependencies without downloading wheels: `uv pip compile` of
  `requests` and `flask` through a cold proxy fetched 12 metadata files and no
  wheel. Hosted files declare no metadata. There is no root `/pypi/simple/`
  listing.
- Every PyPI repository is also reachable by name at `/pypi/<repository>/simple/`;
  the names `simple` and `files` are reserved.

### Hosted PyPI repositories

A repository with `"format": "pypi", "kind": "hosted"` stores uploaded files.
Uploading needs an admin token or a `publish` token for the repository, sent
as the password with any user name:

```bash
twine upload --repository-url http://127.0.0.1:8080/pypi/internal/ -u __token__ -p vct_... dist/*
UV_PUBLISH_TOKEN=vct_... uv publish --publish-url http://127.0.0.1:8080/pypi/internal/ \
  --check-url http://__token__:vct_...@127.0.0.1:8080/pypi/internal/simple/ dist/*
pip install --index-url http://__token__:vct_...@127.0.0.1:8080/pypi/internal/simple/ vectra-demo
```

- Uploads use the legacy upload API (`POST` multipart, `:action=file_upload`).
  The file name must be a wheel, `.tar.gz` or `.zip` of the named project; a
  `sha256_digest` that does not match the file is rejected with `400`.
- Files are immutable: uploading a file name twice returns `409`. `uv publish
  --check-url` skips files already present; twine's `--skip-existing` only
  works against pypi.org.
- Project pages list the files with their SHA-256 and `requires-python`.
  Admins can yank/unyank a file (PEP 592, sets `yanked` in the simple index;
  the request body, if any, is the reason: plain text, up to 1 KiB) or delete it:
  `POST /pypi/<repo>/admin/<project>/<filename>/yank`,
  `POST /pypi/<repo>/admin/<project>/<filename>/unyank`,
  `DELETE /pypi/<repo>/admin/<project>/<filename>` (admin token required).
  The uploaded metadata is not checked against the file contents.
- Uploads are streamed to blob storage and limited per request (default 100 MiB, configurable per repo via `max_upload_bytes`, max 512 MiB).
- Dependencies that live on PyPI need the proxy as a second index. Put the
  hosted repository and a PyPI proxy in one `group` repository and use the
  group's URL: one token reads both, which also avoids uv's one-credential-
  per-host limit. pip keeps credentials per index URL.

## Cargo registries (proxy and hosted)

`/cargo/index/` is a sparse index for the single Cargo proxy repository.
Every Cargo repository is also reachable at `/cargo/<repository>/index/`.
Replace crates.io with the proxy in `~/.cargo/config.toml`:

```toml
[source.crates-io]
replace-with = "vectra"

[source.vectra]
registry = "sparse+http://127.0.0.1:8080/cargo/index/"
```

When authentication is enabled, `config.json` carries `"auth-required": true`
and every request needs a repository or admin token. Cargo sends the token
verbatim, so store it with the scheme, declare the registry under
`[registries.vectra]` with the same `index` URL, point `replace-with` at it and
enable `[registry] global-credential-providers = ["cargo:token"]`:

```bash
CARGO_REGISTRIES_VECTRA_TOKEN="Bearer vct_..." cargo fetch
```

- Without configuration the upstream is `https://index.crates.io/` with
  downloads from `https://static.crates.io/crates`. Another sparse registry
  needs only `{"upstream":{"url":"https://cargo.example/index/"}}`: its own
  `config.json` is read (and cached like an index file) for the `dl`
  template. `download_url` overrides it with a cargo `dl` template
  (`{crate}`, `{version}`, `{prefix}`, `{lowerprefix}`, `{sha256-checksum}`).
  Downloads must start on the template's HTTPS host and port.
- Downloads checked against a published digest (`.crate` files, PyPI files
  and metadata) follow up to three HTTPS redirects, as registry APIs send
  downloads to their CDN (rsproxy.cn answers `307`); credentials are dropped
  when the origin changes, and every hop goes through the same address
  policy. Other upstream requests never follow redirects.
- Index files are cached as the upstream sent them, with TTL and
  `ETag` / `Last-Modified` revalidation, and served with an `ETag` for cargo's
  conditional requests. Paths must match the sparse layout for the lowercase
  name.
- `config.json` is generated: `dl` points at
  `/cargo/api/v1/crates/<name>/<version>/download`. A `.crate` is cached only
  when its SHA-256 matches the index `cksum`; a mismatch returns `502`.
- Every Cargo repository is also reachable by name at
  `/cargo/<repository>/index/`; the names `index` and `api` are reserved.

### Hosted Cargo repositories

A repository with `"format": "cargo", "kind": "hosted"` stores what is
published to it. Publishing and yanking need an admin token or a `publish`
token for the repository:

```toml
[registries.internal]
index = "sparse+http://127.0.0.1:8080/cargo/internal/index/"
```

```bash
CARGO_REGISTRIES_INTERNAL_TOKEN="Bearer vct_..." cargo publish --registry internal
CARGO_REGISTRIES_INTERNAL_TOKEN="Bearer vct_..." cargo yank --registry internal demo@1.0.0
```

- The index line is built from the publish metadata: dependencies keep their
  `registry` (crates.io dependencies stay resolvable), renamed dependencies get
  `package`, and features using `dep:` or `?/` go to `features2` with `"v": 2`.
  `cksum` is the SHA-256 of the stored `.crate`.
- Versions are immutable. A version that differs only in build metadata is a
  duplicate (`409`), and a crate name keeps the spelling it was first published
  with; `-` and `_` count as the same name.
- Yanking flips a flag shown in the index; yanked versions stay downloadable
  for existing lock files.
- Publishes of one crate are serialized; a request may be up to 32 MiB.
- Owners, search and the `Cargo.toml` inside the `.crate` are not checked or
  served: whoever holds a publish token is trusted.
- Proxy repositories refuse `publish` and `yank` with `405`.

## Go modules

`/go/` speaks the module proxy protocol for the single Go proxy repository, as
before; `/go/<repository>/` for any Go repository by name (proxy, hosted or
group). A repository name wins over a module path that starts with the same
segment, and `sumdb` is reserved.

```bash
GOPROXY=http://127.0.0.1:8080/go/go-all/ go build ./...
```

- Proxy: without configuration the upstream is `https://proxy.golang.org/`; set
  `{"upstream":{"url":"https://goproxy.example/"}}` for another proxy. Paths
  keep the go command's case escaping (`!b` for `B`) and are forwarded as is.
  `@v/list`, `@latest` and `.info` for a branch or other query change over
  time and are cached with the `config.cache` TTL and revalidation. `.info`,
  `.mod` and `.zip` of a canonical version (pseudo-versions included) are
  immutable and cached as blobs.
- Checksum database: a proxy answers `<prefix>/sumdb/sum.golang.org/supported`,
  so the go command fetches lookups and tiles through Vectra (from
  `https://sum.golang.org/`, cached forever; `latest` with the TTL) and clients
  need no direct internet access for `GOSUMDB` verification. The data is signed
  and checked by the go command. Other checksum databases answer `404` and the
  go command contacts them itself.
- Hosted: upload a module zip as the go command builds it, every file below
  `<module>@<version>/` (case-escaped path in the URL), with a publish token:

  ```bash
  git archive --prefix=example.com/team/lib@v1.2.0/ -o lib.zip v1.2.0
  curl -H "Authorization: Bearer $TOKEN" -T lib.zip \
    https://vectra.example/go/go-internal/example.com/team/lib/@v/v1.2.0.zip
  ```

  Vectra checks the file paths (prefix, no `..`, no case-insensitive
  duplicates, at most 500 MiB unpacked) and that `go.mod` declares this module;
  without `go.mod` the `.mod` is `module <path>`. Versions are immutable
  (`409`); the size limit is `config.max_publish_bytes` (32 MiB by default).
  `.info` carries the upload time; `@latest` and branch queries answer `404`, so
  the go command picks from `@v/list`. Mark hosted modules with
  `GONOSUMDB=example.com/team` (not `GOPRIVATE`, which would also bypass the
  proxy): the public checksum database does not know them.
- Group: hosted members shadow proxy members for every module they have, so a
  private module cannot be replaced by a public one of the same path. `@v/list`
  merges the members that have the module; files come from the first member
  that has them; the checksum database from the first proxy member. Uploads go
  to the hosted repository itself.
- With authentication on, the go command needs HTTPS in front of Vectra: it
  refuses to send credentials over plain HTTP. Put the token in the proxy URL
  (`GOPROXY=https://x:$TOKEN@vectra.example/go/go-all/`) or in `.netrc` as the
  password; with a non-default port the `.netrc` machine is `host:port`.
- Upstream `404`/`410` are passed on as `404`, so `GOPROXY` lists such as
  `https://vectra.example/go,direct` fall through.

## License

MIT, see [LICENSE](LICENSE).
