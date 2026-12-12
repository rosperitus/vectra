use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode, Uri},
    routing::any,
    Router,
};
use futures_util::TryStreamExt;
use serde::Deserialize;
use serde_json::Value;
use sqlx::FromRow;
use std::io;
use sha2::Digest;
use tokio_util::io::{ReaderStream, StreamReader};

use crate::{cache::{CacheConfig, CachePolicy}, state::AppState, storage::StorageError};

#[derive(Debug, Deserialize)]
struct RepositoryConfig {
    upstream: Option<UpstreamConfig>,
    upstream_url: Option<String>,
    #[serde(default)]
    cache: CacheConfig,
}

#[derive(Debug, Deserialize)]
struct UpstreamConfig {
    url: String,
}

#[derive(Debug)]
struct RepositorySettings {
    upstream: reqwest::Url,
    cache: CachePolicy,
}

#[derive(Debug, FromRow)]
struct ProxyRepository {
    id: String,
    config: String,
}

#[derive(Debug, FromRow)]
struct CachedMetadata {
    metadata_json: String,
    etag: Option<String>,
    last_modified: Option<String>,
    fresh: i64,
}

#[derive(Debug, FromRow)]
struct CachedTarball {
    digest: String,
    content_type: Option<String>,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/npm", any(npm_dispatch)).route("/npm/{*path}", any(npm_dispatch))
        .route("/pypi", any(not_implemented)).route("/pypi/{*path}", any(not_implemented))
        .route("/go", any(not_implemented)).route("/go/{*path}", any(not_implemented))
        .route("/cargo", any(not_implemented)).route("/cargo/{*path}", any(not_implemented))
}

async fn not_implemented() -> (StatusCode, &'static str) {
    (StatusCode::NOT_IMPLEMENTED, "protocol adapter not implemented yet")
}

async fn npm_dispatch(
    State(state): State<AppState>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Response<Body> {
    if method != Method::GET && method != Method::HEAD {
        return response(StatusCode::METHOD_NOT_ALLOWED, "only GET and HEAD are supported");
    }

    let raw_path = uri.path().strip_prefix("/npm").unwrap_or("").trim_start_matches('/');
    if raw_path.is_empty() || raw_path.contains('\\') || raw_path.split('/').any(|p| p == "." || p == "..") {
        return response(StatusCode::BAD_REQUEST, "invalid npm registry path");
    }
    let package_path = raw_path.split("/-/").next().unwrap_or(raw_path);
    let package_name = match decode_package_name(package_path) {
        Some(value) => value,
        None => return response(StatusCode::BAD_REQUEST, "invalid package name"),
    };

    let repository = match find_npm_proxy(&state).await {
        Ok(Some(repo)) => repo,
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled npm proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve npm proxy repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    let settings = match parse_settings(&repository.config) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, repository_id = %repository.id, "invalid npm repository configuration");
            return response(StatusCode::BAD_GATEWAY, "invalid npm repository configuration");
        }
    };

    if let Some(tail) = raw_path.strip_prefix(package_path).and_then(|v| v.strip_prefix("/-/")) {
        return serve_tarball(&state, &repository, &settings, &package_name, tail, &method).await;
    }

    let metadata = match load_metadata(&state, &repository, &settings, &package_name).await {
        Ok(value) => value,
        Err(status) => return response(status, "npm upstream request failed"),
    };
    let mut json: Value = match serde_json::from_str(&metadata) {
        Ok(value) => value,
        Err(_) => return response(StatusCode::BAD_GATEWAY, "invalid metadata from npm upstream"),
    };
    // npm clients require absolute tarball URLs; relative paths are treated as
    // local filesystem paths and break `npm install`.
    let base = request_base(&state, &headers);
    rewrite_tarball_urls(&mut json, &package_name, &base);
    let bytes = match serde_json::to_vec(&json) {
        Ok(value) => value,
        Err(_) => return response(StatusCode::INTERNAL_SERVER_ERROR, "metadata serialization failed"),
    };
    let etag = format!("\"{}\"", hex::encode(sha2::Sha256::digest(&bytes)));
    let cache_control = format!("public, max-age={}", settings.cache.client_max_age_seconds);
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|candidate| candidate.trim() == etag || candidate.trim() == "*")) {
        return Response::builder().status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, &cache_control)
            .body(Body::empty()).unwrap_or_else(|_| Response::new(Body::empty()));
    }
    let builder = Response::builder().status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.npm.install-v1+json")
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, &cache_control)
        .header(header::CONTENT_LENGTH, bytes.len().to_string());
    builder.body(if method == Method::HEAD { Body::empty() } else { Body::from(bytes) })
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

