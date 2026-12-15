//! Hosted npm repositories: `npm publish` (`PUT /<name>` with a packument whose
//! `_attachments` hold the base64 tarball) and the packuments generated from it.
//!
//! One version is immutable once published (409 on a repeat), like Cargo and
//! PyPI. Dist-tags from the publish request are applied after the version row
//! exists.

use axum::{
    body::Body,
    extract::Request,
    http::{header, HeaderMap, Method, Response, StatusCode},
};
use serde_json::{json, Map, Value};
use sha2::Digest;

use crate::{
    data_plane::{blob_response, document_response, encode_package_name, response},
    state::AppState,
};

// npm enforces a 512 MiB package cap; keep a sane per-request limit.
// ponytail: fixed limit; make it a repository setting when someone needs bigger packages.
pub(crate) const MAX_PUBLISH_BYTES: usize = 64 * 1024 * 1024;

/// Handles a request addressed to a hosted npm repository. `package` is the
/// decoded package name; `tail` is the path after it (`""` for the packument,
/// `/-/<filename>` for a tarball).
pub(crate) async fn handle(
    state: &AppState,
    repository_id: &str,
    package: &str,
    tail: &str,
    method: &Method,
    headers: &HeaderMap,
    base: &str,
    request: Request,
) -> Response<Body> {
    if let Some(filename) = tail.strip_prefix("/-/") {
        return match method {
            &Method::GET | &Method::HEAD => download(state, repository_id, package, filename, method).await,
            _ => response(StatusCode::METHOD_NOT_ALLOWED, "only GET and HEAD are supported for tarballs"),
        };
    }
    if !tail.is_empty() {
        return response(StatusCode::NOT_FOUND, "unknown npm route");
    }
    match method {
        &Method::GET | &Method::HEAD => metadata(state, repository_id, package, headers, method, base).await,
        &Method::PUT => publish(state, repository_id, package, base, request).await,
        _ => response(StatusCode::METHOD_NOT_ALLOWED, "only GET, HEAD and PUT are supported here"),
    }
}

async fn metadata(
    state: &AppState,
    repository_id: &str,
    package: &str,
    headers: &HeaderMap,
    method: &Method,
    base: &str,
) -> Response<Body> {
    let document = match render_packument(state, repository_id, package, base).await {
        Ok(Some(document)) => document,
        Ok(None) => return response(StatusCode::NOT_FOUND, "package not found"),
        Err(error) => return database_failure(error),
    };
    let bytes = match serde_json::to_vec(&document) {
        Ok(bytes) => bytes,
        Err(_) => return response(StatusCode::INTERNAL_SERVER_ERROR, "packument serialization failed"),
    };
    // Hosted documents are not cache-revalidated yet; clients always see the
    // current state.
    document_response(headers, method, "application/json", bytes, 0)
}

/// Packument for a hosted package, or `None` when it has no published version.
/// `base` is the repository URL prefix (`.../npm/<repository>`).
pub(crate) async fn render_packument(
    state: &AppState,
    repository_id: &str,
    package: &str,
    base: &str,
) -> Result<Option<Value>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, String, String)>(
        "SELECT version, manifest_json, published_at FROM npm_hosted_versions \
         WHERE repository_id = ? AND package_name = ? ORDER BY published_at, rowid",
    )
    .bind(repository_id)
    .bind(package)
    .fetch_all(&state.db)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }

    let mut versions = Map::new();
    let mut times = Map::new();
    times.insert("created".to_owned(), Value::String(rows[0].2.clone()));
    times.insert("modified".to_owned(), Value::String(rows.last().map(|row| row.2.clone()).unwrap_or_default()));
    for (version, manifest_json, published_at) in &rows {
        let mut manifest: Value = serde_json::from_str(manifest_json).unwrap_or_else(|_| json!({"name": package, "version": version}));
        rewrite_manifest_tarball(&mut manifest, package, version, base);
        times.insert(version.clone(), Value::String(published_at.clone()));
        versions.insert(version.clone(), manifest);
    }

    let tags = sqlx::query_as::<_, (String, String)>(
        "SELECT tag, version FROM npm_hosted_tags WHERE repository_id = ? AND package_name = ? ORDER BY tag",
    )
    .bind(repository_id)
    .bind(package)
    .fetch_all(&state.db)
    .await?;
    let mut dist_tags = Map::new();
    for (tag, version) in tags {
        dist_tags.insert(tag, Value::String(version));
    }

    Ok(Some(json!({
        "name": package,
        "dist-tags": dist_tags,
        "versions": versions,
        "time": times,
    })))
}

