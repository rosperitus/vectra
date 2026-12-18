# Next steps

The ordered work plan, written so it can be picked up without earlier context.
`docs/status.md` records what is done and verified; this file records what is
left, why, and how to approach it. Take the stages in order unless a deployment
needs one sooner. When a stage is finished, move its results to
`docs/status.md` (checklist and "Verification performed") and delete it here.

Main goal of the project: a fast, reliable package cache for CI. Stages that
serve that goal come first.

## How work is done here

- One stage at a time, one commit per stage (message ends with the
  `Co-Authored-By` line), after the checks below pass.
- Unit tests: `NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost cargo test`
  (the sandbox `HTTP_PROXY` otherwise intercepts the local mock upstreams).
  npm end to end: `VECTRA_NPM_E2E=1 cargo test --test npm_cli`.
- Every protocol change is also checked live with the real client (npm, pip/uv,
  twine, cargo, go) against `target/release/vectra` on a scratch port and
  scratch data directory, and the result is written to `docs/status.md`.
- Performance changes are measured before and after with
  `cargo run --release --example load` (see `docs/status.md`, "How to verify").
- Keep the docs in step: `README.md` (behaviour and configuration table),
  `docs/status.md` (checklist, verification, limitations), the unit test count
  and breakdown in `docs/status.md` and `.opencode/skills/cargo-checks/SKILL.md`.
- `/tmp` is a RAM disk with a per-user quota (about 12 GB, mostly used by
  other sessions): a real `npm ci` of `next` takes ~630 MB, so at most ~3 run in
  parallel there. An `errno -122` (EDQUOT) or an empty npm error log means the
  quota, not Vectra.

## 1. PostgreSQL backend

Why: one SQLite file ties Vectra to one host; PostgreSQL is the first half of
running several nodes behind a load balancer (the blob half is stage 2).
SQLite stays the default and the single-node choice.

Where the SQLite dialect lives today (counted 2026-12-18): about 175
`sqlx::query*` calls over `api`, `ui`, `storage`, `npm_hosted`, `data_plane`
and the format modules; 45 `strftime(...)` (timestamps are ISO text), 12
`ON CONFLICT`, 4 `julianday`, 3 `rowid`, `PRAGMA` and `VACUUM INTO` in
`backup.rs`; the pool type `SqlitePool` in `state.rs`, `storage.rs`,
`backup.rs` and test helpers.

Approach:
- First decide, and verify against the sqlx 0.8 docs, how one set of queries
  runs on both: `sqlx::Any` (placeholders, type mapping for bool/timestamps)
  or a pool enum with the few dialect-specific statements split out. Prefer
  the variant that keeps one query text per statement.
- Timestamps: keep ISO-8601 text in both, produced by one SQL expression or
  by the application, so `strftime` defaults and comparisons do not fork;
  replace `julianday` arithmetic and `rowid` ordering with portable forms.
- Migrations in `migrations/sqlite` and `migrations/postgres`, chosen at start.
- `VECTRA_DATABASE_URL` (`sqlite:` or `postgres:`); `VECTRA_DATABASE_PATH` keeps
  working. Backup via `VACUUM INTO` stays SQLite-only; on PostgreSQL the
  endpoint answers that `pg_dump` is the operator's tool.
- Integrity: unique keys, not in-process locks, must decide races that matter
  (version already published, owner claim); check each `cache_lock` user.

Done when: unit tests run against both backends (PostgreSQL from a container,
skipped without `VECTRA_TEST_POSTGRES_URL`), the npm e2e and live npm/pip/cargo/go
checks pass on PostgreSQL, load test before/after shows SQLite not slower.

## 2. S3-compatible blob storage

Why: the second half of several nodes; also lets the blob store outgrow a disk.

Today: `FilesystemBlobStorage` writes a temp file with incremental SHA-256,
`fsync`, hard-link publish, serves blobs from a memory map, tees cold
tarballs to the client through the growing temp file, and walks the
directory for audit, repair and GC.

Approach:
- A blob backend with two implementations, filesystem and S3; keep the
  digest key layout `sha256/<2>/<2>/<digest>` as the object key.
- Writes still land in a local temp file (hash, size, tee to the client), then
  upload (multipart for large blobs); the object is published only after the
  upload completes, so a reader never sees a partial object.
