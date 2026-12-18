//! Hosted Cargo repositories: `cargo publish`, `cargo yank` and the sparse
//! index generated from what was published.
//!
//! A publish request is `u32 LE` metadata length, the JSON metadata, `u32 LE`
//! crate length and the `.crate` bytes. The metadata is turned into the index
//! line cargo resolves from; the crate is stored as a blob whose SHA-256 is
//! the line's `cksum`. Versions are immutable: yanking only flips a flag.

use std::collections::BTreeMap;

use axum::{
    body::Body,
    http::{HeaderMap, Method, Response, StatusCode},
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    cargo::{valid_crate_name, Route, CRATE_CONTENT_TYPE},
    data_plane::{blob_response, document_response, request_base, RepositoryRecord},
    state::AppState,
};

/// crates.io accepts 10 MiB; a private registry gets more room.
pub(crate) const MAX_PUBLISH_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_PUBLISH_BYTES_CEILING: usize = 512 * 1024 * 1024;

pub(crate) fn max_publish_bytes(config: &str) -> usize {
    serde_json::from_str::<serde_json::Value>(config)
        .ok()
        .and_then(|v| v.get("max_publish_bytes").and_then(serde_json::Value::as_u64))
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0 && *n <= MAX_PUBLISH_BYTES_CEILING)
        .unwrap_or(MAX_PUBLISH_BYTES)
}

#[derive(Debug, Deserialize)]
struct PublishMetadata {
    name: String,
    vers: String,
    #[serde(default)]
    deps: Vec<PublishDependency>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    links: Option<String>,
    rust_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PublishDependency {
    name: String,
    version_req: String,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default)]
    optional: bool,
    #[serde(default = "default_true")]
    default_features: bool,
    target: Option<String>,
    kind: Option<String>,
    /// Index URL of the dependency's registry; `None` means this registry.
    registry: Option<String>,
    /// Set when the dependency is renamed in `Cargo.toml`.
    explicit_name_in_toml: Option<String>,
}

fn default_true() -> bool {
    true
}

pub(crate) async fn handle(
    state: &AppState, repository: &RepositoryRecord, route: Route, prefix: &str, headers: &HeaderMap,
    method: &Method, body: Body,
) -> Response<Body> {
    match route {
        Route::Config => {
            let base = format!("{}{prefix}", request_base(state, headers));
            let mut config = json!({ "dl": format!("{base}/api/v1/crates"), "api": base });
            if crate::auth::enabled(state) {
                config["auth-required"] = Value::Bool(true);
            }
            document_response(headers, method, "application/json", config.to_string().into_bytes(), 0)
        }
        Route::Index(name) => match render_index(state, &repository.id, &name).await {
            Ok(Some(index)) => document_response(headers, method, "text/plain; charset=utf-8", index.into_bytes(), 0),
            Ok(None) => cargo_error(StatusCode::NOT_FOUND, "crate not found"),
            Err(error) => database_failure(error),
        },
        Route::Download(name, version) => download(state, &repository.id, &name, &version, method).await,
        Route::Publish => publish(state, &repository.id, &repository.config, body).await,
        Route::Yank { name, version, yanked } => set_yanked(state, &repository.id, &name, &version, yanked).await,
    }
}

