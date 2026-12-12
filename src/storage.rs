use sha2::{Digest as _, Sha256};
use sqlx::SqlitePool;
use std::{collections::HashSet, io, path::{Path, PathBuf}};
use thiserror::Error;
use tokio::{fs, io::{AsyncRead, AsyncReadExt, AsyncWriteExt}};
use uuid::Uuid;

const CHUNK_SIZE: usize = 256 * 1024;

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

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("invalid SHA-256 digest")]
    InvalidDigest,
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
}

#[derive(Clone)]
pub struct FilesystemBlobStorage {
    root: PathBuf,
    db: SqlitePool,
}

impl FilesystemBlobStorage {
    pub async fn new(root: impl Into<PathBuf>, db: SqlitePool) -> Result<Self, StorageError> {
        let root = root.into();
        fs::create_dir_all(root.join(".tmp")).await?;
        fs::create_dir_all(root.join("sha256")).await?;
        Ok(Self { root, db })
    }

    /// Streams an object to a private temporary file, hashes it while copying,
    /// then atomically publishes it with a same-filesystem hard link.
    pub async fn put<R>(&self, mut reader: R, content_type: Option<&str>) -> Result<BlobMetadata, StorageError>
    where R: AsyncRead + Unpin + Send {
        let temp_path = self.root.join(".tmp").join(format!("{}.part", Uuid::new_v4()));
        let result = self.put_to_temp(&mut reader, &temp_path, content_type).await;
        if result.is_err() { let _ = fs::remove_file(&temp_path).await; }
        result
    }

    async fn put_to_temp<R>(&self, reader: &mut R, temp_path: &Path, content_type: Option<&str>) -> Result<BlobMetadata, StorageError>
    where R: AsyncRead + Unpin + Send {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(temp_path).await?;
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
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);

        let digest = hex::encode(hasher.finalize());
        let storage_key = storage_key_for(&digest);
        let destination = self.root.join(&storage_key);
        if let Some(parent) = destination.parent() { fs::create_dir_all(parent).await?; }

        match fs::hard_link(temp_path, &destination).await {
            Ok(()) => {},
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {},
            Err(error) => return Err(StorageError::Io(error)),
        }
        fs::remove_file(temp_path).await?;
        // Verify the final path even when another concurrent writer won the
        // hard-link race; never register a pre-existing corrupt object.
        let actual_size = hash_file(&destination).await?;
        if actual_size.0 != digest || actual_size.1 != size {
            return Err(StorageError::Inconsistent(format!("published object failed verification: {digest}")));
        }
        if let Some(parent) = destination.parent() {
            // Persist the directory entry where supported by the platform.
            if let Ok(directory) = fs::File::open(parent).await { let _ = directory.sync_all().await; }
        }