fn rewrite_manifest_tarball(manifest: &mut Value, package: &str, version: &str, base: &str) {
    let filename = tarball_filename(package, version);
    let url = format!("{base}/{}/-/{filename}", encode_package_name(package));
    let dist = manifest
        .as_object_mut()
        .map(|object| object.entry("dist").or_insert_with(|| json!({})));
    if let Some(dist) = dist.and_then(Value::as_object_mut) {
        dist.insert("tarball".to_owned(), Value::String(url));
    }
}

fn tarball_filename(package: &str, version: &str) -> String {
    // npm names the tarball after the unscoped package name.
    let leaf = package.rsplit('/').next().unwrap_or(package);
    format!("{leaf}-{version}.tgz")
}

async fn download(
    state: &AppState,
    repository_id: &str,
    package: &str,
    filename: &str,
    method: &Method,
) -> Response<Body> {
    if filename.is_empty() || filename.contains('/') || filename.contains('\\') || filename == "." || filename == ".." {
        return response(StatusCode::BAD_REQUEST, "invalid tarball filename");
    }
    let digest = match sqlx::query_scalar::<_, String>(
        "SELECT digest FROM npm_hosted_versions WHERE repository_id = ? AND package_name = ? AND filename = ?",
    )
    .bind(repository_id)
    .bind(package)
    .bind(filename)
    .fetch_optional(&state.db)
    .await
    {
        Ok(Some(digest)) => digest,
        Ok(None) => return response(StatusCode::NOT_FOUND, "tarball not found"),
        Err(error) => return database_failure(error),
    };
    match state.storage.open(&digest).await {
        Ok((metadata, file)) => blob_response(file, metadata.size, Some("application/octet-stream"), method),
        Err(error) => {
            tracing::error!(%error, digest, "hosted npm tarball could not be opened");
            response(StatusCode::INTERNAL_SERVER_ERROR, "stored tarball could not be opened")
        }
    }
}

