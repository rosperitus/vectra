# Storage Engine (Phase 1)

## Scope

The store is content-addressed, with objects on the local filesystem or in an S3-compatible bucket (`VECTRA_S3_BUCKET`, same keys under an optional prefix). The database stores only blob metadata and logical references; artifact bytes never enter it.

## Layout

```text
<data>/blobs/
├── .tmp/                 # incomplete uploads; never served
└── sha256/ab/cd/<digest> # immutable published object
```

The full lowercase SHA-256 digest is the identity. The first two and next two hex characters are directory fan-out only.

## Write protocol

1. Create a unique file under `.tmp` with exclusive creation.
2. Copy the input in bounded 256 KiB chunks while calculating SHA-256 and size.
3. Flush and `sync_all` the temporary file.
4. Create parent directories and publish using a same-filesystem hard link. This is atomic and does not overwrite an existing digest.
5. Remove the temporary name and verify the final object by streaming it back through SHA-256.
6. Insert the blob catalog row with `ON CONFLICT DO NOTHING`, then read the canonical row and validate its size and storage key.

With S3, step 4 becomes: `HEAD` the key; when no object of that size is there, upload the temporary file (one `PUT` up to 8 MiB, else a multipart upload with up to four parts in flight, aborted on failure); then `HEAD` again and require the expected size before removing the temporary file and writing the row. Nothing re-reads the bytes on the write path; audit does.

Concurrent uploads of identical bytes converge on one physical path. A crash after publication but before SQLite commit can leave an unregistered object; it is not addressable through the catalog and is safe to remove during a future reconciliation pass. A database row whose file is missing is reported as an inconsistency rather than silently treated as a cache miss.

## Read protocol

The caller resolves metadata from SQLite, derives the storage path from the validated digest (never trusts a path from the request), and opens the file. `blob_response` maps the whole file read-only (prefaulted, in one blocking-pool call) and hands the mapping to the HTTP body, so bytes go from the page cache to the socket without a userspace buffer. This relies on objects never changing in place: they are published by hard link and only ever unlinked, which leaves an existing mapping intact. A file truncated in place by something outside Vectra would make the server crash with `SIGBUS`. An object still being written is streamed to its first client by following the temporary file (`storage::follow`).

With S3 the object is fetched with `GET` and streamed to the client, or, with `VECTRA_S3_REDIRECT_SECONDS`, the client is sent a `302` to a URL signed for that long (the redirect is `Cache-Control: no-store`). A missing object surfaces as an inconsistency, as with a missing file; with redirects the client sees the bucket's `404` instead.

## References, audit and deletion

`blob_references` stores idempotent logical references keyed by `(digest, owner_type, owner_id)`. Protocol-specific artifact rows also reference `blobs.digest`. `add_reference` is idempotent and relies on the SQLite foreign key to reject references to unknown blobs.

`audit()` performs a full, read-only reconciliation pass. It verifies every catalogued object by size and SHA-256, reports catalog rows with missing files, reports corrupt catalogued objects, finds physical objects with no catalog row, and lists leftover files in `.tmp`. It never deletes or repairs data. This is intentionally an explicit maintenance operation because it reads every object and can be expensive for large stores.

`collect_garbage(grace)` is the write-side reconciliation pass. A blob is live while any `blob_references`, `artifacts`, `npm_tarball_cache`, `pypi_file_cache`, `cargo_crate_cache`, `go_file_cache`, `cargo_hosted_versions` or `pypi_hosted_files` row owns it (`OWNER_TABLES` in `storage.rs`). Unreferenced blobs older than `grace` are deleted, but the ownership predicates are re-checked inside the `DELETE`, so a concurrent owner insert wins. The blob row is the commit point: it is removed before the file, so a crash can only leave a catalogueless file, which the orphan sweep reclaims on a later pass. The same pass also removes `.tmp` leftovers and prunes `npm_tarball`, `pypi_file`, `cargo_crate` and `go_file` references whose cache row disappeared (for example after repository deletion). Other owner types are opaque and never pruned automatically.