        let size_i64 = i64::try_from(size)
            .map_err(|_| StorageError::Inconsistent("object exceeds SQLite integer range".into()))?;
        sqlx::query(
            "INSERT INTO blobs (digest, size, storage_key, content_type) VALUES (?, ?, ?, ?) ON CONFLICT(digest) DO NOTHING"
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
            "SELECT digest, size, storage_key, content_type, created_at FROM blobs WHERE digest = ?"
        ).bind(digest.as_str()).fetch_optional(&self.db).await?)
    }

    pub async fn open(&self, digest: &str) -> Result<(BlobMetadata, fs::File), StorageError> {
        let metadata = self.metadata(digest).await?.ok_or(StorageError::NotFound)?;
        let canonical_digest = Digest::parse(&metadata.digest)?;
        let expected_key = storage_key_for(canonical_digest.as_str());
        if metadata.storage_key != expected_key {
            return Err(StorageError::Inconsistent(format!("invalid storage key for {}", metadata.digest)));
        }
        let path = self.root.join(expected_key);
        let file = fs::File::open(path).await.map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                StorageError::Inconsistent(format!("catalog entry {} has no file", metadata.digest))
            } else { StorageError::Io(error) }
        })?;
        Ok((metadata, file))
    }

    pub async fn exists(&self, digest: &str) -> Result<bool, StorageError> {
        match self.open(digest).await {
            Ok(_) => Ok(true),
            Err(StorageError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Full read-back verification, intended for audits and background jobs,
    /// not for the hot path of every download.
    pub async fn verify(&self, digest: &str) -> Result<bool, StorageError> {
        let (metadata, mut file) = self.open(digest).await?;
        let expected = Digest::parse(&metadata.digest)?;
        let mut hasher = Sha256::new();
        let mut size: u64 = 0;
        let mut buffer = vec![0_u8; CHUNK_SIZE];
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 { break; }
            hasher.update(&buffer[..read]);
            size += read as u64;
        }
        Ok(metadata.size >= 0 && size == metadata.size as u64 && hex::encode(hasher.finalize()) == expected.as_str())
    }

    pub async fn add_reference(&self, digest: &str, owner_type: &str, owner_id: &str) -> Result<(), StorageError> {
        let digest = Digest::parse(digest)?;
        let result = sqlx::query(
            "INSERT INTO blob_references (digest, owner_type, owner_id) VALUES (?, ?, ?) ON CONFLICT DO NOTHING"
        ).bind(digest.as_str()).bind(owner_type).bind(owner_id).execute(&self.db).await?;
        if result.rows_affected() == 0 {
            let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM blobs WHERE digest = ?")
                .bind(digest.as_str()).fetch_optional(&self.db).await?;
            if exists.is_none() { return Err(StorageError::NotFound); }
        }
        Ok(())
    }

    pub async fn remove_reference(&self, digest: &str, owner_type: &str, owner_id: &str) -> Result<(), StorageError> {
        let digest = Digest::parse(digest)?;
        sqlx::query("DELETE FROM blob_references WHERE digest = ? AND owner_type = ? AND owner_id = ?")
            .bind(digest.as_str()).bind(owner_type).bind(owner_id).execute(&self.db).await?;
        Ok(())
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
            let path = self.root.join(&expected_key);
            match hash_file(&path).await {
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

        let mut pending = vec![self.root.join("sha256")];
        while let Some(directory) = pending.pop() {
            let mut entries = fs::read_dir(&directory).await?;
            while let Some(entry) = entries.next_entry().await? {
                let file_type = entry.file_type().await?;
                if file_type.is_dir() {
                    pending.push(entry.path());
                } else if file_type.is_file() {
                    let relative = entry.path().strip_prefix(&self.root)
                        .map_err(|error| StorageError::Inconsistent(error.to_string()))?
                        .to_string_lossy().replace('\\', "/");
                    if !catalogued_keys.contains(&relative) {
                        report.orphan_objects.push(relative);
                    }
                }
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
}

fn storage_key_for(digest: &str) -> String {
    format!("sha256/{}/{}/{}", &digest[0..2], &digest[2..4], digest)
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
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn test_storage() -> (tempfile::TempDir, FilesystemBlobStorage) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let options = SqliteConnectOptions::new().filename(db_path).create_if_missing(true).foreign_keys(true);
        let db = SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        sqlx::query("CREATE TABLE blobs (digest TEXT PRIMARY KEY, size INTEGER NOT NULL, storage_key TEXT NOT NULL, content_type TEXT, created_at TEXT NOT NULL DEFAULT 'now')").execute(&db).await.unwrap();
        sqlx::query("CREATE TABLE blob_references (digest TEXT NOT NULL REFERENCES blobs(digest) ON DELETE CASCADE, owner_type TEXT NOT NULL, owner_id TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT 'now', PRIMARY KEY(digest, owner_type, owner_id))").execute(&db).await.unwrap();
        let storage = FilesystemBlobStorage::new(dir.path().join("objects"), db).await.unwrap();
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
}
