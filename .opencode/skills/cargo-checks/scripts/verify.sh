#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)
cd "$ROOT"

echo "== cargo check --all-targets =="
cargo check --all-targets

echo
echo "== cargo test =="
cargo test

echo
echo "== cargo clippy --all-targets (informational) =="
cargo clippy --all-targets 2>&1 | tail -n 30 || true

echo
if cargo metadata --locked --format-version 1 >/dev/null 2>&1; then
  echo "Cargo.lock is up to date"
else
  echo "WARN: Cargo.lock is out of date; run 'cargo build' and commit the lockfile" >&2
fi