async fn find_npm_proxy(state: &AppState) -> Result<Option<ProxyRepository>, sqlx::Error> {
    let rows = sqlx::query_as::<_, ProxyRepository>(
        "SELECT id, config FROM repositories WHERE format = 'npm' AND kind = 'proxy' ORDER BY name LIMIT 2"
    ).fetch_all(&state.db).await?;
    if rows.len() != 1 { return Ok(None); }
    Ok(rows.into_iter().next())
}

fn parse_settings(config: &str) -> Result<RepositorySettings, String> {
    let parsed: RepositoryConfig = serde_json::from_str(config).map_err(|e| e.to_string())?;
    let raw = parsed.upstream.map(|u| u.url).or(parsed.upstream_url)
        .unwrap_or_else(|| "https://registry.npmjs.org".to_owned());
    let url = reqwest::Url::parse(&raw).map_err(|e| e.to_string())?;
    if url.scheme() != "https" || url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err("upstream must be an HTTPS URL without embedded credentials".into());
    }
    Ok(RepositorySettings { upstream: url, cache: CachePolicy::from_config(&parsed.cache) })
}

async fn load_metadata(
    state: &AppState, repo: &ProxyRepository, settings: &RepositorySettings, package: &str,
) -> Result<String, StatusCode> {
    let key = format!("npm:metadata:{}:{}", repo.id, package);
    let lock = state.cache_lock(&key);
    let _guard = lock.lock().await;
    let policy = settings.cache;
    let upstream = &settings.upstream;
    let expires = policy.expires_modifier();

    let cached = sqlx::query_as::<_, CachedMetadata>(
        "SELECT metadata_json, etag, last_modified, CASE WHEN expires_at > strftime('%Y-%m-%dT%H:%M:%fZ','now') THEN 1 ELSE 0 END AS fresh FROM npm_package_cache WHERE repository_id = ? AND package_name = ?"
    ).bind(&repo.id).bind(package).fetch_optional(&state.db).await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(value) = cached.as_ref().filter(|v| v.fresh == 1) {
        return Ok(value.metadata_json.clone());
    }

    // npm expects scoped package names as one escaped path segment.
    let upstream_path = package.replace('/', "%2F");
    let url = upstream.join(&upstream_path).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut request = state.http.get(url);
    if let Some(value) = &cached {
        if let Some(etag) = &value.etag { request = request.header(header::IF_NONE_MATCH, etag); }
        if let Some(last_modified) = &value.last_modified { request = request.header(header::IF_MODIFIED_SINCE, last_modified); }
    }
    let response = match request.send().await {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, package, "npm metadata upstream request failed");
            return if policy.stale_on_error {
                cached.map(|v| v.metadata_json).ok_or(StatusCode::BAD_GATEWAY)
            } else {
                Err(StatusCode::BAD_GATEWAY)
            };
        }
    };
    if response.status() == StatusCode::NOT_MODIFIED {
        if let Some(value) = cached {
            sqlx::query("UPDATE npm_package_cache SET expires_at = strftime('%Y-%m-%dT%H:%M:%fZ','now', ?), updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE repository_id = ? AND package_name = ?")
                .bind(&expires).bind(&repo.id).bind(package).execute(&state.db).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            return Ok(value.metadata_json);
        }
        return Err(StatusCode::BAD_GATEWAY);
    }
    if response.status() == StatusCode::NOT_FOUND { return Err(StatusCode::NOT_FOUND); }
    if !response.status().is_success() {
        if response.status().is_server_error() && policy.stale_on_error {
            if let Some(value) = cached { return Ok(value.metadata_json); }
        }
        return Err(StatusCode::BAD_GATEWAY);
    }
    let etag = response.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let last_modified = response.headers().get(header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let body = response.bytes().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if body.len() > policy.metadata_max_bytes() { return Err(StatusCode::PAYLOAD_TOO_LARGE); }
    let json: Value = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let raw = serde_json::to_string(&json).map_err(|_| StatusCode::BAD_GATEWAY)?;
    sqlx::query("INSERT INTO npm_package_cache(repository_id, package_name, metadata_json, etag, last_modified, expires_at) VALUES (?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now', ?)) ON CONFLICT(repository_id, package_name) DO UPDATE SET metadata_json=excluded.metadata_json, etag=excluded.etag, last_modified=excluded.last_modified, expires_at=excluded.expires_at, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')")
        .bind(&repo.id).bind(package).bind(&raw).bind(etag).bind(last_modified).bind(&expires).execute(&state.db).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(raw)
}

