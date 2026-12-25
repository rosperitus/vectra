use futures_util::{stream::BoxStream, StreamExt, TryStreamExt};
use object_store::{aws::{AmazonS3, AmazonS3Builder}, path::Path as ObjectPath, signer::Signer, ObjectStore, PutPayload, WriteMultipart};
use sha2::{Digest as _, Sha256};
use sqlx::AnyPool;
use std::{collections::HashSet, io, path::{Path, PathBuf}, sync::{Arc, Mutex as StdMutex}, time::{Duration, SystemTime}};
use thiserror::Error;
use tokio::{fs, io::{AsyncRead, AsyncReadExt, AsyncWriteExt}, sync::{oneshot, watch}};
use uuid::Uuid;

const CHUNK_SIZE: usize = 256 * 1024;
/// Objects up to this size go to S3 in one `PUT`; larger ones in parts of it.
const S3_PART_SIZE: usize = 8 * 1024 * 1024;

/// How far a [`BlobStorage::put_with_tee`] write has got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TeeProgress {
    pub written: u64,
    pub done: bool,
}

/// Free disk space below which downloads are passed through instead of cached.
const DISK_RESERVE: u64 = 64 * 1024 * 1024;

/// The follower's side of [`BlobStorage::put_with_tee`] is
/// [`follow`]; this is the writer's.
pub struct Tee {
    pub file: oneshot::Sender<fs::File>,
    pub progress: watch::Sender<TeeProgress>,
}

