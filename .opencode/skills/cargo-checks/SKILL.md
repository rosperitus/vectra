---
name: Cargo Checks
description: Build, test and lint the Vectra Rust workspace, and detect a stale Cargo.lock. Use before finishing any code change or when verifying a checkout.
---

# Cargo Checks

Vectra is a single Rust binary crate (edition 2024) built with Tokio, Axum and
SQLx. All commands run from the repository root.

## Workflow

1. `cargo check --all-targets` — fast type check, includes unit tests.
2. `cargo test` — unit tests; storage and npm proxy tests use `tempfile` and
   in-memory fixtures and need no external services.
3. `cargo clippy --all-targets` — style and correctness hints. The baseline
   already emits `dead_code` warnings for storage helpers; do not treat those
   as new regressions.
4. `cargo build` — required when `Cargo.toml` changes so `Cargo.lock` is
   regenerated and committed.

## Script

`scripts/verify.sh` runs the sequence and warns when `Cargo.lock` is stale:

```bash
.opencode/skills/cargo-checks/scripts/verify.sh
```

## Notes

- `cargo fmt --check` is **not** a gate: the existing codebase is intentionally
  compact and not rustfmt-normalized.
- `cargo test` should report 134 unit tests on the current tree: one SQLite
  connection-settings test, one S3 storage test (returns early without
  `VECTRA_TEST_S3_BUCKET`), fifteen storage,
  garbage-collection, eviction and repair tests, three backup snapshot and hold
  tests, two configuration tests, seven upstream-resilience tests, nine PyPI
  adapter tests (two of them group merge and hosted shadowing), four hosted PyPI
  tests, seven Cargo adapter tests (one merged index, one group, one upstream config.json), three hosted
  Cargo tests, four Go adapter tests (routes, versions, settings, hosted
  upload with group shadowing), one hosted Go zip-check test, twenty-six npm adapter tests (one for cold tarballs, one for their checksums, two for broken downloads and documents, two for proxy exclusion, one for upstream credentials, one for audit, one for release age, one for download redirects) including
  named routes and hosted-first group resolution (decoding, traversal
  rejection, tarball URL rewrite, invalid-JSON rejection, `Accept` variants, cache policy parsing,
  insecure upstream rejection, tarball host/port policy, first-member merge),
  seven hosted npm publishing tests (parse, publish+install path, duplicate
  rejection, group read/refuse publish, dist-tags/deprecate/unpublish refused,
  configured publish size limit, owner enforcement),
  three cache policy tests, four
  upstream-address policy tests, ten authentication tests, thirteen repository,
  token and maintenance API tests (including group validation), one
  observability metrics test and nine admin UI tests (one covering group member
  forms).
- With `VECTRA_TEST_POSTGRES_URL=postgres://user:pass@host:5432/db` the same
  tests run on PostgreSQL, each in a fresh schema of that database (schemas are
  left behind; drop the scratch database to clean up). The SQLite snapshot test
  returns early there. `VECTRA_DATABASE_URL` points the npm end-to-end server
  (and its checks) at PostgreSQL too.
- With `VECTRA_TEST_S3_BUCKET=<bucket>` (and `AWS_ENDPOINT_URL`,
  `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`) every test keeps its blobs in
  that bucket under a fresh prefix; objects are left behind. The API test that
  deletes a file from disk returns early there.
- `tests/npm_cli.rs` is an opt-in end-to-end test. Without `VECTRA_NPM_E2E=1`
  it prints a skip notice and returns; with the variable set it needs `npm` and
  network access: `VECTRA_NPM_E2E=1 cargo test --test npm_cli -- --nocapture`.
  The test enables `VECTRA_ADMIN_TOKEN` and authenticates npm with a
  repository-scoped token from `.npmrc`.
- If the lockfile changed unexpectedly, check whether the diff only adds
  transitive dependencies from a `Cargo.toml` edit.
- No `--locked` in normal local builds; use it to prove reproducibility.
