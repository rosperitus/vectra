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

## 1. Serve stale index documents while revalidating

Index documents (npm metadata, PyPI project pages, Cargo sparse index, Go
lists) are fresh for `metadata_ttl_seconds` (300 s by default). After that the
next request waits for an upstream revalidation, and clients that walk a
dependency graph do so one level at a time: a `cargo fetch` of tokio, axum,
sqlx and friends takes 4.2 s through a warm Vectra while rows are fresh and
14.0 s once they have expired (11.2 s straight from crates.io), because 259
index files are revalidated in turn. CI runs further apart than the TTL pay
this every time; `npm ci` does not (it reads tarballs only).

Approach: when a row is stale but within a grace window, answer from it at
once and revalidate in the background (one task per key, under the existing
per-key lock), as HTTP `stale-while-revalidate` does. Measure with
`cargo fetch` and `uv pip install` after the TTL, before and after.

## 2. Smaller items

- npm package owners are keyed by token name: a new token with a deleted
  token's name inherits its packages, and two concurrent first publishes can
  both claim a package. Key owners by token id; claim in one transaction.
- PyPI yank takes no reason (`yanked_reason` is always empty).
- The full npm access/org model is out of scope.

## 3. Production and scale (later)

- RBAC, user accounts, OIDC; audit log of admin actions.
- PostgreSQL backend and S3-compatible blob storage for several nodes; shared
  limiter and resilience state.
- OpenTelemetry tracing.
- Go: proxy the checksum database; Go hosted modules.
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

Also: `storage.rs` has dead-code warnings (`StorageError::DigestMismatch`,
`exists`, `verify`, `remove_reference` used only in tests) that predate this
plan.