- Reads: stream from S3, or redirect to a presigned URL where the client
  allows it (configurable; npm, pip, cargo and go follow redirects).
- GC, audit, repair list and delete objects; eviction keeps using the access
  times in the database.
- Pick the client crate at stage start (verify features: multipart, custom
  endpoint, path-style addressing for MinIO); config: endpoint, region,
  bucket, prefix, credentials from env.

Done when: unit tests run against MinIO from a container (skipped without
`VECTRA_TEST_S3_URL`), live npm/pip/cargo/go installs work with S3, load test
recorded for both backends.

## 3. Go improvements

Why: Go is the least complete format: one unnamed proxy, no groups, no
checksum database, no hosted modules.

- Named routes `/go/<repository>/...`, like the other formats, so several Go
  repositories can coexist; the unnamed route keeps its single-proxy rule.
- Checksum database proxy (`<proxy>/sumdb/<name>/supported`, `/lookup/...`,
  `/tile/...`): tiles and lookups are immutable and cached as blobs, `latest`
  with a TTL; `GOSUMDB` verification then works without direct internet access.
- Go groups: merge `@v/list`, first member wins for files.
- Hosted Go modules: upload `.zip`/`.mod`/`.info` per version (immutable),
  serve them through the same routes; check that `.zip` paths match the module.
- Document what authenticated go clients need (credentials only over HTTPS,
  `GONOSUMDB`/`GOPRIVATE` for hosted modules).

Done when: `go mod download` and `go build` work through named, group and
hosted repositories with `GOSUMDB` verification through Vectra, recorded in
`docs/status.md`.

## 4. Several nodes

Why: stages 1 and 2 make shared state possible; this stage makes it correct.

- `cache_lock` per-key locks become PostgreSQL advisory locks when the database
  is PostgreSQL (in-process locks stay for SQLite).
- One node runs GC, eviction and repair at a time (advisory lock as a lease).
- Failed-credential limiter, upstream circuit breakers and the backup GC hold
  move to the database, or are documented as per-node where that is harmless.
- The prepared npm cache and token-use batching stay per node.

Done when: two Vectra processes on one PostgreSQL and one bucket pass a
parallel `npm ci`/`uv pip install` run with no duplicate upstream fetches per
key beyond one per node, and GC on one node never deletes a blob the other is
writing.

## 5. Later

- RBAC, user accounts, OIDC; audit log of admin actions.
- OpenTelemetry tracing.
- Formats from the specification: Maven, OCI, NuGet.
- Benchmark against Nexus and Verdaccio with `examples/load.rs`.

## Deliberate shortcuts in the code

Each is marked `ponytail:` at the place it lives; revisit when its trigger
happens.

| Where | Shortcut | Revisit when |
|---|---|---|
| `src/storage.rs` (`flush_access`) | Access times rounded to the maintenance interval, lost on a crash | LRU order needs to be exact |
| `src/storage.rs` (`evict`) | All eviction candidates loaded at once | The cache holds millions of files |
| `src/data_plane.rs` (`blob_response`) | Blobs served from a memory map; a blob file truncated in place would crash the server (SIGBUS) | Anything other than Vectra can write to the storage directory |
| `src/data_plane.rs` (`PreparedCache`) | Oldest-first eviction of prepared npm documents | Many hot packages and a low hit rate |
| `src/pypi.rs` | No PEP 658 metadata files; `Accept` q-values ignored | Resolver speed on large graphs matters |
| `src/cargo.rs` | Upstream `config.json` not read; non-crates.io registries must set `download_url` | Proxying another sparse registry |
| `src/auth.rs` | Only `X-Forwarded-For`, not RFC 7239 `Forwarded` | A proxy sends only `Forwarded` |
| `src/data_plane.rs` (`STALE_SERVE_FOR`) | `prepared` npm bodies built from a stale document live 5 s, so a large document is rebuilt every 5 s while its background refresh runs | That rebuild shows in a profile: keep the previous body instead |

The full npm access/org model is out of scope.

Also: `storage.rs` has dead-code warnings (`StorageError::DigestMismatch`,
`exists`, `verify`, `remove_reference` used only in tests) that predate this
plan.