The server starts a background worker when `VECTRA_GC_ENABLED` is not false (default `true`): one pass immediately and then every `VECTRA_GC_INTERVAL_SECONDS` (default 3600). The grace window defaults to 3600 seconds. Admins can run a pass synchronously with `POST /api/v1/maintenance/gc`; the response contains per-pass counters and failure messages.

`repair(grace)` and `POST /api/v1/maintenance/repair` run `audit()` first and then apply only safe fixes. A wrong `storage_key` is repointed when the object at the expected key verifies. A missing or corrupt blob is removed, row first and then file, only when no reference owns it; ownership is re-checked inside the `DELETE`, mirroring GC. The rows of proxy caches do not count as owners here: they are dropped with their references, and the file is fetched again on its next request. Other referenced breakage (hosted packages) is returned in `unrepaired` because the bytes cannot be restored. `open` refuses an object whose size differs from the catalog, and publishing the same digest again replaces a damaged file. The sweep skips orphans and `.tmp` files younger than `grace`, and re-reads catalogued keys before deleting so a row repointed (or published) during the scan is not treated as an orphan. `POST /api/v1/maintenance/audit` exposes the same scan without changes.

The most recent audit/repair publishes `vectra_storage_audit_objects{state="verified|missing|corrupt|orphan|temporary"}`, `vectra_storage_audit_last_run_timestamp_seconds` and `vectra_storage_repair_actions_total{action="pruned_catalog_rows|removed_objects|repaired_storage_keys|swept_orphan_objects|removed_temporary_files"}`. Both endpoints are admin-only.

## Backup and restore

`POST /api/v1/maintenance/backup` snapshots the database with `VACUUM INTO` into `VECTRA_BACKUP_PATH` while holding the same lock as collection and repair, so no pass can delete blobs during the copy. The snapshot is opened and checked with `PRAGMA integrity_check` before the response. Blob bytes never change, so the operator copies the blob directory separately (rsync, restic, a volume snapshot); the snapshot pauses collection for `VECTRA_BACKUP_HOLD_SECONDS` to cover that window, and `POST /api/v1/maintenance/backup/release` ends the hold early. The hold lives in the process and is lost on restart. `vectra backup <directory>` takes the same snapshot without the HTTP API. To restore, stop the server, put the database and blob directory back, start, and run an audit: proxy entries refetch on demand, while missing hosted bytes are real loss.

## Integrity

`verify` re-reads an object and checks both byte count and SHA-256. It is intended for background audits, not every hot-path download. Uploads are always hashed while streaming; no complete object is buffered in memory.

## Proxy cache eviction

`evict(policy)` makes room in proxy caches without touching anything else. It
first writes the access times collected by `open` (`flush_access`), then drops
cache rows: every proxy file not served for `max_idle` (plus index documents not
refreshed for that long), then the least recently served files until the
evictable total fits in `max_bytes`. A blob is evictable only when a proxy
cache table (`npm_tarball_cache`, `pypi_file_cache`, `cargo_crate_cache`,
`go_file_cache`) owns it and no other owner does: hosted tables, `artifacts` and
non-cache `blob_references` pin it. Eviction never deletes bytes itself; the
next `collect_garbage` pass deletes the now unowned blobs with its usual
re-checks and grace period, so a concurrent refetch that re-adds a cache row
wins.

## Current limitations

- No move of existing objects between the filesystem and a bucket.
- With S3, garbage collection and audit hold the whole bucket listing in memory (as they hold the catalog), and audit downloads every object.
- No generic blob HTTP endpoint is exposed; protocol adapters stream bytes only after authentication, which keeps the storage service internal.
- Audit/reconciliation is read-only; garbage collection only reclaims unreferenced blobs after the grace period and does not repair corrupt or missing objects.
- Atomic publish relies on temporary and final paths residing on the same filesystem.
- Compilation and tests require a stable Rust toolchain.
