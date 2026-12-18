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

// npm enforces a 512 MiB package cap; default is smaller and can be raised per repo.
pub(crate) const MAX_PUBLISH_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_PUBLISH_BYTES_CEILING: usize = 512 * 1024 * 1024;

pub(crate) fn max_publish_bytes(config: &str) -> usize {
    serde_json::from_str::<serde_json::Value>(config)
        .ok()
        .and_then(|v| v.get("max_publish_bytes").and_then(serde_json::Value::as_u64))
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0 && *n <= MAX_PUBLISH_BYTES_CEILING)
        .unwrap_or(MAX_PUBLISH_BYTES)
}

/// Handles a request addressed to a hosted npm repository. `package` is the
/// decoded package name; `tail` is the path after it (`""` for the packument,
/// `/-/<filename>` for a tarball).
pub(crate) async fn handle(
    state: &AppState,
    repository_id: &str,
    repository_config: &str,
    package: &str,
    tail: &str,
    method: &Method,
    headers: &HeaderMap,
    base: &str,
    // `(token id, token name)` of the caller; `None` for an admin.
    actor: Option<(&str, &str)>,
    request: Request,
) -> Response<Body> {
    if let Some(filename) = tail.strip_prefix("/-/") {
        return match method {
            &Method::GET | &Method::HEAD => download(state, repository_id, package, filename, method).await,
            _ => response(StatusCode::METHOD_NOT_ALLOWED, "only GET and HEAD are supported for tarballs"),
        };
    }
    // npm owner add/rm uses PUT /<pkg>/-rev/<rev>.
    if tail.starts_with("/-rev/") {
        return match method {
            &Method::PUT => owner_mutation(state, repository_id, package, actor, request).await,
            _ => response(StatusCode::METHOD_NOT_ALLOWED, "only PUT is supported for owner mutations"),
        };
    }
    // npm unpublish uses DELETE; refuse it (versions are immutable).
    if method == Method::DELETE {
        return response(StatusCode::FORBIDDEN, "npm unpublish is not supported; versions are immutable");
    }
    if !tail.is_empty() {
        return response(StatusCode::NOT_FOUND, "unknown npm route");
    }
    match method {
        &Method::GET | &Method::HEAD => metadata(state, repository_id, package, headers, method, base).await,
        &Method::PUT => publish(state, repository_id, repository_config, package, base, actor, request).await,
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


fn bad_request(message: impl Into<String>) -> Response<Body> { response(StatusCode::BAD_REQUEST, message) }

fn method_not_allowed() -> Response<Body> { response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed") }

async fn ensure_publish_allowed(state: &AppState, repository_id: &str, package: &str, actor: Option<(&str, &str)>) -> Result<(), Response<Body>> {
    let Some((actor_id, actor_name)) = actor else { return Ok(()); }; // admin/bootstrap token
    let owners = list_owners(state, repository_id, package).await.map_err(database_failure)?;
    if owners.is_empty() || is_owner(&owners, actor_id) {
        return Ok(());
    }
    Err(not_owner(actor_name, package))
}

fn not_owner(actor_name: &str, package: &str) -> Response<Body> {
    response(StatusCode::FORBIDDEN, format!("token '{actor_name}' is not an owner of package '{package}'"))
}

/// Owners as `(name, email, token id)`. Ownership is matched by token id; the
/// name is what npm shows. A row whose token was deleted matches nobody.
type Owner = (String, String, Option<String>);

fn is_owner(owners: &[Owner], token_id: &str) -> bool {
    owners.iter().any(|(_, _, id)| id.as_deref() == Some(token_id))
}

async fn list_owners(state: &AppState, repository_id: &str, package: &str) -> Result<Vec<Owner>, sqlx::Error> {
    sqlx::query_as::<_, Owner>(
        "SELECT username, email, token_id FROM npm_package_owners WHERE repository_id = $1 AND package_name = $2 ORDER BY username",
    )
    .bind(repository_id)
    .bind(package)
    .fetch_all(&state.db)
    .await
}

async fn owner_mutation(state: &AppState, repository_id: &str, package: &str, actor: Option<(&str, &str)>, request: Request) -> Response<Body> {
    let bytes = match axum::body::to_bytes(request.into_body(), 256 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return response(StatusCode::PAYLOAD_TOO_LARGE, "owner mutation body is too large"),
    };
    let document: Value = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(error) => return bad_request(format!("invalid JSON: {error}")),
    };
    let maintainers = match document.get("maintainers").and_then(Value::as_array) {
        Some(value) => value,
        None => return bad_request("owner mutation requires a maintainers array"),
    };
    let mut desired: Vec<(String, String)> = Vec::new();
    for item in maintainers {
        let Some(name) = item.get("name").and_then(Value::as_str) else { return bad_request("maintainer.name is required"); };
        let name = name.trim();
        if !valid_owner_name(name) {
            return bad_request(format!("invalid maintainer name: {name}"));
        }
        let email = item.get("email").and_then(Value::as_str).unwrap_or("").trim().to_owned();
        if !desired.iter().any(|(n, _)| n == name) {
            desired.push((name.to_owned(), email));
        }
    }
    if desired.is_empty() {
        return bad_request("package must have at least one owner");
    }

    let lock = state.cache_lock(&format!("npm:publish:{repository_id}:{package}"));
    let _guard = lock.lock().await;

    let owners = match list_owners(state, repository_id, package).await {
        Ok(owners) => owners,
        Err(error) => return database_failure(error),
    };
    if owners.is_empty() {
        // Package must exist before owner mutation makes sense.
        let exists = sqlx::query_scalar::<_, i64>(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM npm_hosted_versions WHERE repository_id = $1 AND package_name = $2) THEN 1 ELSE 0 END",
        )
        .bind(repository_id)
        .bind(package)
        .fetch_one(&state.db)
        .await;
        match exists {
            Ok(0) => return response(StatusCode::NOT_FOUND, "package not found"),
            Ok(_) => {}
            Err(error) => return database_failure(error),
        }
    }
    if let Some((actor_id, actor_name)) = actor
        && !owners.is_empty() && !is_owner(&owners, actor_id) {
            return not_owner(actor_name, package);
        }
    // Ensure actor remains/ becomes an owner when taking ownership of an ownerless package.
    if owners.is_empty()
        && let Some((_, actor_name)) = actor
            && !desired.iter().any(|(n, _)| n == actor_name) {
                desired.push((actor_name.to_owned(), String::new()));
            }
    // A name already on the list keeps its token, so a new token that reuses a
    // deleted owner's name gains nothing; a new name must be an existing token.
    let mut resolved: Vec<Owner> = Vec::with_capacity(desired.len());
    for (name, email) in desired {
        let token_id = match owners.iter().find(|(n, _, _)| *n == name) {
            Some((_, _, id)) => id.clone(),
            None => match sqlx::query_scalar::<_, String>("SELECT id FROM auth_tokens WHERE name = $1")
                .bind(&name).fetch_optional(&state.db).await {
                Ok(Some(id)) => Some(id),
                Ok(None) => return response(StatusCode::NOT_FOUND, format!("no token named '{name}'")),
                Err(error) => return database_failure(error),
            },
        };
        resolved.push((name, email, token_id));
    }

    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(error) => return database_failure(error),
    };
    if let Err(error) = sqlx::query("DELETE FROM npm_package_owners WHERE repository_id = $1 AND package_name = $2")
        .bind(repository_id).bind(package).execute(&mut *tx).await {
        return database_failure(error);
    }
    for (name, email, token_id) in &resolved {
        if let Err(error) = sqlx::query(
            "INSERT INTO npm_package_owners (repository_id, package_name, username, email, token_id) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(repository_id).bind(package).bind(name).bind(email).bind(token_id)
        .execute(&mut *tx).await {
            return database_failure(error);
        }
    }
    if let Err(error) = tx.commit().await {
        return database_failure(error);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"ok": true, "id": package, "maintainers": resolved.iter().map(|(name, email, _)| json!({"name":name,"email":email})).collect::<Vec<_>>() }).to_string()))
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