async fn publish(state: &AppState, repository_id: &str, repository_config: &str, body: Body) -> Response<Body> {
    let limit = max_publish_bytes(repository_config);
    let Ok(bytes) = axum::body::to_bytes(body, limit).await else {
        return cargo_error(StatusCode::PAYLOAD_TOO_LARGE, &format!("publish request is larger than {} bytes", limit));
    };
    let Some((metadata, crate_bytes)) = split_publish_body(&bytes) else {
        return cargo_error(StatusCode::BAD_REQUEST, "malformed publish request");
    };
    let metadata: PublishMetadata = match serde_json::from_slice(metadata) {
        Ok(metadata) => metadata,
        Err(error) => return cargo_error(StatusCode::BAD_REQUEST, &format!("invalid publish metadata: {error}")),
    };
    if let Err(problem) = validate(&metadata) {
        return cargo_error(StatusCode::BAD_REQUEST, &problem);
    }

    let key = metadata.name.to_ascii_lowercase();
    // Serializes publishes of one crate, so the duplicate checks below hold.
    let lock = state.cache_lock(&format!("cargo:publish:{repository_id}:{key}"));
    let _guard = lock.lock().await;

    // crates.io treats `-` and `_` as the same name, and a name keeps the case
    // it was first published with.
    let existing = sqlx::query_as::<_, (String, String)>(
        "SELECT version, index_entry FROM cargo_hosted_versions \
         WHERE repository_id = $1 AND replace(name, '_', '-') = replace($2, '_', '-')",
    )
    .bind(repository_id)
    .bind(&key)
    .fetch_all(&state.db)
    .await;
    let existing = match existing {
        Ok(existing) => existing,
        Err(error) => return database_failure(error),
    };
    if let Some((_, entry)) = existing.first() {
        let published = serde_json::from_str::<Value>(entry).ok().and_then(|e| e["name"].as_str().map(str::to_owned));
        if let Some(published) = published.filter(|published| *published != metadata.name) {
            return cargo_error(
                StatusCode::CONFLICT,
                &format!("crate `{published}` already exists; publish under that exact name"),
            );
        }
    }
    if existing.iter().any(|(version, _)| without_build(version) == without_build(&metadata.vers)) {
        return cargo_error(
            StatusCode::CONFLICT,
            &format!("crate version `{}@{}` is already published", metadata.name, metadata.vers),
        );
    }

    let blob = match state.storage.put(crate_bytes, Some(CRATE_CONTENT_TYPE)).await {
        Ok(blob) => blob,
        Err(error) => {
            tracing::error!(%error, "failed to store published crate");
            return cargo_error(StatusCode::INTERNAL_SERVER_ERROR, "crate storage failed");
        }
    };
    let entry = index_entry(&metadata, &blob.digest).to_string();
    let inserted = sqlx::query(
        "INSERT INTO cargo_hosted_versions (repository_id, name, version, index_entry, digest) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(repository_id)
    .bind(&key)
    .bind(&metadata.vers)
    .bind(&entry)
    .bind(&blob.digest)
    .execute(&state.db)
    .await;
    if let Err(error) = inserted {
        return database_failure(error);
    }
    tracing::info!(repository_id, name = %metadata.name, version = %metadata.vers, "crate published");
    let warnings = json!({ "warnings": { "invalid_categories": [], "invalid_badges": [], "other": [] } });
    json_response(StatusCode::OK, &warnings)
}

async fn set_yanked(state: &AppState, repository_id: &str, name: &str, version: &str, yanked: bool) -> Response<Body> {
    let updated = sqlx::query(
        "UPDATE cargo_hosted_versions SET yanked = $1 WHERE repository_id = $2 AND name = $3 AND version = $4",
    )
    .bind(i64::from(yanked))
    .bind(repository_id)
    .bind(name)
    .bind(version)
    .execute(&state.db)
    .await;
    match updated {
        Ok(result) if result.rows_affected() == 0 => cargo_error(StatusCode::NOT_FOUND, "crate version not found"),
        Ok(_) => json_response(StatusCode::OK, &json!({ "ok": true })),
        Err(error) => database_failure(error),
    }
}

/// Digest of a published crate version, or `None` when this repository does
/// not have it. Group repositories use it to read hosted members.
pub(crate) async fn crate_digest(
    state: &AppState, repository_id: &str, name: &str, version: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(
        "SELECT digest FROM cargo_hosted_versions WHERE repository_id = $1 AND name = $2 AND version = $3",
    )
    .bind(repository_id)
    .bind(name)
    .bind(version)
    .fetch_optional(&state.db)
    .await
}

/// Whether the repository published any version of `name`; a group uses this
/// to let hosted members shadow proxy members for a crate name.
pub(crate) async fn has_crate(state: &AppState, repository_id: &str, name: &str) -> Result<bool, sqlx::Error> {
    let found = sqlx::query_scalar::<_, i64>(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM cargo_hosted_versions WHERE repository_id = $1 AND name = $2) THEN 1 ELSE 0 END",
    )
    .bind(repository_id)
    .bind(name)
    .fetch_one(&state.db)
    .await?;
    Ok(found != 0)
}

