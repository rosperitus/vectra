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

## 1. Backup and restore

Why: losing the database means every runner starts cold at once, and hosted
packages (Cargo, PyPI) exist nowhere else.

What exists: SQLite in WAL mode at `VECTRA_DATABASE_PATH`; content-addressed
blobs under `VECTRA_STORAGE_PATH/sha256/<2>/<2>/<digest>` that never change
once written; the garbage collector deletes blobs whose owner rows are gone,
after `VECTRA_GC_GRACE_SECONDS`.

Approach:
- `POST /api/v1/maintenance/backup` (admin) writes a consistent database copy
  with `VACUUM INTO '<dir>/vectra-<timestamp>.db'` into `VECTRA_BACKUP_PATH`.
  Blobs are copied by the operator (rsync/restic of the blob directory) after
  the database snapshot: a blob referenced by the snapshot is old enough to be
  in the copy.
- The risk is the collector deleting a blob between the database snapshot and
  the blob copy. Either pause collection while a backup is marked running
  (simplest: a flag in `AppState` that `maintenance::worker` checks), or
  document "copy blobs within `VECTRA_GC_GRACE_SECONDS` of the snapshot".
- Restore: stop Vectra, put the database and blob directory back, start, run
  `POST /api/v1/maintenance/audit`. Missing proxy-cache blobs heal themselves
  (handlers refetch when `storage.open` fails); missing hosted blobs are real
  loss and audit reports them.
- Optional: `vectra backup <dir>` as a CLI subcommand of the same binary for
  cron, without the HTTP API.

Done when: backup endpoint (and/or CLI), restore procedure in README, a test
that a snapshot taken during writes opens and passes `PRAGMA integrity_check`,
and a live backup → wipe → restore → `npm ci` + `pip install` from hosted run.

## 2. Group repositories

Why: CI should need one registry URL per format. Groups also remove two
current problems: uv sends one credential per host, so two indexes on one
Vectra with different repository tokens fail; and npm allows only one proxy.

Approach:
- `kind = "group"` with `config.members = [repository ids, in order]`, same
  format only; validated in `api.rs` (`validate_config`), editable in the UI.
- Reads go to the members in order; the first that has the package/version
  wins. Writes are refused (publish to a hosted member directly).
- Per format:
  - npm: merge `versions` and `dist-tags` (hosted wins on conflicts so a private
    package cannot be shadowed by a public one with the same name: decide and
    document; safest is "if any hosted member has the name, use only hosted").
  - PyPI: union of files by filename, hosted first; same shadowing rule.
  - Cargo: index lines by `vers`, hosted first.
  - Go: proxy only today, so groups only matter once there is a Go hosted kind.
- Authorization: a token for the group grants reading through it; member
  tokens are not needed.
- Also give npm named routes (`/npm/<repository>/...`) like PyPI and Cargo, so
  several npm proxies or a hosted npm can exist.

Touch points: `data_plane.rs` (npm), `pypi.rs`, `cargo.rs`, `api.rs`, `ui.rs`,
README sections per format.

Risks: dependency confusion (name shadowing), cache keys and the prepared npm
document cache must include the group id, metadata TTL of the merged result.

## 3. npm publishing (hosted npm)

Why: npm is the most used format and the only one without hosted packages.

Approach: `npm publish` sends `PUT /npm/<name>` with a packument whose
`_attachments` hold the base64 tarball. Store the tarball as a blob, add the
version to a hosted packument table, update `dist-tags`. Refuse republishing a
version (409) like Cargo and PyPI. `npm dist-tag` and `npm deprecate` are
follow-ups; `npm unpublish` should be refused or admin-only. Needs named npm
routes from stage 2. Check the exact request shape against current npm
documentation before writing it.

## 4. Smaller CI-relevant items

- Token expiry and rotation: `expires_at` and `last_used_at` on `auth_tokens`
  (migration), shown and set in the UI and API; expired tokens get 401.
  `last_used_at` should be batched like blob access times, not written per
  request.
- Hosted PyPI: yank (PEP 592 `yanked` in the generated page) and admin delete.
- Memory peak when preparing large npm documents (~470 MiB for `next`):
  rewrite tarball URLs while streaming the JSON (`serde_json` with a visitor, or
  a byte-level scan for `"tarball":"…"`) instead of building a `Value` tree, or
  limit how many documents are prepared at once with a semaphore.
- Cold path: stream a tarball to the client while it is being downloaded
  (tee to the client and the temporary blob file). Saves ~1.5 s for the largest
  `next` tarball on the first install only; touches the integrity-check path,
  so do it only with a test for interrupted downloads.
- Upload and publish limits as repository settings (`cargo_hosted.rs`,
  `pypi_hosted.rs` constants); PyPI uploads streamed to storage instead of
  buffered.

## 5. Production and scale (later)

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
| `src/data_plane.rs` (`PreparedCache`) | Oldest-first eviction of prepared npm documents | Many hot packages and a low hit rate |
| `src/cargo_hosted.rs` | Fixed 32 MiB publish limit | Someone needs bigger crates |
| `src/pypi_hosted.rs` | Uploads buffered in memory, 100 MiB limit | Files get much bigger |
| `src/pypi.rs` | No PEP 658 metadata files; `Accept` q-values ignored | Resolver speed on large graphs matters |
| `src/cargo.rs` | Upstream `config.json` not read; non-crates.io registries must set `download_url` | Proxying another sparse registry |
| `src/auth.rs` | Only `X-Forwarded-For`, not RFC 7239 `Forwarded` | A proxy sends only `Forwarded` |

Also: `storage.rs` has dead-code warnings (`StorageError::DigestMismatch`,
`exists`, `verify`, `remove_reference` used only in tests) that predate this
plan.
