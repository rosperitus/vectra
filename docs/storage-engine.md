# Storage Engine (Phase 1)

## Scope

The MVP backend is a local filesystem content-addressed store. SQLite stores only blob metadata and logical references; artifact bytes never enter SQLite.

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

Concurrent uploads of identical bytes converge on one physical path. A crash after publication but before SQLite commit can leave an unregistered object; it is not addressable through the catalog and is safe to remove during a future reconciliation pass. A database row whose file is missing is reported as an inconsistency rather than silently treated as a cache miss.

## Read protocol

The caller resolves metadata from SQLite, derives the storage path from the validated digest (never trusts a path from the request), and opens the file. The API layer should stream the file to the HTTP body using bounded buffers and backpressure.

## References, audit and deletion

`blob_references` stores idempotent logical references keyed by `(digest, owner_type, owner_id)`. Protocol-specific artifact rows also reference `blobs.digest`. `add_reference` is idempotent and relies on the SQLite foreign key to reject references to unknown blobs.

`audit()` performs a full, read-only reconciliation pass. It verifies every catalogued object by size and SHA-256, reports catalog rows with missing files, reports corrupt catalogued objects, finds physical objects with no catalog row, and lists leftover files in `.tmp`. It never deletes or repairs data. This is intentionally an explicit maintenance operation because it reads every object and can be expensive for large stores.

Physical deletion is not exposed yet. A future garbage collector must account for both reference sources (`blob_references` and `artifacts`), in-flight publishes, and a grace/lease period before unlinking an object. Orphans and temporary files are reported for now rather than automatically removed.

## Integrity

`verify` re-reads an object and checks both byte count and SHA-256. It is intended for background audits, not every hot-path download. Uploads are always hashed while streaming; no complete object is buffered in memory.

## Current limitations

- Filesystem backend only; S3-compatible backend is a later phase.
- No HTTP upload/download endpoint is exposed yet; protocol adapters will call the storage service internally. This avoids publishing an unauthenticated generic blob API before authentication/authorization exists.
- Audit/reconciliation is implemented as a read-only operation; automatic orphan cleanup and garbage collection are not implemented.
- Atomic publish relies on temporary and final paths residing on the same filesystem.
- Rust compilation and tests must be run in an environment with the Rust toolchain; this workspace currently has no `cargo` or `rustc` binary.