async fn download(state: &AppState, repository_id: &str, name: &str, version: &str, method: &Method) -> Response<Body> {
    let digest = match crate_digest(state, repository_id, name, version).await {
        Ok(Some(digest)) => digest,
        Ok(None) => return cargo_error(StatusCode::NOT_FOUND, "crate version not found"),
        Err(error) => return database_failure(error),
    };
    match state.storage.open(&digest).await {
        Ok((metadata, file)) => blob_response(file, metadata.size, Some(CRATE_CONTENT_TYPE), method),
        Err(error) => {
            tracing::error!(%error, digest, "published crate could not be opened");
            cargo_error(StatusCode::INTERNAL_SERVER_ERROR, "stored crate could not be opened")
        }
    }
}

/// The index file for `name`: one line per version in publication order,
/// with the current yank state. `None` when nothing was published.
pub(crate) async fn render_index(state: &AppState, repository_id: &str, name: &str) -> Result<Option<String>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT index_entry, yanked FROM cargo_hosted_versions WHERE repository_id = $1 AND name = $2 \
         ORDER BY published_at, rowid",
    )
    .bind(repository_id)
    .bind(name)
    .fetch_all(&state.db)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut index = String::new();
    for (entry, yanked) in rows {
        let mut entry: Value = serde_json::from_str(&entry).unwrap_or(Value::Null);
        entry["yanked"] = Value::Bool(yanked != 0);
        index.push_str(&entry.to_string());
        index.push('\n');
    }
    Ok(Some(index))
}

fn validate(metadata: &PublishMetadata) -> Result<(), String> {
    if !valid_crate_name(&metadata.name) {
        return Err(format!("invalid crate name `{}`", metadata.name));
    }
    // The download route carries the version in the path, so it must fit it.
    if !valid_semver(&metadata.vers) || !crate::cargo::valid_version(&metadata.vers) {
        return Err(format!("`{}` is not a semantic version", metadata.vers));
    }
    for dependency in &metadata.deps {
        if !valid_crate_name(&dependency.name) || dependency.version_req.trim().is_empty() {
            return Err(format!("invalid dependency `{}`", dependency.name));
        }
        if !matches!(dependency.kind.as_deref(), None | Some("normal" | "dev" | "build")) {
            return Err(format!("invalid dependency kind for `{}`", dependency.name));
        }
    }
    Ok(())
}

/// The sparse index line for a published version. Features using `dep:` or
/// `?/` syntax go to `features2` with `"v": 2`, as older cargo versions would
/// otherwise reject the whole line.
fn index_entry(metadata: &PublishMetadata, cksum: &str) -> Value {
    let deps: Vec<Value> = metadata
        .deps
        .iter()
        .map(|dependency| {
            let (name, package) = match &dependency.explicit_name_in_toml {
                Some(alias) => (alias.as_str(), Some(dependency.name.as_str())),
                None => (dependency.name.as_str(), None),
            };
            json!({
                "name": name,
                "req": dependency.version_req,
                "features": dependency.features,
                "optional": dependency.optional,
                "default_features": dependency.default_features,
                "target": dependency.target,
                "kind": dependency.kind.as_deref().unwrap_or("normal"),
                "registry": dependency.registry,
                "package": package,
            })
        })
        .collect();
    let (features2, features): (BTreeMap<_, _>, BTreeMap<_, _>) = metadata
        .features
        .iter()
        .partition(|(_, values)| values.iter().any(|value| value.starts_with("dep:") || value.contains("?/")));
    let mut entry = json!({
        "name": metadata.name,
        "vers": metadata.vers,
        "deps": deps,
        "cksum": cksum,
        "features": features,
        "yanked": false,
        "links": metadata.links,
    });
    if !features2.is_empty() {
        entry["features2"] = json!(features2);
        entry["v"] = json!(2);
    }
    if let Some(rust_version) = &metadata.rust_version {
        entry["rust_version"] = json!(rust_version);
    }
    entry
}

/// Splits a publish body into its metadata and crate parts.
fn split_publish_body(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = body.split_first_chunk::<4>()?;
    let (metadata, rest) = rest.split_at_checked(u32::from_le_bytes(*length) as usize)?;
    let (length, crate_bytes) = rest.split_first_chunk::<4>()?;
    (crate_bytes.len() == u32::from_le_bytes(*length) as usize).then_some((metadata, crate_bytes))
}