/// Builds the absolute origin npm clients should use for rewritten tarball URLs.
/// Reverse proxies terminate TLS, so honor X-Forwarded-Proto when present.
fn request_base(state: &AppState, headers: &HeaderMap) -> String {
    let scheme = headers.get("x-forwarded-proto").and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').next().unwrap_or(v).trim())
        .filter(|v| *v == "http" || *v == "https")
        .unwrap_or("http");
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty());
    match host {
        Some(host) => format!("{scheme}://{host}"),
        None => format!("{scheme}://localhost:{}", state.config.port),
    }
}

fn rewrite_tarball_urls(value: &mut Value, package: &str, base: &str) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(url)) = map.get_mut("tarball") {
                if let Ok(parsed) = reqwest::Url::parse(url) {
                    if let Some(filename) = parsed.path_segments().and_then(|mut s| s.next_back()) {
                        *url = format!("{base}/npm/{}/-/{}", encode_package_name(package), filename);
                    }
                }
            }
            for child in map.values_mut() { rewrite_tarball_urls(child, package, base); }
        }
        Value::Array(items) => for child in items { rewrite_tarball_urls(child, package, base); },
        _ => {}
    }
}

async fn serve_tarball(
    state: &AppState, repo: &ProxyRepository, settings: &RepositorySettings,
    package: &str, filename: &str, method: &Method,
) -> Response<Body> {
    if filename.is_empty() || filename.contains('/') || filename.contains('\\') || filename == "." || filename == ".." {
        return response(StatusCode::BAD_REQUEST, "invalid tarball filename");
    }
    let key = format!("npm:tarball:{}:{}:{}", repo.id, package, filename);
    let lock = state.cache_lock(&key);
    let _guard = lock.lock().await;
    let cached = sqlx::query_as::<_, CachedTarball>(
        "SELECT digest, content_type FROM npm_tarball_cache WHERE repository_id = ? AND package_name = ? AND filename = ?"
    ).bind(&repo.id).bind(package).bind(filename).fetch_optional(&state.db).await;
    if let Ok(Some(cached)) = cached {
        if let Ok((metadata, file)) = state.storage.open(&cached.digest).await {
            return blob_response(file, metadata.size, cached.content_type.as_deref(), method);
        }
    }

    let raw = match load_metadata(state, repo, settings, package).await {
        Ok(value) => value,
        Err(status) => return response(status, "unable to load package metadata"),
    };
    let json: Value = match serde_json::from_str(&raw) { Ok(v) => v, Err(_) => return response(StatusCode::BAD_GATEWAY, "invalid package metadata") };
    let Some(url) = find_tarball_url(&json, filename) else { return response(StatusCode::NOT_FOUND, "tarball not found in package metadata"); };
    let target = match reqwest::Url::parse(&url) { Ok(v) => v, Err(_) => return response(StatusCode::BAD_GATEWAY, "invalid upstream tarball URL") };
    if target.scheme() != "https" || target.host_str() != settings.upstream.host_str() {
        return response(StatusCode::BAD_GATEWAY, "upstream tarball host is not allowed");
    }
    let upstream_response = match state.http.get(target.clone()).send().await { Ok(v) => v, Err(_) => return response(StatusCode::BAD_GATEWAY, "tarball upstream unavailable") };
    if !upstream_response.status().is_success() { return response(StatusCode::BAD_GATEWAY, "tarball upstream returned an error"); }
    let content_type = upstream_response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let stream = upstream_response.bytes_stream().map_err(io::Error::other);
    let reader = StreamReader::new(stream);
    let blob = match state.storage.put(reader, content_type.as_deref()).await {
        Ok(v) => v,
        Err(StorageError::Io(_)) => return response(StatusCode::BAD_GATEWAY, "tarball stream failed"),
        Err(error) => { tracing::error!(%error, "failed to store npm tarball"); return response(StatusCode::INTERNAL_SERVER_ERROR, "tarball storage failed"); }
    };
    if let Err(error) = sqlx::query("INSERT INTO npm_tarball_cache(repository_id, package_name, filename, digest, upstream_url, content_type) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(repository_id, package_name, filename) DO UPDATE SET digest=excluded.digest, upstream_url=excluded.upstream_url, content_type=excluded.content_type")
        .bind(&repo.id).bind(package).bind(filename).bind(&blob.digest).bind(target.as_str()).bind(&content_type).execute(&state.db).await {
        tracing::error!(%error, "failed to persist npm tarball cache entry");
        return response(StatusCode::INTERNAL_SERVER_ERROR, "tarball cache metadata failed");
    }
    if let Err(error) = state.storage.add_reference(&blob.digest, "npm_tarball", &format!("{}:{}:{}", repo.id, package, filename)).await {
        tracing::error!(%error, "failed to add npm tarball blob reference");
    }
    match state.storage.open(&blob.digest).await {
        Ok((metadata, file)) => blob_response(file, metadata.size, content_type.as_deref(), method),
        Err(_) => response(StatusCode::INTERNAL_SERVER_ERROR, "stored tarball could not be opened"),
    }
}