fn valid_owner_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.bytes().all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_'))
}

pub(crate) async fn handle_user(_state: &AppState, name: &str, method: &Method) -> Response<Body> {
    if *method != Method::GET && *method != Method::HEAD {
        return method_not_allowed();
    }
    let name = name.trim();
    if !valid_owner_name(name) {
        return response(StatusCode::NOT_FOUND, "user not found");
    }
    // Minimal npm user document; npm owner add only needs name/email.
    let body = json!({"_id": format!("org.couchdb.user:{name}"), "name": name, "email": format!("{name}@localhost"), "type": "user"});
    let bytes = match serde_json::to_vec(&body) { Ok(b)=>b, Err(_)=> return response(StatusCode::INTERNAL_SERVER_ERROR, "serialization failed") };
    Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, "application/json").body(Body::from(bytes)).unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// Dist-tags API used by `npm dist-tag add/rm/ls`:
/// `/-/package/<encoded-name>/dist-tags` and `.../dist-tags/<tag>`.
pub(crate) async fn dist_tags_dispatch(
    state: &AppState,
    named: Option<&str>,
    rest: &str,
    method: &Method,
    headers: &HeaderMap,
    request: Request,
) -> Response<Body> {
    let (name_part, tag) = if let Some((name, tag)) = rest.split_once("/dist-tags/") {
        (name, Some(tag))
    } else if let Some(name) = rest.strip_suffix("/dist-tags") {
        (name, None)
    } else {
        return response(StatusCode::NOT_FOUND, "unknown npm dist-tags route");
    };
    let package = match crate::data_plane::decode_package_name(name_part) {
        Some(value) => value,
        None => return bad_request("invalid package name"),
    };
    let tag = match tag {
        Some(tag) => {
            let decoded = urlencoding_decode(tag);
            if !valid_tag(&decoded) {
                return bad_request("invalid dist-tag name");
            }
            Some(decoded)
        }
        None => None,
    };

    let lookup = match named {
        Some(name) => crate::data_plane::find_named(state, "npm", name).await,
        None => crate::data_plane::find_single_proxy(state, "npm").await,
    };
    let repository = match lookup {
        Ok(Some(repository)) => repository,
        Ok(None) if named.is_some() => return response(StatusCode::NOT_FOUND, "no npm repository by that name"),
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled npm proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve npm repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };

    let mut principal = None;
    let is_write = matches!(method, &Method::PUT | &Method::DELETE | &Method::POST);
    if is_write {
        if repository.kind == "hosted" {
            match crate::auth::guard_publish(state, headers, &repository.id).await {
                Ok(found) => principal = Some(found),
                Err(error) => return error.into_response(),
            }
        } else if repository.kind == "group" {
            if let Err(error) = crate::auth::guard_repository(state, headers, &repository.id).await {
                return error;
            }
            return response(StatusCode::METHOD_NOT_ALLOWED, "publish to a hosted member of the group");
        } else {
            if let Err(error) = crate::auth::guard_repository(state, headers, &repository.id).await {
                return error;
            }
            return response(StatusCode::METHOD_NOT_ALLOWED, "this is a proxy repository; publish to a hosted repository");
        }
    } else {
        if *method != Method::GET && *method != Method::HEAD {
            return method_not_allowed();
        }
        if let Err(error) = crate::auth::guard_repository(state, headers, &repository.id).await {
            return error;
        }
    }

    if repository.kind != "hosted" {
        // Dist-tags mutate/read hosted state; proxy dist-tags are not implemented.
        return response(StatusCode::NOT_IMPLEMENTED, "dist-tags are only supported for hosted npm repositories");
    }

    if is_write
        && let Err(resp) = ensure_publish_allowed(state, &repository.id, &package, principal.as_ref().and_then(crate::auth::Principal::token)).await {
            return resp;
        }

    match (method, tag.as_deref()) {
        (&Method::GET | &Method::HEAD, None) => list_dist_tags(state, &repository.id, &package, headers, method).await,
        (&Method::PUT, Some(tag)) => set_dist_tag(state, &repository.id, &package, tag, request).await,
        (&Method::DELETE, Some(tag)) => remove_dist_tag(state, &repository.id, &package, tag).await,
        _ => method_not_allowed(),
    }
}