/// Semantic Versioning 2.0: `MAJOR.MINOR.PATCH`, optional pre-release and
/// build metadata, no leading zeros in numeric parts.
fn valid_semver(version: &str) -> bool {
    let (rest, build) = match version.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (version, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let numeric = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let number = |part: &&str| !part.is_empty() && numeric(part) && (part.len() == 1 || !part.starts_with('0'));
    let identifier = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts.iter().all(number)
        && pre.is_none_or(|pre| pre.split('.').all(|id| identifier(id) && (!numeric(id) || id == "0" || !id.starts_with('0'))))
        && build.is_none_or(|build| build.split('.').all(identifier))
}

fn without_build(version: &str) -> &str {
    version.split('+').next().unwrap_or(version)
}

/// Error body cargo prints for registry API failures.
pub(crate) fn cargo_error(status: StatusCode, detail: &str) -> Response<Body> {
    json_response(status, &json!({ "errors": [{ "detail": detail }] }))
}

fn database_failure(error: sqlx::Error) -> Response<Body> {
    tracing::error!(%error, "hosted Cargo database operation failed");
    cargo_error(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed")
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::{body::Body, http::Request, Router};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn publish_body(metadata: &Value, crate_bytes: &[u8]) -> Vec<u8> {
        let metadata = metadata.to_string().into_bytes();
        let mut body = (metadata.len() as u32).to_le_bytes().to_vec();
        body.extend(&metadata);
        body.extend((crate_bytes.len() as u32).to_le_bytes());
        body.extend(crate_bytes);
        body
    }

    #[test]
    fn parses_publish_bodies_and_versions() {
        let body = publish_body(&json!({"name": "demo"}), b"crate");
        let (metadata, crate_bytes) = split_publish_body(&body).unwrap();
        assert_eq!((metadata, crate_bytes), (&br#"{"name":"demo"}"#[..], &b"crate"[..]));
        assert!(split_publish_body(&body[..body.len() - 1]).is_none(), "truncated crate");
        assert!(split_publish_body(&[255, 255, 255, 255]).is_none(), "length past the end");

        for version in ["1.0.0", "0.1.0-alpha.1", "1.0.0+build.5", "1.0.0-0.3.7"] {
            assert!(valid_semver(version), "{version}");
        }
        for version in ["1.0", "01.0.0", "1.0.0-", "1.0.0-01", "v1.0.0", "1.0.0+"] {
            assert!(!valid_semver(version), "{version}");
        }
        assert_eq!(without_build("1.0.0+abc"), "1.0.0");
    }

    #[test]
    fn index_entries_follow_the_registry_format() {
        let metadata: PublishMetadata = serde_json::from_value(json!({
            "name": "Demo", "vers": "1.0.0", "links": null, "rust_version": "1.80",
            "features": {"default": ["std"], "std": [], "serde": ["dep:serde"], "x": ["serde?/std"]},
            "deps": [
                {"name": "serde", "version_req": "^1", "optional": true, "default_features": false,
                 "registry": "https://github.com/rust-lang/crates.io-index"},
                {"name": "real-name", "version_req": "=0.2", "explicit_name_in_toml": "alias", "kind": "dev"}
            ]
        }))
        .unwrap();
        let entry = index_entry(&metadata, "ab");
        assert_eq!(entry["cksum"], "ab");
        assert_eq!(entry["features"], json!({"default": ["std"], "std": []}));
        assert_eq!(entry["features2"], json!({"serde": ["dep:serde"], "x": ["serde?/std"]}));
        assert_eq!(entry["v"], 2);
        assert_eq!(entry["rust_version"], "1.80");
        assert_eq!(entry["deps"][0]["req"], "^1");
        assert_eq!(entry["deps"][0]["kind"], "normal");
        assert_eq!(entry["deps"][0]["default_features"], false);
        assert_eq!(entry["deps"][1]["name"], "alias");
        assert_eq!(entry["deps"][1]["package"], "real-name");
    }

    async fn test_app() -> (tempfile::TempDir, AppState, Router) {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            log_level: "error".to_owned(),
            storage_path: dir.path().join("blobs").to_string_lossy().into_owned(),
            s3: None,
            database_path: dir.path().join("vectra.db").to_string_lossy().into_owned(),
            allow_private_upstreams: false,
            admin_token: Some("admin-secret".to_owned()),
            gc_enabled: false,
            gc_grace_seconds: 0,
            gc_interval_seconds: 3600,
            upstream_concurrency: 8,
            upstream_retries: 0,
            upstream_retry_base_ms: 1,
            upstream_circuit_threshold: 5,
            upstream_circuit_cooldown_seconds: 30,
            auth_failure_limit: 10,
            cache_max_bytes: 0,
            cache_max_idle_days: 0,
            cache_defaults: crate::cache::CachePolicy::default(),
            prepared_cache_bytes: 256 * 1024 * 1024,
            trusted_proxies: Vec::new(),
            public_url: None,
            backup_path: dir.path().join("backups").to_string_lossy().into_owned(),
            backup_hold_seconds: 60,
            shutdown_timeout_seconds: 5,
        };
        let state = AppState::new(config).await.expect("state");
        sqlx::query("INSERT INTO repositories (id, name, format, kind) VALUES ('r1', 'internal', 'cargo', 'hosted')")
            .execute(&state.db)
            .await
            .unwrap();
        for (id, scope, secret) in [("t1", "publish", "vct_publish"), ("t2", "repository", "vct_read")] {
            sqlx::query("INSERT INTO auth_tokens (id, name, token_hash, scope, repository_id) VALUES ($1, $2, $3, $4, 'r1')")
                .bind(id).bind(id).bind(crate::auth::token_hash(secret)).bind(scope)
                .execute(&state.db).await.unwrap();
        }
        let app = crate::data_plane::router().with_state(state.clone());
        (dir, state, app)
    }

    async fn call(app: &Router, method: &str, uri: &str, token: &str, body: Vec<u8>) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(body))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn publish_yank_and_serve_a_hosted_crate() {
        let (_dir, state, app) = test_app().await;
        let base = "/cargo/internal";
        let release = |version: &str, name: &str| {
            publish_body(&json!({"name": name, "vers": version, "deps": [], "features": {}}), version.as_bytes())
        };

        let (status, _) = call(&app, "PUT", &format!("{base}/api/v1/crates/new"), "vct_read", release("1.0.0", "Demo")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "read tokens cannot publish");
        let (status, body) = call(&app, "PUT", &format!("{base}/api/v1/crates/new"), "vct_publish", release("1.0.0", "Demo")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call(&app, "PUT", &format!("{base}/api/v1/crates/new"), "vct_publish", release("1.0.0+other", "Demo")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("already published"));
        let (status, body) = call(&app, "PUT", &format!("{base}/api/v1/crates/new"), "vct_publish", release("1.1.0", "demo")).await;
        assert_eq!(status, StatusCode::CONFLICT, "a name keeps its first spelling: {body}");
        let (status, _) = call(&app, "PUT", &format!("{base}/api/v1/crates/new"), "admin-secret", release("1.1.0", "Demo")).await;
        assert_eq!(status, StatusCode::OK);

        let (status, config) = call(&app, "GET", &format!("{base}/index/config.json"), "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::OK);
        let config: Value = serde_json::from_str(&config).unwrap();
        assert!(config["api"].as_str().unwrap().ends_with("/cargo/internal"));
        assert_eq!(config["auth-required"], true);

        let (status, _) = call(&app, "DELETE", &format!("{base}/api/v1/crates/Demo/1.0.0/yank"), "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&app, "DELETE", &format!("{base}/api/v1/crates/Demo/1.0.0/yank"), "vct_publish", Vec::new()).await;
        assert_eq!(status, StatusCode::OK);
        let (status, index) = call(&app, "GET", &format!("{base}/index/de/mo/demo"), "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::OK);
        let lines: Vec<Value> = index.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0]["vers"].as_str(), lines[0]["yanked"].as_bool()), (Some("1.0.0"), Some(true)));
        assert_eq!((lines[1]["vers"].as_str(), lines[1]["yanked"].as_bool()), (Some("1.1.0"), Some(false)));

        let (status, bytes) = call(&app, "GET", &format!("{base}/api/v1/crates/Demo/1.0.0/download"), "vct_read", Vec::new()).await;
        assert_eq!((status, bytes.as_str()), (StatusCode::OK, "1.0.0"), "yanked versions stay downloadable");
        let digest: String = sqlx::query_scalar("SELECT digest FROM cargo_hosted_versions WHERE version = '1.0.0'")
            .fetch_one(&state.db).await.unwrap();
        assert_eq!(lines[0]["cksum"], digest);

        let (status, _) = call(&app, "GET", &format!("{base}/index/no/ne/nonexistent"), "vct_read", Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&app, "PUT", "/cargo/api/v1/crates/new", "admin-secret", release("1.0.0", "x")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "the unnamed prefix is the single proxy");
    }
}
