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

## 1. npm publishing (hosted npm)

Why: npm is the most used format and the only one without hosted packages.

Approach: `npm publish` sends `PUT /npm/<name>` with a packument whose
`_attachments` hold the base64 tarball. Store the tarball as a blob, add the
version to a hosted packument table, update `dist-tags`. Refuse republishing a
version (409) like Cargo and PyPI. `npm dist-tag` and `npm deprecate` are
follow-ups; `npm unpublish` should be refused or admin-only. Named npm routes
already exist (`/npm/<repository>/...`), including group repositories. Check the
exact request shape against current npm documentation before writing it.

## 2. Smaller CI-relevant items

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
| `src/data_plane.rs` (`PreparedCache`) | Oldest-first eviction of prepared npm documents | Many hot packages and a low hit rate |
| `src/cargo_hosted.rs` | Fixed 32 MiB publish limit | Someone needs bigger crates |
| `src/pypi_hosted.rs` | Uploads buffered in memory, 100 MiB limit | Files get much bigger |
| `src/pypi.rs` | No PEP 658 metadata files; `Accept` q-values ignored | Resolver speed on large graphs matters |
| `src/cargo.rs` | Upstream `config.json` not read; non-crates.io registries must set `download_url` | Proxying another sparse registry |
| `src/auth.rs` | Only `X-Forwarded-For`, not RFC 7239 `Forwarded` | A proxy sends only `Forwarded` |

Also: `storage.rs` has dead-code warnings (`StorageError::DigestMismatch`,
`exists`, `verify`, `remove_reference` used only in tests) that predate this
plan.