async fn publish(
    state: &AppState,
    repository_id: &str,
    package: &str,
    base: &str,
    request: Request,
) -> Response<Body> {
    let bytes = match axum::body::to_bytes(request.into_body(), MAX_PUBLISH_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return response(StatusCode::PAYLOAD_TOO_LARGE, "publish request is larger than 64 MiB"),
    };
    let document: Value = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(error) => return response(StatusCode::BAD_REQUEST, format!("invalid publish JSON: {error}")),
    };
    let Some((version, mut manifest, tarball, tags)) = parse_publish(&document, package) else {
        return response(StatusCode::BAD_REQUEST, "publish body must contain one version with a matching _attachments entry");
    };
    let filename = tarball_filename(package, &version);

    // Serialize publishes of one package so the "version exists" check holds.
    let lock = state.cache_lock(&format!("npm:publish:{repository_id}:{package}"));
    let _guard = lock.lock().await;

    let exists = sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(SELECT 1 FROM npm_hosted_versions WHERE repository_id = ? AND package_name = ? AND version = ?)",
    )
    .bind(repository_id)
    .bind(package)
    .bind(&version)
    .fetch_one(&state.db)
    .await;
    match exists {
        Ok(found) if found != 0 => return response(StatusCode::CONFLICT, format!("version {version} already exists")),
        Ok(_) => {}
        Err(error) => return database_failure(error),
    }

    let blob = match state.storage.put(&tarball[..], Some("application/octet-stream")).await {
        Ok(blob) => blob,
        Err(error) => {
            tracing::error!(%error, "failed to store hosted npm tarball");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "tarball storage failed");
        }
    };

    // Stamp the dist metadata the registry owns.
    let dist = manifest
        .as_object_mut()
        .and_then(|object| object.entry("dist").or_insert_with(|| json!({})).as_object_mut());
    if let Some(dist) = dist {
        dist.insert("tarball".to_owned(), Value::String(format!("{base}/{}/-/{filename}", encode_package_name(package))));
        dist.insert("shasum".to_owned(), Value::String(sha1_hex(&tarball)));
        // Compute integrity from the bytes we actually stored, not from the
        // client's claim, so installs can never disagree with the tarball.
        dist.insert("integrity".to_owned(), Value::String(sha512_integrity(&tarball)));
    }
    let manifest_json = match serde_json::to_string(&manifest) {
        Ok(value) => value,
        Err(_) => return response(StatusCode::INTERNAL_SERVER_ERROR, "manifest serialization failed"),
    };

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(error) => return database_failure(error),
    };
    let inserted = sqlx::query(
        "INSERT INTO npm_hosted_versions (repository_id, package_name, version, manifest_json, digest, filename) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(repository_id)
    .bind(package)
    .bind(&version)
    .bind(&manifest_json)
    .bind(&blob.digest)
    .bind(&filename)
    .execute(&mut *tx)
    .await;
    if let Err(error) = inserted {
        return if is_unique_violation(&error) {
            response(StatusCode::CONFLICT, format!("version {version} already exists"))
        } else {
            database_failure(error)
        };
    }
    for tag in tags {
        if let Err(error) = sqlx::query(
            "INSERT INTO npm_hosted_tags (repository_id, package_name, tag, version) VALUES (?, ?, ?, ?) \
             ON CONFLICT(repository_id, package_name, tag) DO UPDATE SET version = excluded.version",
        )
        .bind(repository_id)
        .bind(package)
        .bind(&tag)
        .bind(&version)
        .execute(&mut *tx)
        .await
        {
            return database_failure(error);
        }
    }
    if let Err(error) = tx.commit().await {
        return database_failure(error);
    }
    tracing::info!(repository_id, package, version, "npm package version published");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"ok": true, "id": package, "rev": "1-0"}).to_string()))
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// Extracts (version, manifest, tarball bytes, dist-tags) from an npm publish
/// document. Only the single-version publish form used by `npm publish` is
/// accepted.
fn parse_publish(document: &Value, expected_name: &str) -> Option<(String, Value, Vec<u8>, Vec<String>)> {
    let name = document.get("name").and_then(Value::as_str)?;
    if name != expected_name {
        return None;
    }
    let versions = document.get("versions")?.as_object()?;
    if versions.len() != 1 {
        return None;
    }
    let (version, manifest) = versions.iter().next()?;
    let manifest_name = manifest.get("name").and_then(Value::as_str).unwrap_or(name);
    let manifest_version = manifest.get("version").and_then(Value::as_str).unwrap_or(version);
    if manifest_name != expected_name || manifest_version != version || !valid_version(version) {
        return None;
    }
    let attachments = document.get("_attachments")?.as_object()?;
    if attachments.len() != 1 {
        return None;
    }
    let (_attachment_name, attachment) = attachments.iter().next()?;
    let data = attachment.get("data").and_then(Value::as_str)?;
    let tarball = base64_decode(data)?;

    let tags = document
        .get("dist-tags")
        .and_then(Value::as_object)
        .map(|tags| {
            tags.iter()
                .filter(|(tag, value)| value.as_str() == Some(version) && valid_tag(tag))
                .map(|(tag, _)| tag.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some((version.clone(), manifest.clone(), tarball, tags))
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 128
        && version.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'+' | b'_'))
}

fn valid_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.len() <= 128 && tag.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_'))
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.is_unique_violation())
}

fn database_failure(error: sqlx::Error) -> Response<Body> {
    tracing::error!(%error, "hosted npm database operation failed");
    response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed")
}

fn sha1_hex(bytes: &[u8]) -> String {
    // npm's legacy `dist.shasum` is SHA-1; keep it for client compatibility.
    // `dist.integrity` carries SHA-512.
    use sha1::Digest as _;
    hex::encode(sha1::Sha1::digest(bytes))
}