fn find_tarball_url(value: &Value, filename: &str) -> Option<String> {
    let versions = value.get("versions")?.as_object()?;
    versions.values().find_map(|version| {
        let url = version.get("dist")?.get("tarball")?.as_str()?;
        let parsed = reqwest::Url::parse(url).ok()?;
        let last = parsed.path_segments()?.next_back()?;
        (last == filename).then(|| url.to_owned())
    })
}

fn blob_response(file: tokio::fs::File, size: i64, content_type: Option<&str>, method: &Method) -> Response<Body> {
    let mut builder = Response::builder().status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable");
    if let Some(value) = content_type { if let Ok(value) = HeaderValue::from_str(value) { builder = builder.header(header::CONTENT_TYPE, value); } }
    let body = if *method == Method::HEAD { Body::empty() } else { Body::from_stream(ReaderStream::new(file)) };
    builder.body(body).unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

fn response(status: StatusCode, message: &'static str) -> Response<Body> {
    Response::builder().status(status).header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(message)).unwrap_or_else(|_| Response::new(Body::empty()))
}

fn decode_package_name(raw: &str) -> Option<String> {
    let decoded = raw.replace("%40", "@").replace("%2f", "/").replace("%2F", "/")
        .replace("%2e", ".").replace("%2E", ".");
    if decoded.is_empty() || decoded.starts_with('/') || decoded.split('/').any(|p| p.is_empty() || p == "." || p == "..") { return None; }
    Some(decoded)
}

fn encode_package_name(package: &str) -> String { package.replace('/', "%2F") }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_scoped_package_name() {
        assert_eq!(decode_package_name("%40scope%2Fpackage").as_deref(), Some("@scope/package"));
        assert_eq!(decode_package_name("@scope%2Fpackage").as_deref(), Some("@scope/package"));
    }

    #[test]
    fn rejects_traversal_and_empty_segments() {
        assert!(decode_package_name("../secret").is_none());
        assert!(decode_package_name("foo//bar").is_none());
        assert!(decode_package_name("foo/..").is_none());
    }

    #[test]
    fn rewrites_tarball_urls_to_local_registry() {
        let mut metadata = serde_json::json!({"versions":{"1.0.0":{"dist":{"tarball":"https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz"}}}});
        rewrite_tarball_urls(&mut metadata, "pkg", "http://registry.example:8080");
        assert_eq!(metadata["versions"]["1.0.0"]["dist"]["tarball"], "http://registry.example:8080/npm/pkg/-/pkg-1.0.0.tgz");
    }

    #[test]
    fn parses_cache_policy_and_defaults() {
        let settings = parse_settings(
            r#"{"cache":{"metadata_ttl_seconds":30,"metadata_max_bytes":2048,"client_max_age_seconds":5,"stale_on_error":false}}"#,
        )
        .expect("settings");
        assert_eq!(settings.upstream.as_str(), "https://registry.npmjs.org/");
        assert_eq!(settings.cache.metadata_ttl_seconds, 30);
        assert_eq!(settings.cache.metadata_max_bytes, 2048);
        assert_eq!(settings.cache.client_max_age_seconds, 5);
        assert!(!settings.cache.stale_on_error);
        assert_eq!(settings.cache.expires_modifier(), "+30 seconds");

        let defaults = parse_settings("{}").expect("defaults");
        assert_eq!(defaults.cache.metadata_ttl_seconds, 300);
        assert_eq!(defaults.cache.client_max_age_seconds, 60);
        assert!(defaults.cache.stale_on_error);
    }

    #[test]
    fn rejects_insecure_upstream() {
        assert!(parse_settings(r#"{"upstream":{"url":"http://registry.npmjs.org"}}"#).is_err());
        assert!(parse_settings(r#"{"upstream_url":"https://user:pass@registry.npmjs.org"}"#).is_err());
    }
}
