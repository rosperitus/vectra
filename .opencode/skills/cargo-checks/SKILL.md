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
- `cargo test` should report 108 unit tests on the current tree: fourteen storage,
  garbage-collection, eviction and repair tests, three backup snapshot and hold
  tests, two configuration tests, seven upstream-resilience tests, seven PyPI
  adapter tests (two of them group merge and hosted shadowing), three hosted PyPI
  tests, six Cargo adapter tests (one merged index, one group), three hosted
  Cargo tests, three Go adapter tests, fourteen npm adapter tests including
  named routes and hosted-first group resolution (decoding, traversal
  rejection, tarball URL rewrite, invalid-JSON rejection, `Accept` variants, cache policy parsing,
  insecure upstream rejection, tarball host/port policy, first-member merge),
  seven hosted npm publishing tests (parse, publish+install path, duplicate
  rejection, group read/refuse publish, dist-tags/deprecate/unpublish refused,
  configured publish size limit, owner enforcement),
  three cache policy tests, four
  upstream-address policy tests, nine authentication tests, twelve repository,
  token and maintenance API tests (including group validation), one
  observability metrics test and nine admin UI tests (one covering group member
  forms).
- `tests/npm_cli.rs` is an opt-in end-to-end test. Without `VECTRA_NPM_E2E=1`
  it prints a skip notice and returns; with the variable set it needs `npm` and
  network access: `VECTRA_NPM_E2E=1 cargo test --test npm_cli -- --nocapture`.
  The test enables `VECTRA_ADMIN_TOKEN` and authenticates npm with a
  repository-scoped token from `.npmrc`.
- If the lockfile changed unexpectedly, check whether the diff only adds
  transitive dependencies from a `Cargo.toml` edit.
- No `--locked` in normal local builds; use it to prove reproducibility.