async fn list_dist_tags(state: &AppState, repository_id: &str, package: &str, headers: &HeaderMap, method: &Method) -> Response<Body> {
    let tags = match sqlx::query_as::<_, (String, String)>(
        "SELECT tag, version FROM npm_hosted_tags WHERE repository_id = $1 AND package_name = $2 ORDER BY tag",
    )
    .bind(repository_id)
    .bind(package)
    .fetch_all(&state.db)
    .await
    {
        Ok(tags) => tags,
        Err(error) => return database_failure(error),
    };
    if tags.is_empty() {
        let exists = sqlx::query_scalar::<_, i64>(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM npm_hosted_versions WHERE repository_id = $1 AND package_name = $2) THEN 1 ELSE 0 END",
        )
        .bind(repository_id)
        .bind(package)
        .fetch_one(&state.db)
        .await;
        match exists {
            Ok(0) => return response(StatusCode::NOT_FOUND, "package not found"),
            Ok(_) => {}
            Err(error) => return database_failure(error),
        }
    }
    let mut map = Map::new();
    for (tag, version) in tags {
        map.insert(tag, Value::String(version));
    }
    let bytes = match serde_json::to_vec(&Value::Object(map)) {
        Ok(bytes) => bytes,
        Err(_) => return response(StatusCode::INTERNAL_SERVER_ERROR, "serialization failed"),
    };
    document_response(headers, method, "application/json", bytes, 0)
}