/// Streams an object that is still being written, from the temporary file
/// handle `put_with_tee` sent, as fast as the consumer reads. Ends after the
/// last byte; yields an error if the write failed before it finished.
pub fn follow(
    file: fs::File,
    progress: watch::Receiver<TeeProgress>,
) -> impl futures_util::Stream<Item = io::Result<Vec<u8>>> + Send {
    futures_util::stream::unfold(Some((file, progress, 0u64)), |state| async move {
        let (mut file, mut progress, read) = state?;
        loop {
            let now = *progress.borrow_and_update();
            if read < now.written {
                let mut chunk = vec![0_u8; (now.written - read).min(CHUNK_SIZE as u64) as usize];
                return Some(match file.read_exact(&mut chunk).await {
                    Ok(_) => { let read = read + chunk.len() as u64; (Ok(chunk), Some((file, progress, read))) }
                    Err(error) => (Err(error), None),
                });
            }
            if now.done { return None; }
            if progress.changed().await.is_err() {
                return Some((Err(io::Error::other("object write failed before it finished")), None));
            }
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Digest(String);

impl Digest {
    pub fn parse(value: &str) -> Result<Self, StorageError> {
        let value = value.strip_prefix("sha256:").unwrap_or(value);
        if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(StorageError::InvalidDigest);
        }
        Ok(Self(value.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str { &self.0 }
}

#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct BlobMetadata {
    pub digest: String,
    pub size: i64,
    pub storage_key: String,
    pub content_type: Option<String>,
    pub created_at: String,
}


#[derive(Debug, Default, serde::Serialize)]
pub struct StorageAuditReport {
    pub catalog_entries: usize,
    pub verified_objects: usize,
    pub missing_objects: Vec<String>,
    pub corrupt_objects: Vec<String>,
    pub orphan_objects: Vec<String>,
    pub temporary_files: Vec<String>,
}

/// Result of a garbage-collection pass. Blobs are only removed when no
/// row in [`OWNER_TABLES`] owns them and they
/// are older than the grace period.
#[derive(Debug, Default, serde::Serialize)]
pub struct StorageGcReport {
    pub pruned_references: u64,
    pub deleted_blobs: u64,
    pub deleted_objects: u64,
    pub skipped_young_objects: u64,
    pub skipped_missing_objects: u64,
    pub swept_orphan_objects: u64,
    pub removed_temporary_files: u64,
    pub failures: Vec<String>,
}

impl StorageGcReport {
    pub fn changed(&self) -> bool {
        self.pruned_references > 0
            || self.deleted_blobs > 0
            || self.deleted_objects > 0
            || self.swept_orphan_objects > 0
            || self.removed_temporary_files > 0
            || !self.failures.is_empty()
    }
}

/// Result of an audit-and-repair pass. `audit` is the state observed before any
/// repair, so the action counters and `unrepaired` describe what changed.
#[derive(Debug, Default, serde::Serialize)]
pub struct StorageRepairReport {
    pub audit: StorageAuditReport,
    pub pruned_catalog_rows: u64,
    pub removed_objects: u64,
    pub repaired_storage_keys: u64,
    pub swept_orphan_objects: u64,
    pub removed_temporary_files: u64,
    pub skipped_young_objects: u64,
    pub unrepaired: Vec<String>,
    pub failures: Vec<String>,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("invalid SHA-256 digest")]
    InvalidDigest,
    #[allow(dead_code)]
    #[error("uploaded content did not match its calculated digest")]
    DigestMismatch,
    #[error("blob was not found")]
    NotFound,
    #[error("blob catalog and filesystem disagree: {0}")]
    Inconsistent(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Object(object_store::Error),
}

/// An S3 "not found" becomes an I/O `NotFound`, so maintenance treats a
/// missing object the same on both backends.
impl From<object_store::Error> for StorageError {
    fn from(error: object_store::Error) -> Self {
        match error {
            object_store::Error::NotFound { .. } => Self::Io(io::Error::new(io::ErrorKind::NotFound, error.to_string())),
            error => Self::Object(error),
        }
    }
}

/// The bytes of an opened blob, ready for [`crate::data_plane::blob_response`].
pub enum BlobBody {
    File(fs::File),
    Stream(BoxStream<'static, io::Result<axum::body::Bytes>>),
    /// A URL the client may fetch the object from directly, for a short while.
    Redirect(String),
}

/// Where published objects live. Temporary files are always local.
#[derive(Clone)]
enum Objects {
    Local,
    S3 { store: Arc<AmazonS3>, prefix: String, redirect: Option<Duration> },
}

#[derive(Clone)]
pub struct BlobStorage {
    root: PathBuf,
    objects: Objects,
    db: AnyPool,
    /// Digests served since the last [`BlobStorage::flush_access`].
    accessed: Arc<StdMutex<HashSet<String>>>,
}

/// What [`BlobStorage::evict`] may drop from the proxy caches.
#[derive(Debug, Clone, Copy, Default)]
pub struct EvictionPolicy {
    /// Keep cached proxy files within this many bytes, least recently used first.
    pub max_bytes: Option<u64>,
    /// Drop cached proxy files and index documents unused for this long.
    pub max_idle: Option<Duration>,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct EvictionReport {
    /// Bytes of cached proxy files left after the pass.
    pub cache_bytes: u64,
    pub evicted_files: u64,
    pub evicted_bytes: u64,
    pub expired_index_documents: u64,
}

impl BlobStorage {
    /// Local storage under `root`, or objects in the bucket `s3` names with
    /// only temporary files under `root`. An S3 bucket is probed once so a
    /// wrong endpoint or credentials fail at startup.
    pub async fn new(root: impl Into<PathBuf>, db: AnyPool, s3: Option<&crate::config::S3Config>) -> Result<Self, StorageError> {
        let root = root.into();
        fs::create_dir_all(root.join(".tmp")).await?;
        let objects = match s3 {
            None => {
                fs::create_dir_all(root.join("sha256")).await?;
                Objects::Local
            }
            Some(config) => {
                let mut builder = AmazonS3Builder::from_env().with_bucket_name(&config.bucket);
                let endpoint = std::env::var("AWS_ENDPOINT_URL").or_else(|_| std::env::var("AWS_ENDPOINT")).unwrap_or_default();
                if endpoint.starts_with("http://") {
                    builder = builder.with_allow_http(true);
                }
                let store = Arc::new(builder.build()?);
                let prefix = config.prefix.trim_matches('/').to_owned();
                let probe = object_path(&prefix, "sha256/.vectra-probe");
                match store.head(&probe).await {
                    Ok(_) | Err(object_store::Error::NotFound { .. }) => {}
                    Err(error) => return Err(error.into()),
                }
                let redirect = (config.redirect_seconds > 0).then(|| Duration::from_secs(config.redirect_seconds));
                Objects::S3 { store, prefix, redirect }
            }
        };
        Ok(Self { root, objects, db, accessed: Arc::default() })
    }

    /// Moves a finished temporary file to its final place and checks it
    /// arrived whole. Identical bytes already there are kept.
    async fn publish(&self, temp_path: &Path, storage_key: &str, digest: &str, size: u64) -> Result<(), StorageError> {
        match &self.objects {
            Objects::Local => {
                let destination = self.root.join(storage_key);
                if let Some(parent) = destination.parent() { fs::create_dir_all(parent).await?; }
                match fs::hard_link(temp_path, &destination).await {
                    Ok(()) => {},
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        // Damaged on disk: these are the right bytes, so put them in its place
                        // (a new inode: readers of the old one are not disturbed).
                        if hash_file(&destination).await? != (digest.to_owned(), size) {
                            tracing::warn!(digest, "replacing a damaged object");
                            fs::rename(temp_path, &destination).await?;
                        }
                    }
                    Err(error) => return Err(StorageError::Io(error)),
                }
                match fs::remove_file(temp_path).await {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                    _ => {}
                }
                // Verify the final path even when another concurrent writer won the
                // hard-link race; never register a pre-existing corrupt object.
                let actual = hash_file(&destination).await?;
                if actual.0 != digest || actual.1 != size {
                    return Err(StorageError::Inconsistent(format!("published object failed verification: {digest}")));
                }
                if let Some(parent) = destination.parent() {
                    // Persist the directory entry where supported by the platform.
                    if let Ok(directory) = fs::File::open(parent).await { let _ = directory.sync_all().await; }
                }
            }
            Objects::S3 { store, prefix, .. } => {
                let location = object_path(prefix, storage_key);
                // The key is the digest, so an object of the right size is these bytes
                // (a wrong size means a broken copy, replaced here).
                match store.head(&location).await {
                    Ok(meta) if meta.size == size => {}
                    Ok(_) | Err(object_store::Error::NotFound { .. }) => upload(store, &location, temp_path, size).await?,
                    Err(error) => return Err(error.into()),
                }
                let stored = store.head(&location).await?;
                if stored.size != size {
                    return Err(StorageError::Inconsistent(format!("uploaded object has {} bytes, expected {size}: {digest}", stored.size)));
                }
                fs::remove_file(temp_path).await?;
            }
        }
        Ok(())
    }

    /// SHA-256 and size of the object at `key`; a missing object is an I/O `NotFound`.
    async fn hash_object(&self, key: &str) -> Result<(String, u64), StorageError> {
        match &self.objects {
            Objects::Local => hash_file(&self.root.join(key)).await,
            Objects::S3 { store, prefix, .. } => {
                let mut stream = store.get(&object_path(prefix, key)).await?.into_stream();
                let mut hasher = Sha256::new();
                let mut size = 0_u64;
                while let Some(chunk) = stream.try_next().await? {
                    hasher.update(&chunk);
                    size += chunk.len() as u64;
                }
                Ok((hex::encode(hasher.finalize()), size))
            }
        }
    }

    /// Deletes the object at `key`; `false` when it was already gone (S3 does not say).
    async fn remove_object(&self, key: &str) -> Result<bool, StorageError> {
        match &self.objects {
            Objects::Local => match fs::remove_file(self.root.join(key)).await {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            },
            Objects::S3 { store, prefix, .. } => match store.delete(&object_path(prefix, key)).await {
                Ok(()) => Ok(true),
                Err(object_store::Error::NotFound { .. }) => Ok(false),
                Err(error) => Err(error.into()),
            },
        }
    }

    /// Every stored object as `(key, last modified)`, keys like `sha256/ab/cd/<digest>`.
    // ponytail: holds the whole listing in memory, like the catalog set it is compared with.
    async fn list_objects(&self) -> Result<Vec<(String, SystemTime)>, StorageError> {
        let mut objects = Vec::new();
        match &self.objects {
            Objects::Local => {
                let mut pending = vec![self.root.join("sha256")];
                while let Some(directory) = pending.pop() {
                    let mut entries = match fs::read_dir(&directory).await {
                        Ok(entries) => entries,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(StorageError::Io(error)),
                    };
                    while let Some(entry) = entries.next_entry().await? {
                        let file_type = entry.file_type().await?;
                        if file_type.is_dir() {
                            pending.push(entry.path());
                        } else if file_type.is_file() {
                            let relative = entry.path().strip_prefix(&self.root)
                                .map_err(|error| StorageError::Inconsistent(error.to_string()))?
                                .to_string_lossy().replace('\\', "/");
                            objects.push((relative, entry.metadata().await?.modified()?));
                        }
                    }
                }
            }
            Objects::S3 { store, prefix, .. } => {
                let root = object_path(prefix, "sha256");
                let mut listing = store.list(Some(&root));
                while let Some(meta) = listing.try_next().await? {
                    let location = meta.location.as_ref();
                    let key = if prefix.is_empty() { location } else { location.strip_prefix(prefix.as_str()).and_then(|rest| rest.strip_prefix('/')).unwrap_or(location) };
                    objects.push((key.to_owned(), SystemTime::from(meta.last_modified)));
                }
            }
        }
        Ok(objects)
    }

    /// True when the object at `key` is at least `grace` old.
    async fn object_expired(&self, key: &str, grace: Duration) -> Result<bool, StorageError> {
        let modified = match &self.objects {
            Objects::Local => fs::metadata(self.root.join(key)).await?.modified()?,
            Objects::S3 { store, prefix, .. } => SystemTime::from(store.head(&object_path(prefix, key)).await?.last_modified),
        };
        Ok(older_than(modified, grace))
    }

    /// Streams an object to a private temporary file, hashes it while copying,
    /// then atomically publishes it with a same-filesystem hard link.
    pub async fn put<R>(&self, mut reader: R, content_type: Option<&str>) -> Result<BlobMetadata, StorageError>
    where R: AsyncRead + Unpin + Send {
        self.put_with_tee(&mut reader, content_type, None).await
    }

    /// Like [`Self::put`], but lets a reader follow the object while it is
    /// written: `tee` receives a read handle on the temporary file, and its
    /// progress says how many bytes are on disk. The writer never waits for
    /// the reader, so a slow client cannot slow the store (or whoever waits for
    /// it); a dropped reader changes nothing. See [`follow`].
    pub async fn put_with_tee<R>(
        &self,
        reader: &mut R,
        content_type: Option<&str>,
        tee: Option<Tee>,
    ) -> Result<BlobMetadata, StorageError>
    where R: AsyncRead + Unpin + Send {
        let temp_path = self.root.join(".tmp").join(format!("{}.part", Uuid::new_v4()));
        let result = self.put_to_temp(reader, &temp_path, content_type, tee).await;
        if result.is_err() {
            let _ = fs::remove_file(&temp_path).await;
        }
        result
    }

    async fn put_to_temp<R>(
        &self,
        reader: &mut R,
        temp_path: &Path,
        content_type: Option<&str>,
        tee: Option<Tee>,
    ) -> Result<BlobMetadata, StorageError>
    where R: AsyncRead + Unpin + Send {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(temp_path).await?;
        // Dropping the progress sender before `done` tells the follower the object failed.
        let mut progress = match tee {
            Some(Tee { file: handle, progress }) => {
                let _ = handle.send(fs::File::open(temp_path).await?);
                Some(progress)
            }
            None => None,
        };
        let mut hasher = Sha256::new();
        let mut size: u64 = 0;
        let mut buffer = vec![0_u8; CHUNK_SIZE];

        loop {
            let read = reader.read(&mut buffer).await?;
            if read == 0 { break; }
            file.write_all(&buffer[..read]).await?;
            hasher.update(&buffer[..read]);
            size = size.checked_add(read as u64)
                .ok_or_else(|| StorageError::Inconsistent("object size overflow".into()))?;
            if let Some(sender) = &progress {
                // tokio's File buffers one write: flush so the follower can read these bytes.
                file.flush().await?;
                let _ = sender.send(TeeProgress { written: size, done: false });
            }
        }
        file.flush().await?;
        if let Some(sender) = progress.take() {
            // Every byte is on disk: end the follower now, not after fsync and the catalog insert.
            let _ = sender.send(TeeProgress { written: size, done: true });
        }
        file.sync_all().await?;
        drop(file);

        let digest = hex::encode(hasher.finalize());
        let storage_key = storage_key_for(&digest);
        self.publish(temp_path, &storage_key, &digest, size).await?;

        let size_i64 = i64::try_from(size)
            .map_err(|_| StorageError::Inconsistent("object exceeds SQLite integer range".into()))?;
        sqlx::query(
            "INSERT INTO blobs (digest, size, storage_key, content_type) VALUES ($1, $2, $3, $4) ON CONFLICT(digest) DO NOTHING"
        )
            .bind(&digest).bind(size_i64).bind(&storage_key).bind(content_type)
            .execute(&self.db).await?;

        let metadata = self.metadata(&digest).await?.ok_or_else(|| StorageError::Inconsistent("blob row missing after insert".into()))?;
        if metadata.size != size_i64 || metadata.storage_key != storage_key {
            return Err(StorageError::Inconsistent(format!("metadata mismatch for {digest}")));
        }
        Ok(metadata)
    }

    pub async fn metadata(&self, digest: &str) -> Result<Option<BlobMetadata>, StorageError> {
        let digest = Digest::parse(digest)?;
        Ok(sqlx::query_as::<_, BlobMetadata>(
            "SELECT digest, size, storage_key, content_type, created_at FROM blobs WHERE digest = $1"
        ).bind(digest.as_str()).fetch_optional(&self.db).await?)
    }

    pub async fn open(&self, digest: &str) -> Result<(BlobMetadata, BlobBody), StorageError> {
        let metadata = self.metadata(digest).await?.ok_or(StorageError::NotFound)?;
        let canonical_digest = Digest::parse(&metadata.digest)?;
        let expected_key = storage_key_for(canonical_digest.as_str());
        if metadata.storage_key != expected_key {
            return Err(StorageError::Inconsistent(format!("invalid storage key for {}", metadata.digest)));
        }
        let missing = |error: StorageError| match error {
            StorageError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
                StorageError::Inconsistent(format!("catalog entry {} has no object", metadata.digest))
            }
            error => error,
        };
        // A truncated object would be sent as a broken response on every request; as an
        // error, a proxy fetches the file again and `publish` replaces it.
        let right_size = |size: u64| match u64::try_from(metadata.size) == Ok(size) {
            true => Ok(()),
            false => Err(StorageError::Inconsistent(format!("object {} has {size} bytes, expected {}", metadata.digest, metadata.size))),
        };
        let body = match &self.objects {
            Objects::Local => {
                let path = self.root.join(expected_key);
                let opened = tokio::task::spawn_blocking(move || {
                    let file = std::fs::File::open(path)?;
                    let size = file.metadata()?.len();
                    Ok::<_, io::Error>((file, size))
                });
                let (file, size) = opened.await.map_err(io::Error::other)?.map_err(|error| missing(error.into()))?;
                right_size(size)?;
                BlobBody::File(fs::File::from_std(file))
            }
            Objects::S3 { store, prefix, redirect: Some(expires) } => {
                // The catalog row is trusted here; the client finds a missing object itself.
                BlobBody::Redirect(store.signed_url(reqwest::Method::GET, &object_path(prefix, &expected_key), *expires).await?.to_string())
            }
            Objects::S3 { store, prefix, redirect: None } => {
                let result = store.get(&object_path(prefix, &expected_key)).await.map_err(|error| missing(error.into()))?;
                right_size(result.meta.size)?;
                BlobBody::Stream(result.into_stream().map_err(io::Error::other).boxed())
            }
        };
        self.accessed.lock().unwrap_or_else(|e| e.into_inner()).insert(metadata.digest.clone());
        Ok((metadata, body))
    }

    /// Whether the disk can take `size` more bytes and still leave
    /// [`DISK_RESERVE`] for the database and small files. Unknown counts as yes.
    pub fn has_room(&self, size: u64) -> bool {
        rustix::fs::statvfs(&self.root).map_or(true, |disk| disk.f_bavail.saturating_mul(disk.f_frsize) >= size.saturating_add(DISK_RESERVE))
    }

    /// Records the blobs served since the last call as used now. Accesses are
    /// batched so serving a file never writes to the database.
    // ponytail: access time is rounded to the maintenance interval and lost on a crash; fine for LRU order.
    pub async fn flush_access(&self) -> Result<(), StorageError> {
        let digests: Vec<String> = self.accessed.lock().unwrap_or_else(|e| e.into_inner()).drain().collect();
        if digests.is_empty() {
            return Ok(());
        }
        sqlx::query(
            "UPDATE blobs SET last_accessed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') \
             WHERE digest IN (SELECT value FROM json_each($1))",
        )
        .bind(serde_json::Value::from(digests).to_string())
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Drops proxy cache rows so their blobs become unowned and the next
    /// garbage-collection pass deletes them: first everything unused for
    /// `max_idle`, then least recently used files until the cache fits in
    /// `max_bytes`. Blobs that a hosted package, an artifact or a non-cache
    /// reference also owns are never touched and do not count.
    pub async fn evict(&self, policy: EvictionPolicy) -> Result<EvictionReport, StorageError> {
        self.flush_access().await?;
        let mut report = EvictionReport::default();
        let evictable = evictable("b");
        let last_used = "COALESCE(b.last_accessed_at, b.created_at)";

        if let Some(idle) = policy.max_idle {
            let modifier = format!("-{} seconds", idle.as_secs());
            let idle_files: Vec<(String, i64)> = sqlx::query_as(&format!(
                "SELECT b.digest, b.size FROM blobs b \
                 WHERE {last_used} < strftime('%Y-%m-%dT%H:%M:%fZ','now', $1) AND {evictable}"
            ))
            .bind(&modifier)
            .fetch_all(&self.db)
            .await?;
            self.drop_cache_rows(&idle_files, &mut report).await?;
            // A used index document is revalidated within its TTL, which
            // refreshes `updated_at`, so an old one has not been used either.
            for table in INDEX_CACHE_TABLES {
                let expired = sqlx::query(&format!(
                    "DELETE FROM {table} WHERE updated_at < strftime('%Y-%m-%dT%H:%M:%fZ','now', $1)"
                ))
                .bind(&modifier)
                .execute(&self.db)
                .await?;
                report.expired_index_documents += expired.rows_affected();
            }
        }

        let total: i64 = sqlx::query_scalar(&format!("SELECT CAST(COALESCE(SUM(b.size), 0) AS BIGINT) FROM blobs b WHERE {evictable}"))
            .fetch_one(&self.db)
            .await?;
        let mut total = total.max(0) as u64;
        if let Some(max_bytes) = policy.max_bytes.filter(|max| total > *max) {
            // ponytail: loads every candidate; page through them if the cache holds millions of files.
            let candidates: Vec<(String, i64)> = sqlx::query_as(&format!(
                "SELECT b.digest, b.size FROM blobs b WHERE {evictable} ORDER BY {last_used}, b.created_at"
            ))
            .fetch_all(&self.db)
            .await?;
            let mut chosen = Vec::new();
            for (digest, size) in candidates {
                if total <= max_bytes {
                    break;
                }
                total = total.saturating_sub(size.max(0) as u64);
                chosen.push((digest, size));
            }
            self.drop_cache_rows(&chosen, &mut report).await?;
        }
        report.cache_bytes = total;
        Ok(report)
    }

    /// Drops the proxy cache rows of `digest` with their references, unless
    /// something that cannot be fetched again (a hosted package) owns it too.
    async fn forget_cached(&self, digest: &str) -> Result<(), StorageError> {
        let cached: Option<(String, i64)> = sqlx::query_as(&format!("SELECT b.digest, b.size FROM blobs b WHERE b.digest = $1 AND {}", evictable("b")))
            .bind(digest).fetch_optional(&self.db).await?;
        let Some(cached) = cached else { return Ok(()) };
        self.drop_cache_rows(&[cached], &mut EvictionReport::default()).await?;
        for (owner_type, _, _) in CACHE_REFERENCES {
            sqlx::query("DELETE FROM blob_references WHERE digest = $1 AND owner_type = $2")
                .bind(digest).bind(owner_type).execute(&self.db).await?;
        }
        Ok(())
    }

    async fn drop_cache_rows(&self, files: &[(String, i64)], report: &mut EvictionReport) -> Result<(), StorageError> {
        if files.is_empty() {
            return Ok(());
        }
        let digests = serde_json::Value::from(files.iter().map(|(digest, _)| digest.as_str()).collect::<Vec<_>>()).to_string();
        let mut transaction = self.db.begin().await?;
        for table in CACHE_TABLES {
            sqlx::query(&format!("DELETE FROM {table} WHERE digest IN (SELECT value FROM json_each($1))"))
                .bind(&digests)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        report.evicted_files += files.len() as u64;
        report.evicted_bytes += files.iter().map(|(_, size)| size.max(&0)).sum::<i64>() as u64;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn exists(&self, digest: &str) -> Result<bool, StorageError> {
        match self.open(digest).await {
            Ok(_) => Ok(true),
            Err(StorageError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Full read-back verification, intended for audits and background jobs,
    /// not for the hot path of every download.
    #[allow(dead_code)]
    pub async fn verify(&self, digest: &str) -> Result<bool, StorageError> {
        let metadata = self.metadata(digest).await?.ok_or(StorageError::NotFound)?;
        let expected = Digest::parse(&metadata.digest)?;
        let (actual, size) = self.hash_object(&storage_key_for(expected.as_str())).await?;
        Ok(metadata.size >= 0 && size == metadata.size as u64 && actual == expected.as_str())
    }

    pub async fn add_reference(&self, digest: &str, owner_type: &str, owner_id: &str) -> Result<(), StorageError> {
        let digest = Digest::parse(digest)?;
        let result = sqlx::query(
            "INSERT INTO blob_references (digest, owner_type, owner_id) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING"
        ).bind(digest.as_str()).bind(owner_type).bind(owner_id).execute(&self.db).await?;
        if result.rows_affected() == 0 {
            let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM blobs WHERE digest = $1")
                .bind(digest.as_str()).fetch_optional(&self.db).await?;
            if exists.is_none() { return Err(StorageError::NotFound); }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn remove_reference(&self, digest: &str, owner_type: &str, owner_id: &str) -> Result<(), StorageError> {
        let digest = Digest::parse(digest)?;
        sqlx::query("DELETE FROM blob_references WHERE digest = $1 AND owner_type = $2 AND owner_id = $3")
            .bind(digest.as_str()).bind(owner_type).bind(owner_id).execute(&self.db).await?;
        Ok(())
    }

    /// Deletes blobs that no owner references and that are older than `grace`,
    /// then sweeps filesystem objects and temporary files that lost their
    /// catalog row. The blob row is the commit point: deleting files first
    /// would leave downloadable rows pointing at nothing, so rows are removed
    /// first and any leftover file is reclaimed by the orphan sweep on a later
    /// pass. Every deletion re-checks ownership inside the same statement, so a
    /// concurrent owner insert wins.
    pub async fn collect_garbage(&self, grace: Duration) -> Result<StorageGcReport, StorageError> {
        let modifier = format!("-{} seconds", grace.as_secs());
        let mut report = StorageGcReport::default();

        // Drop references whose proxy cache row disappeared (for example
        // because the repository was deleted). Other owner types are opaque and
        // left untouched.
        let stale = CACHE_REFERENCES
            .iter()
            .map(|(owner_type, table, owner_id)| {
                format!("(owner_type = '{owner_type}' AND owner_id NOT IN (SELECT {owner_id} FROM {table}))")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let pruned = sqlx::query(&format!("DELETE FROM blob_references WHERE {stale}"))
            .execute(&self.db)
            .await?;
        report.pruned_references = pruned.rows_affected();

        let unreferenced = unowned("b");

        let young_sql = format!(
            "SELECT count(*) FROM blobs b WHERE b.created_at > strftime('%Y-%m-%dT%H:%M:%fZ','now', $1) AND {unreferenced}"
        );
        report.skipped_young_objects = sqlx::query_scalar::<_, i64>(&young_sql)
            .bind(&modifier)
            .fetch_one(&self.db)
            .await? as u64;

        let candidates_sql = format!(
            "SELECT b.digest, b.storage_key FROM blobs b WHERE b.created_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now', $1) AND {unreferenced}"
        );
        let candidates = sqlx::query_as::<_, (String, String)>(&candidates_sql)
            .bind(&modifier)
            .fetch_all(&self.db)
            .await?;

        let delete_sql = format!(
            "DELETE FROM blobs WHERE digest = $1 AND created_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now', $2) AND {}",
            unowned("blobs")
        );
        for (digest, storage_key) in candidates {
            match sqlx::query(&delete_sql)
                .bind(&digest)
                .bind(&modifier)
                .execute(&self.db)
                .await
            {
                Ok(result) if result.rows_affected() == 0 => continue,
                Ok(_) => report.deleted_blobs += 1,
                Err(error) => {
                    report.failures.push(format!("failed to delete blob {digest}: {error}"));
                    continue;
                }
            }
            if safe_key(&storage_key).is_none() {
                report.failures.push(format!("refusing to delete unsafe storage key for {digest}"));
                continue;
            }
            match self.remove_object(&storage_key).await {
                Ok(true) => report.deleted_objects += 1,
                Ok(false) => report.skipped_missing_objects += 1,
                Err(error) => {
                    // The row is gone, so the next orphan sweep retries the file.
                    report.failures.push(format!("failed to remove object {storage_key}: {error}"));
                }
            }
        }

        let catalogued: HashSet<String> = sqlx::query_scalar::<_, String>("SELECT storage_key FROM blobs")
            .fetch_all(&self.db)
            .await?
            .into_iter()
            .collect();

        for (key, modified) in self.list_objects().await? {
            if catalogued.contains(&key) || !older_than(modified, grace) {
                continue;
            }
            match self.remove_object(&key).await {
                Ok(true) => report.swept_orphan_objects += 1,
                Ok(false) => {}
                Err(error) => report.failures.push(format!("failed to remove orphan {key}: {error}")),
            }
        }

        let mut temporary = fs::read_dir(self.root.join(".tmp")).await?;
        while let Some(entry) = temporary.next_entry().await? {
            if !entry.file_type().await?.is_file() {
                continue;
            }
            if !expired(&entry.path(), grace).await? {
                continue;
            }
            match fs::remove_file(entry.path()).await {
                Ok(()) => report.removed_temporary_files += 1,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => report.failures.push(format!(
                    "failed to remove temporary file {}: {error}",
                    entry.file_name().to_string_lossy()
                )),
            }
        }

        Ok(report)
    }

    /// Audits the catalog against the filesystem without deleting anything.
    /// The operation reads every catalogued object and is intended for startup
    /// maintenance or an explicit administrative job, not the download path.
    pub async fn audit(&self) -> Result<StorageAuditReport, StorageError> {
        let rows = sqlx::query_as::<_, BlobMetadata>(
            "SELECT digest, size, storage_key, content_type, created_at FROM blobs ORDER BY digest"
        ).fetch_all(&self.db).await?;

        let mut report = StorageAuditReport { catalog_entries: rows.len(), ..Default::default() };
        let mut catalogued_keys = HashSet::with_capacity(rows.len());

        for metadata in rows {
            let digest = match Digest::parse(&metadata.digest) {
                Ok(value) => value,
                Err(_) => {
                    report.corrupt_objects.push(metadata.digest);
                    continue;
                }
            };
            let expected_key = storage_key_for(digest.as_str());
            if metadata.storage_key != expected_key {
                report.corrupt_objects.push(metadata.digest);
                continue;
            }
            catalogued_keys.insert(expected_key.clone());
            match self.hash_object(&expected_key).await {
                Ok((actual_digest, actual_size))
                    if metadata.size >= 0 && actual_digest == digest.as_str() && actual_size == metadata.size as u64 => {
                        report.verified_objects += 1;
                    }
                Ok(_) => report.corrupt_objects.push(metadata.digest),
                Err(error) if matches!(&error, StorageError::Io(io_error) if io_error.kind() == io::ErrorKind::NotFound) => {
                    report.missing_objects.push(metadata.digest);
                }
                Err(error) => return Err(error),
            }
        }

        for (key, _) in self.list_objects().await? {
            if !catalogued_keys.contains(&key) {
                report.orphan_objects.push(key);
            }
        }
        let mut temporary_entries = fs::read_dir(self.root.join(".tmp")).await?;
        while let Some(entry) = temporary_entries.next_entry().await? {
            if entry.file_type().await?.is_file() {
                report.temporary_files.push(entry.file_name().to_string_lossy().into_owned());
            }
        }

        report.orphan_objects.sort();
        report.missing_objects.sort();
        report.corrupt_objects.sort();
        report.temporary_files.sort();
        Ok(report)
    }

    /// Audits the catalog and repairs what can be repaired safely.
    ///
    /// A blob whose catalog row no longer matches the filesystem is deleted,
    /// together with its object file, only when nothing references it.
    /// Proxy cache rows do not count: they are dropped, and the file is fetched
    /// again on its next request. Other referenced breakage is reported in
    /// `unrepaired` because the bytes cannot be restored. A wrong
    /// `storage_key` is repointed when the expected object verifies. Orphan
    /// objects and `.tmp` leftovers are removed only after `grace`.
    pub async fn repair(&self, grace: Duration) -> Result<StorageRepairReport, StorageError> {
        let audit = self.audit().await?;
        let mut report = StorageRepairReport { audit, ..Default::default() };

        let broken: Vec<String> = report
            .audit
            .missing_objects
            .iter()
            .chain(&report.audit.corrupt_objects)
            .cloned()
            .collect();
        for digest in broken {
            self.repair_blob(&digest, &mut report).await;
        }

        // A repointed row (or a concurrent publish) can make an entry from the
        // audit snapshot live again, so re-read the catalog before sweeping.
        let catalogued: HashSet<String> =
            sqlx::query_scalar::<_, String>("SELECT storage_key FROM blobs")
                .fetch_all(&self.db)
                .await?
                .into_iter()
                .collect();
        for relative in report.audit.orphan_objects.clone() {
            if catalogued.contains(&relative) {
                continue;
            }
            let age = self.object_expired(&relative, grace).await;
            if !old_enough(age, &relative, &mut report) {
                continue;
            }
            match self.remove_object(&relative).await {
                Ok(_) => report.swept_orphan_objects += 1,
                Err(error) => report
                    .failures
                    .push(format!("failed to remove orphan {relative}: {error}")),
            }
        }

        for name in report.audit.temporary_files.clone() {
            let path = self.root.join(".tmp").join(&name);
            if !old_enough(expired(&path, grace).await, &name, &mut report) {
                continue;
            }
            match fs::remove_file(&path).await {
                Ok(()) => report.removed_temporary_files += 1,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => report
                    .failures
                    .push(format!("failed to remove temporary file {name}: {error}")),
            }
        }

        Ok(report)
    }

    async fn repair_blob(&self, digest: &str, report: &mut StorageRepairReport) {
        let row = match sqlx::query_as::<_, BlobMetadata>(
            "SELECT digest, size, storage_key, content_type, created_at FROM blobs WHERE digest = $1",
        )
        .bind(digest)
        .fetch_optional(&self.db)
        .await
        {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(error) => {
                report
                    .failures
                    .push(format!("failed to load blob {digest}: {error}"));
                return;
            }
        };

        let parsed = match Digest::parse(&row.digest) {
            Ok(value) => value,
            Err(_) => {
                report.unrepaired.push(row.digest);
                return;
            }
        };
        let expected_key = storage_key_for(parsed.as_str());
        if row.storage_key != expected_key
            && let Ok((actual, size)) = self.hash_object(&expected_key).await
                && actual == parsed.as_str()
                && row.size >= 0
                && size == row.size as u64
            {
                match sqlx::query("UPDATE blobs SET storage_key = $1 WHERE digest = $2")
                    .bind(&expected_key)
                    .bind(&row.digest)
                    .execute(&self.db)
                    .await
                {
                    Ok(_) => report.repaired_storage_keys += 1,
                    Err(error) => report.failures.push(format!(
                        "failed to repoint storage key for {}: {error}",
                        row.digest
                    )),
                }
                return;
            }

        if let Err(error) = self.forget_cached(&row.digest).await {
            report.failures.push(format!("failed to drop cache rows of {}: {error}", row.digest));
            return;
        }
        match blob_referenced(&self.db, &row.digest).await {
            Ok(true) => {
                report.unrepaired.push(row.digest);
                return;
            }
            Ok(false) => {}
            Err(error) => {
                report.failures.push(format!(
                    "failed to check owners of {}: {error}",
                    row.digest
                ));
                return;
            }
        }

        // Ownership is re-checked inside DELETE, so a concurrent reference wins.
        match sqlx::query(&format!("DELETE FROM blobs WHERE digest = $1 AND {}", unowned("blobs")))
            .bind(&row.digest)
            .execute(&self.db)
            .await
        {
            Ok(result) if result.rows_affected() == 0 => return,
            Ok(_) => report.pruned_catalog_rows += 1,
            Err(error) => {
                report.failures.push(format!(
                    "failed to prune catalog row {}: {error}",
                    row.digest
                ));
                return;
            }
        }

        if safe_key(&row.storage_key).is_none() {
            report.failures.push(format!(
                "refusing to delete unsafe storage key for {}",
                row.digest
            ));
            return;
        }
        match self.remove_object(&row.storage_key).await {
            Ok(true) => report.removed_objects += 1,
            Ok(false) => {}
            Err(error) => report
                .failures
                .push(format!("failed to remove object {}: {error}", row.storage_key)),
        }
    }
}

/// Tables whose rows own a blob through their `digest` column. Every deletion
/// re-checks all of them inside the `DELETE`, so a concurrent owner wins.
const OWNER_TABLES: [&str; 10] = [
    "blob_references",
    "artifacts",
    "npm_tarball_cache",
    "pypi_file_cache",
    "cargo_crate_cache",
    "go_file_cache",
    "cargo_hosted_versions",
    "pypi_hosted_files",
    "npm_hosted_versions",
    "go_hosted_versions",
];

/// Proxy caches that also register a `blob_references` row:
/// `(owner_type, cache table, owner_id expression over that table)`. Such a
/// reference is stale once its cache row is gone, for example after the
/// repository was deleted. Other owner types are opaque and never pruned.
const CACHE_REFERENCES: [(&str, &str, &str); 4] = [
    ("npm_tarball", "npm_tarball_cache", "repository_id || ':' || package_name || ':' || filename"),
    ("pypi_file", "pypi_file_cache", "repository_id || ':' || project || ':' || filename"),
    ("cargo_crate", "cargo_crate_cache", "repository_id || ':' || name || ':' || version"),
    ("go_file", "go_file_cache", "repository_id || ':' || path"),
];

/// Proxy caches: dropping a row only costs a refetch from the upstream.
const CACHE_TABLES: [&str; 4] = ["npm_tarball_cache", "pypi_file_cache", "cargo_crate_cache", "go_file_cache"];

/// Cached upstream index documents, stored in the database rather than as blobs.
const INDEX_CACHE_TABLES: [&str; 4] = ["npm_package_cache", "pypi_project_cache", "cargo_index_cache", "go_index_cache"];

/// SQL condition: `{blob}` is held by a proxy cache and by nothing that must
/// be kept (hosted packages, artifacts, references other than cache ones).
fn evictable(blob: &str) -> String {
    let owned_by = |table: &str| format!("EXISTS (SELECT 1 FROM {table} o WHERE o.digest = {blob}.digest)");
    let cached = CACHE_TABLES.iter().map(|table| owned_by(table)).collect::<Vec<_>>().join(" OR ");
    let cache_types = CACHE_REFERENCES.iter().map(|(owner_type, _, _)| format!("'{owner_type}'")).collect::<Vec<_>>().join(", ");
    let pinned = OWNER_TABLES
        .iter()
        .filter(|table| !CACHE_TABLES.contains(table) && **table != "blob_references")
        .map(|table| owned_by(table))
        .chain(std::iter::once(format!(
            "EXISTS (SELECT 1 FROM blob_references o WHERE o.digest = {blob}.digest AND o.owner_type NOT IN ({cache_types}))"
        )))
        .collect::<Vec<_>>()
        .join(" OR ");
    format!("({cached}) AND NOT ({pinned})")
}

/// SQL condition: no owner row points at `{blob}.digest`.
fn unowned(blob: &str) -> String {
    OWNER_TABLES
        .iter()
        .map(|table| format!("NOT EXISTS (SELECT 1 FROM {table} o WHERE o.digest = {blob}.digest)"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

async fn blob_referenced(db: &AnyPool, digest: &str) -> Result<bool, sqlx::Error> {
    let unowned: i64 = sqlx::query_scalar(&format!(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM blobs WHERE digest = $1 AND {}) THEN 1 ELSE 0 END",
        unowned("blobs")
    ))
    .bind(digest)
    .fetch_one(db)
    .await?;
    Ok(unowned == 0)
}

/// Rejects absolute paths and `..` so a corrupted catalog row can never make
/// maintenance delete outside the storage root (or the bucket prefix).
fn safe_key(key: &str) -> Option<&str> {
    let relative = Path::new(key);
    if key.is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(key)
}

/// Age check used by repair sweeps; counts skipped young files instead of
/// failing the whole pass.
fn old_enough(age: Result<bool, StorageError>, name: &str, report: &mut StorageRepairReport) -> bool {
    match age {
        Ok(true) => true,
        Ok(false) => {
            report.skipped_young_objects += 1;
            false
        }
        Err(error) if matches!(&error, StorageError::Io(io_error) if io_error.kind() == io::ErrorKind::NotFound) => false,
        Err(error) => {
            report.failures.push(format!("failed to inspect {name}: {error}"));
            false
        }
    }
}

/// The object's place in the bucket: `<prefix>/<key>`.
fn object_path(prefix: &str, key: &str) -> ObjectPath {
    if prefix.is_empty() { ObjectPath::from(key) } else { ObjectPath::from(format!("{prefix}/{key}")) }
}

/// Sends a finished temporary file to S3: one `PUT` when small, else a
/// multipart upload with a few parts in flight. A failed multipart upload is
/// aborted so the bucket keeps no parts.
async fn upload(store: &AmazonS3, location: &ObjectPath, temp_path: &Path, size: u64) -> Result<(), StorageError> {
    let mut file = fs::File::open(temp_path).await?;
    if size <= S3_PART_SIZE as u64 {
        let mut bytes = Vec::with_capacity(size as usize);
        file.read_to_end(&mut bytes).await?;
        store.put(location, PutPayload::from(bytes)).await?;
        return Ok(());
    }
    let mut writer = WriteMultipart::new_with_chunk_size(store.put_multipart(location).await?, S3_PART_SIZE);
    let mut buffer = vec![0_u8; CHUNK_SIZE];
    let written: Result<(), StorageError> = async {
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 { return Ok(()); }
            writer.wait_for_capacity(4).await?;
            writer.write(&buffer[..read]);
        }
    }.await;
    match written {
        Ok(()) => { writer.finish().await?; Ok(()) }
        Err(error) => { let _ = writer.abort().await; Err(error) }
    }
}

fn storage_key_for(digest: &str) -> String {
    format!("sha256/{}/{}/{}", &digest[0..2], &digest[2..4], digest)
}

/// True when the file is at least `grace` old, so a just-written object that
/// has not been catalogued yet is never swept.
async fn expired(path: &Path, grace: Duration) -> Result<bool, StorageError> {
    Ok(older_than(fs::metadata(path).await?.modified()?, grace))
}

fn older_than(modified: SystemTime, grace: Duration) -> bool {
    modified.elapsed().map(|elapsed| elapsed >= grace).unwrap_or(false)
}

async fn hash_file(path: &Path) -> Result<(String, u64), StorageError> {
    let mut file = fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = vec![0_u8; CHUNK_SIZE];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 { break; }
        hasher.update(&buffer[..read]);
        size = size.checked_add(read as u64)
            .ok_or_else(|| StorageError::Inconsistent("object size overflow during verification".into()))?;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The S3 backend end to end, against `VECTRA_TEST_S3_BUCKET` (skipped without it).
    #[tokio::test]
    async fn s3_objects_publish_serve_and_get_collected() {
        let Some(config) = crate::testing::s3(None) else { return };
        let dir = tempfile::tempdir().unwrap();
        let database = crate::testing::database(&dir.path().join("test.db").to_string_lossy()).await;
        let db = crate::state::open_database(&database, 2).await.unwrap();
        let storage = BlobStorage::new(dir.path().join("tmp"), db.clone(), Some(&config)).await.unwrap();
        let read = |body: BlobBody| async move {
            let BlobBody::Stream(stream) = body else { panic!("expected a stream") };
            stream.try_fold(Vec::new(), |mut all, chunk| async move { all.extend_from_slice(&chunk); Ok(all) }).await.unwrap()
        };

        let small = storage.put(&b"hello s3"[..], None).await.unwrap();
        assert_eq!(storage.put(&b"hello s3"[..], None).await.unwrap().digest, small.digest, "same bytes, same object");
        assert_eq!(&read(storage.open(&small.digest).await.unwrap().1).await[..], b"hello s3");

        // Larger than one part: a multipart upload.
        let large_bytes: Vec<u8> = (0..S3_PART_SIZE + 3 * CHUNK_SIZE + 17).map(|i| (i % 251) as u8).collect();
        let large = storage.put(&large_bytes[..], None).await.unwrap();
        assert_eq!(large.size as usize, large_bytes.len());
        assert_eq!(read(storage.open(&large.digest).await.unwrap().1).await, large_bytes);
        assert!(std::fs::read_dir(dir.path().join("tmp/.tmp")).unwrap().next().is_none(), "temporary files removed");

        let audit = storage.audit().await.unwrap();
        assert_eq!((audit.verified_objects, audit.orphan_objects.len()), (2, 0), "{audit:?}");

        // A signed URL serves the same bytes without Vectra in the path.
        let redirecting = BlobStorage::new(dir.path().join("tmp"), db.clone(), Some(&crate::config::S3Config { redirect_seconds: 60, ..config.clone() })).await.unwrap();
        let BlobBody::Redirect(url) = redirecting.open(&small.digest).await.unwrap().1 else { panic!("expected a redirect") };
        assert_eq!(&reqwest::get(url).await.unwrap().bytes().await.unwrap()[..], b"hello s3");

        // A lost object: audit reports it, repair drops the unreferenced row.
        assert!(storage.remove_object(&small.storage_key).await.unwrap());
        assert_eq!(storage.audit().await.unwrap().missing_objects, vec![small.digest.clone()]);
        let repair = storage.repair(Duration::ZERO).await.unwrap();
        assert_eq!(repair.pruned_catalog_rows, 1, "{repair:?}");
        assert!(storage.metadata(&small.digest).await.unwrap().is_none());

        // An object whose row is gone is an orphan; GC sweeps it after the grace period.
        sqlx::query("DELETE FROM blobs WHERE digest = $1").bind(&large.digest).execute(&db).await.unwrap();
        assert_eq!(storage.audit().await.unwrap().orphan_objects, vec![large.storage_key.clone()]);
        let gc = storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert_eq!(gc.swept_orphan_objects, 1, "{gc:?}");
        assert!(storage.list_objects().await.unwrap().is_empty());
    }

    async fn test_storage() -> (tempfile::TempDir, BlobStorage) {
        let dir = tempfile::tempdir().unwrap();
        let database = crate::testing::database(&dir.path().join("test.db").to_string_lossy()).await;
        let db = crate::state::open_database(&database, 1).await.unwrap();
        let storage = BlobStorage::new(dir.path().join("objects"), db, None).await.unwrap();
        (dir, storage)
    }

    #[tokio::test]
    async fn streams_and_deduplicates_content() {
        let (_dir, storage) = test_storage().await;
        let first = storage.put(&b"vectra storage test"[..], Some("text/plain")).await.unwrap();
        let second = storage.put(&b"vectra storage test"[..], None).await.unwrap();
        assert_eq!(first.digest, second.digest);
        assert_eq!(first.size, 19);
        assert!(storage.verify(&first.digest).await.unwrap());
        assert!(storage.exists(&first.digest).await.unwrap());
    }

    #[tokio::test]
    async fn references_are_idempotent() {
        let (_dir, storage) = test_storage().await;
        let blob = storage.put(&b"ref test"[..], None).await.unwrap();
        storage.add_reference(&blob.digest, "test", "1").await.unwrap();
        storage.add_reference(&blob.digest, "test", "1").await.unwrap();
        storage.remove_reference(&blob.digest, "test", "1").await.unwrap();
    }

    #[tokio::test]
    async fn audit_reports_orphans_and_missing_objects_without_deleting() {
        let (_dir, storage) = test_storage().await;
        let blob = storage.put(&b"catalogued object"[..], None).await.unwrap();
        let orphan_digest = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let orphan_path = storage.root.join(storage_key_for(orphan_digest));
        fs::create_dir_all(orphan_path.parent().unwrap()).await.unwrap();
        fs::write(&orphan_path, b"orphan").await.unwrap();

        let report = storage.audit().await.unwrap();
        assert_eq!(report.catalog_entries, 1);
        assert_eq!(report.verified_objects, 1);
        assert_eq!(report.orphan_objects, vec![storage_key_for(orphan_digest)]);
        assert!(storage.exists(&blob.digest).await.unwrap());

        let object_path = storage.root.join(storage_key_for(&blob.digest));
        fs::remove_file(object_path).await.unwrap();
        let report = storage.audit().await.unwrap();
        assert_eq!(report.missing_objects, vec![blob.digest]);
        assert!(orphan_path.exists());
    }

    async fn add_repository(storage: &BlobStorage, id: &str, name: &str) {
        sqlx::query("INSERT INTO repositories (id, name, format, kind) VALUES ($1, $2, 'npm', 'proxy')")
            .bind(id).bind(name)
            .execute(&storage.db).await.unwrap();
    }

    #[tokio::test]
    async fn gc_keeps_owned_blobs_and_removes_unreferenced_ones() {
        let (_dir, storage) = test_storage().await;
        add_repository(&storage, "repo", "repo").await;

        let referenced = storage.put(&b"referenced object"[..], None).await.unwrap();
        storage.add_reference(&referenced.digest, "test", "owner").await.unwrap();

        let artifact = storage.put(&b"artifact object"[..], None).await.unwrap();
        sqlx::query("INSERT INTO artifacts (id, repository_id, package_name, filename, digest) VALUES ('a1', 'repo', 'pkg', 'pkg.tgz', $1)")
            .bind(&artifact.digest).execute(&storage.db).await.unwrap();

        let cached = storage.put(&b"npm cached object"[..], None).await.unwrap();
        sqlx::query("INSERT INTO npm_tarball_cache (repository_id, package_name, filename, digest, upstream_url) VALUES ('repo', 'pkg', 'pkg.tgz', $1, 'https://registry.npmjs.org/pkg/-/pkg.tgz')")
            .bind(&cached.digest).execute(&storage.db).await.unwrap();
        storage.add_reference(&cached.digest, "npm_tarball", "repo:pkg:pkg.tgz").await.unwrap();

        let garbage = storage.put(&b"garbage object"[..], None).await.unwrap();
        let garbage_path = storage.root.join(storage_key_for(&garbage.digest));
        assert!(garbage_path.exists());

        let report = storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert_eq!(report.deleted_blobs, 1, "report: {report:?}");
        assert_eq!(report.deleted_objects, 1);
        assert!(!garbage_path.exists());
        assert!(!storage.exists(&garbage.digest).await.unwrap());
        for kept in [&referenced, &artifact, &cached] {
            assert!(storage.exists(&kept.digest).await.unwrap(), "missing {}", kept.digest);
        }
        assert!(storage.audit().await.unwrap().orphan_objects.is_empty());
    }

    #[tokio::test]
    async fn gc_respects_the_grace_period() {
        let (_dir, storage) = test_storage().await;
        let young = storage.put(&b"young object"[..], None).await.unwrap();
        storage.add_reference(&young.digest, "test", "owner").await.unwrap();
        let young_garbage = storage.put(&b"young garbage object"[..], None).await.unwrap();
        let young_garbage_path = storage.root.join(storage_key_for(&young_garbage.digest));
        let orphan_path = storage.root.join(storage_key_for("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        fs::create_dir_all(orphan_path.parent().unwrap()).await.unwrap();
        fs::write(&orphan_path, b"orphan").await.unwrap();
        let temporary = storage.root.join(".tmp").join("incomplete.part");
        fs::write(&temporary, b"partial").await.unwrap();

        let report = storage.collect_garbage(Duration::from_secs(3600)).await.unwrap();
        assert_eq!(report.deleted_blobs, 0);
        assert_eq!(report.skipped_young_objects, 1);
        assert_eq!(report.swept_orphan_objects, 0);
        assert_eq!(report.removed_temporary_files, 0);
        assert!(young_garbage_path.exists());
        assert!(orphan_path.exists());
        assert!(temporary.exists());

        let report = storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert_eq!(report.deleted_blobs, 1);
        assert_eq!(report.deleted_objects, 1);
        assert_eq!(report.swept_orphan_objects, 1);
        assert_eq!(report.removed_temporary_files, 1);
        assert!(!young_garbage_path.exists());
        assert!(!orphan_path.exists());
        assert!(!temporary.exists());
    }

    #[tokio::test]
    async fn gc_prunes_stale_npm_references_and_missing_objects() {
        let (_dir, storage) = test_storage().await;
        add_repository(&storage, "repo", "repo").await;

        let orphaned = storage.put(&b"orphaned reference"[..], None).await.unwrap();
        storage.add_reference(&orphaned.digest, "npm_tarball", "repo:gone:gone.tgz").await.unwrap();

        let missing_digest = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        sqlx::query("INSERT INTO blobs (digest, size, storage_key) VALUES ($1, 1, $2)")
            .bind(missing_digest)
            .bind(storage_key_for(missing_digest))
            .execute(&storage.db).await.unwrap();

        let report = storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert_eq!(report.pruned_references, 1, "report: {report:?}");
        assert_eq!(report.deleted_blobs, 2);
        assert_eq!(report.deleted_objects, 1);
        assert_eq!(report.skipped_missing_objects, 1);
        assert!(!storage.exists(&orphaned.digest).await.unwrap());
        let references: i64 = sqlx::query_scalar("SELECT count(*) FROM blob_references")
            .fetch_one(&storage.db).await.unwrap();
        assert_eq!(references, 0);
    }

    #[tokio::test]
    async fn gc_keeps_proxy_cache_files_until_their_cache_row_goes() {
        let (_dir, storage) = test_storage().await;
        add_repository(&storage, "repo", "repo").await;
        let wheel = storage.put(&b"wheel bytes"[..], None).await.unwrap();
        sqlx::query("INSERT INTO pypi_file_cache (repository_id, project, filename, digest, upstream_url) VALUES ('repo', 'demo', 'demo.whl', $1, 'https://files.pythonhosted.org/demo.whl')")
            .bind(&wheel.digest).execute(&storage.db).await.unwrap();
        storage.add_reference(&wheel.digest, "pypi_file", "repo:demo:demo.whl").await.unwrap();
        let krate = storage.put(&b"crate bytes"[..], None).await.unwrap();
        sqlx::query("INSERT INTO cargo_crate_cache (repository_id, name, version, digest, upstream_url) VALUES ('repo', 'demo', '1.0.0', $1, 'https://static.crates.io/crates/demo/1.0.0/download')")
            .bind(&krate.digest).execute(&storage.db).await.unwrap();
        storage.add_reference(&krate.digest, "cargo_crate", "repo:demo:1.0.0").await.unwrap();

        let report = storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert_eq!((report.pruned_references, report.deleted_blobs), (0, 0), "report: {report:?}");

        // Deleting the repository cascades to the cache rows; the references
        // are then stale and the blobs become collectable.
        sqlx::query("DELETE FROM repositories WHERE id = 'repo'").execute(&storage.db).await.unwrap();
        let report = storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert_eq!((report.pruned_references, report.deleted_blobs), (2, 2), "report: {report:?}");
        for blob in [&wheel, &krate] {
            assert!(!storage.exists(&blob.digest).await.unwrap());
        }
    }

    #[tokio::test]
    async fn eviction_drops_least_recently_used_cache_files_and_never_hosted_ones() {
        let (_dir, storage) = test_storage().await;
        add_repository(&storage, "repo", "repo").await;
        let cache = |name: &'static str, digest: String| {
            let db = storage.db.clone();
            async move {
                sqlx::query("INSERT INTO npm_tarball_cache (repository_id, package_name, filename, digest, upstream_url) VALUES ('repo', $1, $2, $3, 'https://registry.npmjs.org/x.tgz')")
                    .bind(name).bind(format!("{name}.tgz")).bind(digest).execute(&db).await.unwrap();
            }
        };
        let used_days_ago = |digest: String, days: i64| {
            let db = storage.db.clone();
            async move {
                sqlx::query("UPDATE blobs SET last_accessed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now', $1) WHERE digest = $2")
                    .bind(format!("-{days} days")).bind(digest).execute(&db).await.unwrap();
            }
        };
        let mut files = Vec::new();
        for (name, days) in [("a", 30), ("b", 20), ("c", 10)] {
            let blob = storage.put(format!("tarball {name}").as_bytes(), None).await.unwrap();
            cache(name, blob.digest.clone()).await;
            used_days_ago(blob.digest.clone(), days).await;
            files.push(blob);
        }
        // Same bytes cached by the proxy and published to a hosted repository.
        let shared = storage.put(&b"published and cached"[..], None).await.unwrap();
        cache("shared", shared.digest.clone()).await;
        used_days_ago(shared.digest.clone(), 40).await;
        sqlx::query("INSERT INTO cargo_hosted_versions (repository_id, name, version, index_entry, digest) VALUES ('repo', 'demo', '1.0.0', '{}', $1)")
            .bind(&shared.digest).execute(&storage.db).await.unwrap();

        // Serving `a` makes it the most recently used once access is flushed.
        storage.open(&files[0].digest).await.unwrap();
        let size = files[0].size as u64;
        let report = storage.evict(EvictionPolicy { max_bytes: Some(size + 1), max_idle: None }).await.unwrap();
        assert_eq!((report.evicted_files, report.evicted_bytes, report.cache_bytes), (2, 2 * size, size), "{report:?}");
        storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert!(storage.exists(&files[0].digest).await.unwrap(), "recently served file stays");
        for evicted in &files[1..] {
            assert!(!storage.exists(&evicted.digest).await.unwrap(), "least recently used files go first");
        }
        assert!(storage.exists(&shared.digest).await.unwrap(), "hosted bytes are never evicted");
        let shared_cached: i64 = sqlx::query_scalar("SELECT count(*) FROM npm_tarball_cache WHERE digest = $1")
            .bind(&shared.digest).fetch_one(&storage.db).await.unwrap();
        assert_eq!(shared_cached, 1, "nor are their cache rows");

        // Idle retention: files and index documents unused for longer go.
        // (`exists` above served the file too; record that before backdating it.)
        storage.flush_access().await.unwrap();
        used_days_ago(files[0].digest.clone(), 3).await;
        for (package, days) in [("old", 5), ("fresh", 0)] {
            sqlx::query("INSERT INTO npm_package_cache (repository_id, package_name, variant, metadata_json, expires_at, updated_at) VALUES ('repo', $1, 'default', '{}', strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now', $2))")
                .bind(package).bind(format!("-{days} days")).execute(&storage.db).await.unwrap();
        }
        let idle = EvictionPolicy { max_bytes: None, max_idle: Some(Duration::from_secs(2 * 86_400)) };
        let report = storage.evict(idle).await.unwrap();
        assert_eq!((report.evicted_files, report.expired_index_documents, report.cache_bytes), (1, 1, 0), "{report:?}");
        let left: Vec<String> = sqlx::query_scalar("SELECT package_name FROM npm_package_cache").fetch_all(&storage.db).await.unwrap();
        assert_eq!(left, ["fresh"]);
        assert_eq!(storage.evict(EvictionPolicy::default()).await.unwrap().evicted_files, 0, "no policy, no eviction");
    }

    #[tokio::test]
    async fn gc_reclaims_objects_after_a_crash_between_row_and_file_deletion() {
        let (_dir, storage) = test_storage().await;
        let blob = storage.put(&b"crashed object"[..], None).await.unwrap();
        let path = storage.root.join(storage_key_for(&blob.digest));
        // Simulate a crash after the blob row was committed but before the file
        // was unlinked: the next pass must remove the catalogueless file.
        sqlx::query("DELETE FROM blobs WHERE digest = $1").bind(&blob.digest)
            .execute(&storage.db).await.unwrap();
        assert!(path.exists());

        let report = storage.collect_garbage(Duration::ZERO).await.unwrap();
        assert_eq!(report.swept_orphan_objects, 1);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn repair_prunes_unreferenced_missing_and_corrupt_blobs() {
        let (_dir, storage) = test_storage().await;

        let missing = storage.put(&b"missing object"[..], None).await.unwrap();
        fs::remove_file(storage.root.join(storage_key_for(&missing.digest)))
            .await
            .unwrap();

        let corrupt = storage.put(&b"corrupt object"[..], None).await.unwrap();
        fs::write(storage.root.join(storage_key_for(&corrupt.digest)), b"tampered")
            .await
            .unwrap();

        let referenced = storage.put(&b"referenced object"[..], None).await.unwrap();
        storage
            .add_reference(&referenced.digest, "test", "owner")
            .await
            .unwrap();
        fs::remove_file(storage.root.join(storage_key_for(&referenced.digest)))
            .await
            .unwrap();

        let report = storage.repair(Duration::ZERO).await.unwrap();
        assert_eq!(report.pruned_catalog_rows, 2, "report: {report:?}");
        assert_eq!(report.removed_objects, 1);
        assert_eq!(report.audit.missing_objects.len(), 2);
        assert_eq!(report.audit.corrupt_objects, vec![corrupt.digest.clone()]);
        assert_eq!(report.unrepaired, vec![referenced.digest.clone()]);
        assert!(report.failures.is_empty(), "report: {report:?}");
        for digest in [&missing.digest, &corrupt.digest] {
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM blobs WHERE digest = $1")
                .bind(digest)
                .fetch_one(&storage.db)
                .await
                .unwrap();
            assert_eq!(rows, 0, "pruned row for {digest}");
        }
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM blobs WHERE digest = $1")
            .bind(&referenced.digest)
            .fetch_one(&storage.db)
            .await
            .unwrap();
        assert_eq!(kept, 1, "referenced blob must keep its catalog row");
    }

    #[tokio::test]
    async fn damaged_cache_files_are_replaced_or_forgotten() {
        let (_dir, storage) = test_storage().await;
        add_repository(&storage, "r", "npm-proxy").await;
        let bytes = &b"cached tarball"[..];
        let blob = storage.put(bytes, None).await.unwrap();
        let path = storage.root.join(storage_key_for(&blob.digest));
        if !fs::try_exists(&path).await.unwrap() { return; } // blobs in S3
        for table in ["cached", "again"] {
            sqlx::query("INSERT INTO npm_tarball_cache(repository_id, package_name, filename, digest, upstream_url) VALUES ('r', 'p', $1, $2, 'u')")
                .bind(table).bind(&blob.digest).execute(&storage.db).await.unwrap();
        }
        storage.add_reference(&blob.digest, "npm_tarball", "r:p:cached").await.unwrap();

        // Truncated: not served, and storing the same bytes again heals it.
        fs::write(&path, b"cach").await.unwrap();
        assert!(matches!(storage.open(&blob.digest).await, Err(StorageError::Inconsistent(_))));
        storage.put(bytes, None).await.unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), bytes);
        assert_eq!(std::fs::read_dir(storage.root.join(".tmp")).unwrap().count(), 0);

        // Same size, other bytes: only a scan can tell. The cache forgets the file.
        fs::write(&path, b"cached tarbaLL").await.unwrap();
        let report = storage.repair(Duration::from_secs(3600)).await.unwrap();
        assert_eq!((report.pruned_catalog_rows, report.removed_objects, report.unrepaired.len()), (1, 1, 0), "{report:?}");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM npm_tarball_cache").fetch_one(&storage.db).await.unwrap();
        assert_eq!(rows, 0);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn repair_repoints_a_wrong_storage_key() {
        let (_dir, storage) = test_storage().await;
        let blob = storage.put(&b"moved object"[..], None).await.unwrap();
        let expected = storage_key_for(&blob.digest);
        let wrong = format!("sha256/ff/ff/{}", blob.digest);
        sqlx::query("UPDATE blobs SET storage_key = $1 WHERE digest = $2")
            .bind(&wrong)
            .bind(&blob.digest)
            .execute(&storage.db)
            .await
            .unwrap();

        let report = storage.repair(Duration::ZERO).await.unwrap();
        assert_eq!(report.repaired_storage_keys, 1, "report: {report:?}");
        assert_eq!(report.audit.corrupt_objects, vec![blob.digest.clone()]);
        assert_eq!(report.pruned_catalog_rows, 0);
        assert!(report.failures.is_empty(), "report: {report:?}");
        let key: String = sqlx::query_scalar("SELECT storage_key FROM blobs WHERE digest = $1")
            .bind(&blob.digest)
            .fetch_one(&storage.db)
            .await
            .unwrap();
        assert_eq!(key, expected);
        assert!(storage.exists(&blob.digest).await.unwrap());
    }

    fn new_tee() -> (Tee, oneshot::Receiver<fs::File>, watch::Receiver<TeeProgress>) {
        let (file, file_rx) = oneshot::channel();
        let (progress, progress_rx) = watch::channel(TeeProgress::default());
        (Tee { file, progress }, file_rx, progress_rx)
    }

    async fn collect(file: fs::File, progress: watch::Receiver<TeeProgress>) -> io::Result<Vec<u8>> {
        use futures_util::TryStreamExt;
        let chunks: Vec<Vec<u8>> = follow(file, progress).try_collect().await?;
        Ok(chunks.concat())
    }

    #[tokio::test]
    async fn put_with_tee_does_not_wait_for_the_follower() {
        let (_dir, storage) = test_storage().await;
        // Several chunks; nobody reads while the store runs (a stalled client).
        let content: Vec<u8> = (0..CHUNK_SIZE * 20 + 123).map(|i| (i % 251) as u8).collect();
        let (tee, file_rx, progress_rx) = new_tee();
        let blob = tokio::time::timeout(Duration::from_secs(5), storage.put_with_tee(&mut &content[..], None, Some(tee)))
            .await.expect("store must not wait for the follower").unwrap();
        // The follower still gets every byte afterwards, from the unlinked temporary file.
        let followed = collect(file_rx.await.unwrap(), progress_rx).await.unwrap();
        assert_eq!(followed, content);
        assert_eq!(blob.size, content.len() as i64);

        // A follower that never shows up changes nothing either.
        let (tee, file_rx, progress_rx) = new_tee();
        drop((file_rx, progress_rx));
        storage.put_with_tee(&mut &b"other"[..], None, Some(tee)).await.unwrap();
    }

    #[tokio::test]
    async fn follower_reads_concurrently_and_errors_when_the_write_fails() {
        struct FailReader { sent: bool }
        impl tokio::io::AsyncRead for FailReader {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                if self.sent {
                    return std::task::Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, "boom")));
                }
                self.sent = true;
                buf.put_slice(b"partial");
                std::task::Poll::Ready(Ok(()))
            }
        }

        let (dir, storage) = test_storage().await;
        let (tee, file_rx, progress_rx) = new_tee();
        let follower = tokio::spawn(async move { collect(file_rx.await.unwrap(), progress_rx).await });
        let err = storage.put_with_tee(&mut FailReader { sent: false }, None, Some(tee)).await.unwrap_err();
        assert!(matches!(err, StorageError::Io(_)));
        assert!(follower.await.unwrap().is_err(), "a truncated object must not look complete");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM blobs").fetch_one(&storage.db).await.unwrap();
        assert_eq!(count, 0);
        assert_eq!(std::fs::read_dir(dir.path().join("objects/.tmp")).unwrap().count(), 0);

        // Following while the write is in progress yields the same bytes.
        let content: Vec<u8> = (0..CHUNK_SIZE * 3).map(|i| (i % 7) as u8).collect();
        let (tee, file_rx, progress_rx) = new_tee();
        let follower = tokio::spawn(async move { collect(file_rx.await.unwrap(), progress_rx).await });
        storage.put_with_tee(&mut &content[..], None, Some(tee)).await.unwrap();
        assert_eq!(follower.await.unwrap().unwrap(), content);
    }

    #[tokio::test]
    async fn repair_sweeps_orphans_and_temporary_files_only_after_grace() {
        let (_dir, storage) = test_storage().await;
        let orphan = storage
            .root
            .join(storage_key_for("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        fs::create_dir_all(orphan.parent().unwrap()).await.unwrap();
        fs::write(&orphan, b"orphan").await.unwrap();
        let temporary = storage.root.join(".tmp").join("incomplete.part");
        fs::write(&temporary, b"partial").await.unwrap();

        let report = storage.repair(Duration::from_secs(3600)).await.unwrap();
        assert_eq!(report.swept_orphan_objects, 0);
        assert_eq!(report.removed_temporary_files, 0);
        assert_eq!(report.skipped_young_objects, 2, "report: {report:?}");
        assert!(orphan.exists());
        assert!(temporary.exists());

        let report = storage.repair(Duration::ZERO).await.unwrap();
        assert_eq!(report.swept_orphan_objects, 1);
        assert_eq!(report.removed_temporary_files, 1);
        assert!(!orphan.exists());
        assert!(!temporary.exists());
    }
}
