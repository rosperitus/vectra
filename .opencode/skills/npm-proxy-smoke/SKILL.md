---
name: npm Proxy Smoke Test
description: Start Vectra locally and verify the read-only npm proxy end to end with the real npm CLI and registry.npmjs.org. Use after npm adapter or storage changes, or when checking that npm install works through the proxy.
---

# npm Proxy Smoke Test

Validates the `/npm` adapter against the public npm registry using an isolated
database and blob directory. Requires `cargo`, `curl`, `sqlite3`, `python3` and
`npm`, plus network access to `registry.npmjs.org`.

## What it proves

- The server boots, applies migrations and answers `/health`.
- `GET /npm/left-pad` returns metadata with **absolute** tarball URLs pointing
  at the local server.
- The real `npm install` succeeds for an unscoped package.
- The tarball landed in the content-addressed store and the
  `npm_tarball_cache` row exists.
- Scoped package metadata resolves (`@isaacs/string-locale-compare`).

## Run

```bash
.opencode/skills/npm-proxy-smoke/scripts/smoke.sh
```

Override the port with `VECTRA_SMOKE_PORT` (default `18082`) and the package
with `VECTRA_SMOKE_PACKAGE` (default `left-pad`).

## Manual alternative

1. Build and run with temporary paths:

```bash
cargo build
VECTRA_HOST=127.0.0.1 VECTRA_PORT=18082 \
VECTRA_STORAGE_PATH=/tmp/vectra-smoke/blobs \
VECTRA_DATABASE_PATH=/tmp/vectra-smoke/vectra.db \
target/debug/vectra
```

2. Insert one npm proxy repository:

```bash
sqlite3 /tmp/vectra-smoke/vectra.db \
  "INSERT INTO repositories(id,name,format,kind,config)
   VALUES('smoke','npmjs','npm','proxy','{}');"
```

3. Check metadata, then install:

```bash
curl -s http://127.0.0.1:18082/npm/left-pad | head -c 200
mkdir -p /tmp/vectra-client && cd /tmp/vectra-client
npm install left-pad --registry http://127.0.0.1:18082/npm
```

4. Confirm caching:

```bash
sqlite3 /tmp/vectra-smoke/vectra.db \
  "SELECT count(*) FROM npm_tarball_cache; SELECT digest, size FROM blobs;"
```

## Failure hints

- `ENOENT /npm/...` from npm means tarball URLs are relative; they must be
  absolute (`request_base` in `src/data_plane.rs`).
- `503 no enabled npm proxy repository configured` means the repository row is
  missing, or more than one npm proxy row exists.
- `502` usually means the upstream request failed, or the tarball host does not
  match the configured upstream host.
- `404` from the proxy is passed through from the upstream package.

Clean up the server process and temporary directories after the run.