fn sha512_integrity(bytes: &[u8]) -> String {
    use base64::Engine as _;
    let digest = sha2::Sha512::digest(bytes);
    format!("sha512-{}", base64::engine::general_purpose::STANDARD.encode(digest))
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(input.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64::Engine as _;

    #[test]
    fn parses_npm_publish_document() {
        let tarball = b"hello tarball";
        let data = base64::engine::general_purpose::STANDARD.encode(tarball);
        let doc = json!({
            "name": "demo",
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"name": "demo", "version": "1.0.0", "dist": {}}},
            "_attachments": {"demo-1.0.0.tgz": {"content_type": "application/octet-stream", "data": data, "length": 13}}
        });
        let (version, manifest, bytes, tags) = parse_publish(&doc, "demo").expect("parsed");
        assert_eq!(version, "1.0.0");
        assert_eq!(manifest["name"], "demo");
        assert_eq!(bytes, tarball);
        assert_eq!(tags, vec!["latest".to_owned()]);
    }

    #[test]
    fn rejects_mismatched_or_invalid_publish() {
        let data = base64::engine::general_purpose::STANDARD.encode(b"x");
        let base = json!({
            "name": "demo",
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"name": "demo", "version": "1.0.0"}},
            "_attachments": {"demo-1.0.0.tgz": {"data": data}}
        });
        assert!(parse_publish(&base, "other").is_none(), "name mismatch");
        let mut two = base.clone();
        two["versions"]["2.0.0"] = json!({"name":"demo","version":"2.0.0"});
        assert!(parse_publish(&two, "demo").is_none(), "multiple versions");
        let mut bad = base.clone();
        bad["versions"] = json!({"../x": {"name": "demo", "version": "../x"}});
        assert!(parse_publish(&bad, "demo").is_none(), "bad version");
    }

    #[tokio::test]
    async fn publish_serves_packument_and_tarball() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;
        crate::testing::insert_repository(&state, "r1", "local-npm", "npm", "hosted", &serde_json::json!({})).await;
        let app = crate::data_plane::router().with_state(state.clone());

        let tarball = b"fake-tgz-content";
        let data = base64::engine::general_purpose::STANDARD.encode(tarball);
        let body = json!({
            "name": "demo-pkg",
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"name":"demo-pkg","version":"1.0.0","dist":{}}},
            "_attachments": {"demo-pkg-1.0.0.tgz": {"content_type":"application/octet-stream","data": data, "length": tarball.len()}}
        }).to_string();

        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type", "application/json")
            .body(Body::from(body.clone())).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // duplicate publish -> 409
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type", "application/json")
            .body(Body::from(body)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // packument
        let req = Request::builder().method("GET").uri("/npm/local-npm/demo-pkg").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body_str = String::from_utf8_lossy(&bytes).to_string();
        assert_eq!(status, StatusCode::OK, "body: {body_str}");
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["name"], "demo-pkg");
        assert_eq!(doc["dist-tags"]["latest"], "1.0.0");
        let tarball_url = doc["versions"]["1.0.0"]["dist"]["tarball"].as_str().unwrap();
        assert!(tarball_url.ends_with("/npm/local-npm/demo-pkg/-/demo-pkg-1.0.0.tgz"), "{tarball_url}");
        assert_eq!(doc["versions"]["1.0.0"]["dist"]["shasum"].as_str().unwrap().len(), 40);

        // tarball download
        let req = Request::builder().method("GET").uri("/npm/local-npm/demo-pkg/-/demo-pkg-1.0.0.tgz").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], tarball);
    }

    #[tokio::test]
    async fn group_serves_hosted_npm_package() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;
        crate::testing::insert_repository(&state, "h1", "local-npm", "npm", "hosted", &json!({})).await;
        crate::testing::insert_repository(
            &state, "g1", "all-npm", "npm", "group", &json!({"members": ["h1"]}),
        ).await;
        let app = crate::data_plane::router().with_state(state.clone());

        let tarball = b"group-tarball";
        let data = base64::engine::general_purpose::STANDARD.encode(tarball);
        let body = json!({
            "name": "group-pkg",
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"name":"group-pkg","version":"1.0.0"}},
            "_attachments": {"group-pkg-1.0.0.tgz": {"data": data}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/group-pkg")
            .body(Body::from(body)).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);

        // Publishing through a group is refused.
        let req = Request::builder().method("PUT").uri("/npm/all-npm/group-pkg")
            .body(Body::from("{}")).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::METHOD_NOT_ALLOWED);

        let req = Request::builder().method("GET").uri("/npm/all-npm/group-pkg").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        let tarball_url = doc["versions"]["1.0.0"]["dist"]["tarball"].as_str().unwrap();
        assert!(tarball_url.ends_with("/npm/all-npm/group-pkg/-/group-pkg-1.0.0.tgz"), "{tarball_url}");

        let req = Request::builder().method("GET").uri("/npm/all-npm/group-pkg/-/group-pkg-1.0.0.tgz")
            .body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], tarball);
    }
}