async fn set_dist_tag(state: &AppState, repository_id: &str, package: &str, tag: &str, request: Request) -> Response<Body> {
    let bytes = match axum::body::to_bytes(request.into_body(), 16 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return response(StatusCode::PAYLOAD_TOO_LARGE, "dist-tag body is too large"),
    };
    // npm sends the version as a JSON string body (e.g. "1.2.3").
    let version = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::String(value)) => value,
        Ok(Value::Object(map)) => map.get("version").and_then(Value::as_str).unwrap_or_default().to_owned(),
        _ => String::new(),
    };
    if !valid_version(&version) {
        return bad_request("dist-tag body must be a JSON string version");
    }
    let exists = sqlx::query_scalar::<_, i64>(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM npm_hosted_versions WHERE repository_id = $1 AND package_name = $2 AND version = $3) THEN 1 ELSE 0 END",
    )
    .bind(repository_id)
    .bind(package)
    .bind(&version)
    .fetch_one(&state.db)
    .await;
    match exists {
        Ok(0) => return response(StatusCode::NOT_FOUND, format!("version {version} not found")),
        Ok(_) => {}
        Err(error) => return database_failure(error),
    }
    if let Err(error) = sqlx::query(
        "INSERT INTO npm_hosted_tags (repository_id, package_name, tag, version) VALUES ($1, $2, $3, $4) \
         ON CONFLICT(repository_id, package_name, tag) DO UPDATE SET version = excluded.version",
    )
    .bind(repository_id)
    .bind(package)
    .bind(tag)
    .bind(&version)
    .execute(&state.db)
    .await
    {
        return database_failure(error);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"ok": true}).to_string()))
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

async fn remove_dist_tag(state: &AppState, repository_id: &str, package: &str, tag: &str) -> Response<Body> {
    let result = sqlx::query(
        "DELETE FROM npm_hosted_tags WHERE repository_id = $1 AND package_name = $2 AND tag = $3",
    )
    .bind(repository_id)
    .bind(package)
    .bind(tag)
    .execute(&state.db)
    .await;
    match result {
        Ok(done) if done.rows_affected() == 0 => response(StatusCode::NOT_FOUND, "dist-tag not found"),
        Ok(_) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"ok": true}).to_string()))
            .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed")),
        Err(error) => database_failure(error),
    }
}

