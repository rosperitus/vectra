#!/usr/bin/env bash
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)
PORT=${VECTRA_SMOKE_PORT:-18082}
PACKAGE=${VECTRA_SMOKE_PACKAGE:-left-pad}
SCOPED_PACKAGE="@isaacs%2Fstring-locale-compare"
WORK=$(mktemp -d)
SERVER_PID=""

cleanup() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

echo "workspace: $WORK"
echo "port:      $PORT"

cd "$ROOT"
cargo build --quiet

VECTRA_HOST=127.0.0.1 \
VECTRA_PORT="$PORT" \
VECTRA_STORAGE_PATH="$WORK/blobs" \
VECTRA_DATABASE_PATH="$WORK/vectra.db" \
"$ROOT/target/debug/vectra" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!

ready=0
for _ in $(seq 1 100); do
  if curl -fsS "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 0.1
done
if [[ "$ready" != 1 ]]; then
  echo "server did not become healthy" >&2
  cat "$WORK/server.log" >&2 || true
  exit 1
fi

sqlite3 "$WORK/vectra.db" \
  "INSERT INTO repositories(id,name,format,kind,config)
   VALUES('smoke','npmjs','npm','proxy','{}');"

METADATA="$WORK/metadata.json"
code=$(curl -sS -o "$METADATA" -w '%{http_code}' "http://127.0.0.1:$PORT/npm/$PACKAGE")
if [[ "$code" != 200 ]]; then
  echo "metadata request failed: HTTP $code" >&2
  exit 1
fi

python3 - "$METADATA" "$PORT" <<'PY'
import json, sys

with open(sys.argv[1], encoding="utf-8") as fh:
    data = json.load(fh)

urls = [v["dist"]["tarball"] for v in data.get("versions", {}).values()
        if "dist" in v and "tarball" in v["dist"]]
if not urls:
    sys.exit("no tarball URLs in metadata")

expected = f"http://127.0.0.1:{sys.argv[2]}/npm/"
bad = [u for u in urls if not u.startswith(expected)]
if bad:
    sys.exit(f"tarball URL is not absolute/local: {bad[0]}")
print(f"metadata ok: {len(urls)} versions, tarball URLs are absolute")
PY

scoped_code=$(curl -sS -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/npm/$SCOPED_PACKAGE")
if [[ "$scoped_code" != 200 ]]; then
  echo "scoped metadata request failed: HTTP $scoped_code" >&2
  exit 1
fi
echo "scoped metadata ok: HTTP 200"

mkdir -p "$WORK/client"
(
  cd "$WORK/client"
  npm init -y >/dev/null 2>&1
  npm install "$PACKAGE" --registry "http://127.0.0.1:$PORT/npm" \
    --cache "$WORK/npm-cache" --prefer-online --no-audit --no-fund >/dev/null
)
[[ -d "$WORK/client/node_modules/$PACKAGE" ]] || {
  echo "npm install did not create node_modules/$PACKAGE" >&2
  exit 1
}
echo "npm install ok: $PACKAGE"

tarballs=$(sqlite3 "$WORK/vectra.db" "SELECT count(*) FROM npm_tarball_cache;")
blobs=$(sqlite3 "$WORK/vectra.db" "SELECT count(*) FROM blobs;")
refs=$(sqlite3 "$WORK/vectra.db" "SELECT count(*) FROM blob_references;")
if [[ "$tarballs" -lt 1 || "$blobs" -lt 1 ]]; then
  echo "cache rows missing: tarball=$tarballs blobs=$blobs" >&2
  exit 1
fi
echo "cache ok: tarball_cache=$tarballs blobs=$blobs references=$refs"

etag=$(curl -sSI "http://127.0.0.1:$PORT/npm/$PACKAGE" | tr -d '\r' | awk 'tolower($1)=="etag:"{print $2}')
if [[ -n "$etag" ]]; then
  not_modified=$(curl -sS -o /dev/null -w '%{http_code}' \
    -H "If-None-Match: $etag" "http://127.0.0.1:$PORT/npm/$PACKAGE")
  [[ "$not_modified" == 304 ]] || { echo "ETag revalidation failed: HTTP $not_modified" >&2; exit 1; }
  echo "etag revalidation ok: HTTP 304"
fi

echo "PASS: npm proxy smoke test"