fn urlencoding_decode(value: &str) -> String {
    // minimal percent-decoder for tag path segments
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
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
         WHERE repository_id = $1 AND package_name = $2 ORDER BY published_at, rowid",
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
        "SELECT tag, version FROM npm_hosted_tags WHERE repository_id = $1 AND package_name = $2 ORDER BY tag",
    )
    .bind(repository_id)
    .bind(package)
    .fetch_all(&state.db)
    .await?;
    let mut dist_tags = Map::new();
    for (tag, version) in tags {
        dist_tags.insert(tag, Value::String(version));
    }

    let owners = list_owners(state, repository_id, package).await.unwrap_or_default();
    let maintainers: Vec<Value> = owners
        .iter()
        .map(|(name, email, _)| json!({"name": name, "email": email}))
        .collect();

    let mut out = json!({
        "name": package,
        "dist-tags": dist_tags,
        "versions": versions,
        "time": times,
    });
    if !maintainers.is_empty() {
        out["maintainers"] = Value::Array(maintainers.clone());
        // npm owner ls also looks at versions[*]._npmUser/maintainers in some cases; keep top-level canonical.
    }
    // expose maintainers on versions too (npm clients read either)
    if let Some(versions) = out.get_mut("versions").and_then(Value::as_object_mut) {
        for (_v, manifest) in versions.iter_mut() {
            if let Some(obj) = manifest.as_object_mut()
                && !maintainers.is_empty() {
                    obj.entry("maintainers".to_owned()).or_insert_with(|| Value::Array(maintainers.clone()));
                }
        }
    }
    Ok(Some(out))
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
        "SELECT digest FROM npm_hosted_versions WHERE repository_id = $1 AND package_name = $2 AND filename = $3",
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
    repository_config: &str,
    package: &str,
    base: &str,
    actor: Option<(&str, &str)>,
    request: Request,
) -> Response<Body> {
    let limit = max_publish_bytes(repository_config);
    let bytes = match axum::body::to_bytes(request.into_body(), limit).await {
        Ok(bytes) => bytes,
        Err(_) => return response(StatusCode::PAYLOAD_TOO_LARGE, format!("publish request is larger than {} bytes", limit)),
    };
    let document: Value = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(error) => return response(StatusCode::BAD_REQUEST, format!("invalid publish JSON: {error}")),
    };

    // npm deprecate/undeprecate sends a PUT with existing version manifests
    // (no _attachments) and a `deprecated` field. Allow only that metadata
    // update; never replace tarballs or manifests in general.
    if is_deprecation_update(&document) {
        if let Err(resp) = ensure_publish_allowed(state, repository_id, package, actor).await {
            return resp;
        }
        return apply_deprecations(state, repository_id, package, &document).await;
    }

    let Some((version, mut manifest, tarball, tags)) = parse_publish(&document, package) else {
        return response(StatusCode::BAD_REQUEST, "publish body must contain one version with a matching _attachments entry");
    };
    let filename = tarball_filename(package, &version);

    // Serialize publishes of one package so the "version exists" check holds.
    let lock = state.cache_lock(&format!("npm:publish:{repository_id}:{package}"));
    let _guard = lock.lock().await;

    let exists = sqlx::query_scalar::<_, i64>(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM npm_hosted_versions WHERE repository_id = $1 AND package_name = $2 AND version = $3) THEN 1 ELSE 0 END",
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

    if let Err(resp) = ensure_publish_allowed(state, repository_id, package, actor).await {
        return resp;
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
         VALUES ($1, $2, $3, $4, $5, $6)",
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
            "INSERT INTO npm_hosted_tags (repository_id, package_name, tag, version) VALUES ($1, $2, $3, $4) \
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
    // First publish claims the package; the claim and the owner check run in
    // this transaction, so two first publishes cannot both own it.
    if let Some((actor_id, actor_name)) = actor {
        let claimed = sqlx::query(
            "INSERT INTO npm_package_owners (repository_id, package_name, username, email, token_id) SELECT $1, $2, $3, '', $4 \
             WHERE NOT EXISTS (SELECT 1 FROM npm_package_owners WHERE repository_id = $5 AND package_name = $6)",
        )
        .bind(repository_id).bind(package).bind(actor_name).bind(actor_id).bind(repository_id).bind(package)
        .execute(&mut *tx)
        .await;
        if let Err(error) = claimed {
            return database_failure(error);
        }
        let owns = sqlx::query_scalar::<_, i64>(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM npm_package_owners WHERE repository_id = $1 AND package_name = $2 AND token_id = $3) THEN 1 ELSE 0 END",
        )
        .bind(repository_id).bind(package).bind(actor_id)
        .fetch_one(&mut *tx)
        .await;
        match owns {
            Ok(0) => return not_owner(actor_name, package),
            Ok(_) => {}
            Err(error) => return database_failure(error),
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


fn is_deprecation_update(document: &Value) -> bool {
    // A real publish has _attachments; a deprecate update does not.
    if document.get("_attachments").is_some() {
        return false;
    }
    let Some(versions) = document.get("versions").and_then(Value::as_object) else { return false; };
    !versions.is_empty() && versions.values().all(|v| {
        v.as_object().map(|o| o.contains_key("deprecated")).unwrap_or(false)
    })
}

async fn apply_deprecations(state: &AppState, repository_id: &str, package: &str, document: &Value) -> Response<Body> {
    let Some(versions) = document.get("versions").and_then(Value::as_object) else {
        return bad_request("invalid deprecation document");
    };
    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(error) => return database_failure(error),
    };
    for (version, manifest) in versions {
        if !valid_version(version) {
            return bad_request(format!("invalid version: {version}"));
        }
        let deprecated = manifest.get("deprecated");
        let row = sqlx::query_scalar::<_, String>(
            "SELECT manifest_json FROM npm_hosted_versions WHERE repository_id = $1 AND package_name = $2 AND version = $3",
        )
        .bind(repository_id)
        .bind(package)
        .bind(version)
        .fetch_optional(&mut *tx)
        .await;
        let existing = match row {
            Ok(Some(value)) => value,
            Ok(None) => return response(StatusCode::NOT_FOUND, format!("version {version} not found")),
            Err(error) => return database_failure(error),
        };
        let mut current: Value = match serde_json::from_str(&existing) {
            Ok(value) => value,
            Err(_) => return response(StatusCode::INTERNAL_SERVER_ERROR, "stored manifest is invalid"),
        };
        match deprecated {
            Some(Value::String(msg)) if !msg.is_empty() => {
                if let Some(obj) = current.as_object_mut() { obj.insert("deprecated".to_owned(), Value::String(msg.clone())); }
            }
            // empty string or null/absent means undeprecate
            _ => {
                if let Some(obj) = current.as_object_mut() { obj.remove("deprecated"); }
            }
        }
        let manifest_json = match serde_json::to_string(&current) {
            Ok(value) => value,
            Err(_) => return response(StatusCode::INTERNAL_SERVER_ERROR, "manifest serialization failed"),
        };
        if let Err(error) = sqlx::query(
            "UPDATE npm_hosted_versions SET manifest_json = $1 WHERE repository_id = $2 AND package_name = $3 AND version = $4",
        )
        .bind(&manifest_json)
        .bind(repository_id)
        .bind(package)
        .bind(version)
        .execute(&mut *tx)
        .await
        {
            return database_failure(error);
        }
    }
    if let Err(error) = tx.commit().await {
        return database_failure(error);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"ok": true}).to_string()))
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

    #[tokio::test]
    async fn publish_respects_configured_max_bytes() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;
        crate::testing::insert_repository(&state, "r1", "local-npm", "npm", "hosted", &json!({"max_publish_bytes": 10})).await;
        let app = crate::data_plane::router().with_state(state.clone());

        let tarball = b"fake-tgz-content";
        let data = base64::engine::general_purpose::STANDARD.encode(tarball);
        let body = json!({
            "name": "demo-pkg",
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"name":"demo-pkg","version":"1.0.0","dist":{}}},
            "_attachments": {"demo-pkg-1.0.0.tgz": {"data": data}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type", "application/json")
            .body(Body::from(body)).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn owner_enforced_for_publish() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;
        crate::testing::insert_repository(&state, "r1", "local-npm", "npm", "hosted", &json!({})).await;
        // create publish tokens (actors "ci" and "other")
        let token = "vct_test_ci_token";
        let token2 = "vct_test_other_token";
        for (id,name,tok) in [("t1","ci",token),("t2","other",token2)] {
            sqlx::query("INSERT INTO auth_tokens (id,name,token_hash,scope,repository_id) VALUES ($1,$2,$3,$4,$5)")
                .bind(id).bind(name).bind(crate::auth::token_hash(tok)).bind("publish").bind("r1")
                .execute(&state.db).await.unwrap();
        }
        crate::auth::mark_enabled(&state);
        let app = crate::data_plane::router().with_state(state.clone());

        let tarball = b"fake-tgz-content";
        let data = base64::engine::general_purpose::STANDARD.encode(tarball);
        let body = json!({
            "name": "demo-pkg",
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"name":"demo-pkg","version":"1.0.0","dist":{}}},
            "_attachments": {"demo-pkg-1.0.0.tgz": {"data": data}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(body.clone())).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // different token cannot publish new version
        let body2 = json!({
            "name": "demo-pkg",
            "dist-tags": {"latest": "1.0.1"},
            "versions": {"1.0.1": {"name":"demo-pkg","version":"1.0.1","dist":{}}},
            "_attachments": {"demo-pkg-1.0.1.tgz": {"data": data}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token2}"))
            .body(Body::from(body2)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // original owner can publish
        let body3 = json!({
            "name": "demo-pkg",
            "dist-tags": {"latest": "1.0.2"},
            "versions": {"1.0.2": {"name":"demo-pkg","version":"1.0.2","dist":{}}},
            "_attachments": {"demo-pkg-1.0.2.tgz": {"data": data}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(body3)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // a new token that reuses the deleted owner's name inherits nothing
        let token3 = "vct_test_ci_reborn";
        sqlx::query("DELETE FROM auth_tokens WHERE id = 't1'").execute(&state.db).await.unwrap();
        sqlx::query("INSERT INTO auth_tokens (id,name,token_hash,scope,repository_id) VALUES ('t3','ci',$1,'publish','r1')")
            .bind(crate::auth::token_hash(token3)).execute(&state.db).await.unwrap();
        let body4 = json!({
            "name": "demo-pkg",
            "versions": {"1.0.3": {"name":"demo-pkg","version":"1.0.3","dist":{}}},
            "_attachments": {"demo-pkg-1.0.3.tgz": {"data": data}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token3}"))
            .body(Body::from(body4.clone())).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
        // nor by rewriting the owner list with that name
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg/-rev/1-0")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token3}"))
            .body(Body::from(json!({"maintainers": [{"name": "ci"}]}).to_string())).unwrap();
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn dist_tags_deprecate_and_unpublish_refused() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;
        crate::testing::insert_repository(&state, "r1", "local-npm", "npm", "hosted", &json!({})).await;
        let app = crate::data_plane::router().with_state(state.clone());

        let tarball = b"fake-tgz-content";
        let data = base64::engine::general_purpose::STANDARD.encode(tarball);
        let body = json!({
            "name": "demo-pkg",
            "dist-tags": {"latest": "1.0.0"},
            "versions": {"1.0.0": {"name":"demo-pkg","version":"1.0.0","dist":{}}},
            "_attachments": {"demo-pkg-1.0.0.tgz": {"data": data}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg").body(Body::from(body)).unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);

        // list dist-tags
        let req = Request::builder().method("GET").uri("/npm/local-npm/-/package/demo-pkg/dist-tags").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let tags: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(tags["latest"], "1.0.0");

        // add dist-tag
        let req = Request::builder().method("PUT").uri("/npm/local-npm/-/package/demo-pkg/dist-tags/beta")
            .header("content-type","application/json")
            .body(Body::from("\"1.0.0\"")).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder().method("GET").uri("/npm/local-npm/-/package/demo-pkg/dist-tags").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let tags: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(tags["beta"], "1.0.0");

        // remove dist-tag
        let req = Request::builder().method("DELETE").uri("/npm/local-npm/-/package/demo-pkg/dist-tags/beta").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder().method("GET").uri("/npm/local-npm/-/package/demo-pkg/dist-tags").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let tags: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(tags.get("beta").is_none());

        // deprecate
        let dep = json!({
            "name":"demo-pkg",
            "versions": {"1.0.0": {"name":"demo-pkg","version":"1.0.0","deprecated":"old"}}
        }).to_string();
        let req = Request::builder().method("PUT").uri("/npm/local-npm/demo-pkg")
            .header("content-type","application/json")
            .body(Body::from(dep)).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder().method("GET").uri("/npm/local-npm/demo-pkg").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["versions"]["1.0.0"]["deprecated"], "old");

        // unpublish refused
        let req = Request::builder().method("DELETE").uri("/npm/local-npm/demo-pkg").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
}
