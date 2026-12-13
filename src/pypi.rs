//! Read-only PyPI proxy: the PEP 503 HTML and PEP 691 JSON simple index plus
//! distribution files, served from a cache.
//!
//! Routes are `/pypi/simple/<project>/` and `/pypi/files/<project>/<filename>`.
//! The upstream is always asked for PEP 691 JSON, which is cached as is; each
//! client gets JSON or HTML depending on `Accept`. File URLs are rewritten to
//! point at Vectra, and a downloaded file is only cached when its SHA-256
//! matches the hash the index published for it.

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, Method, Response, StatusCode, Uri},
};
use futures_util::TryStreamExt;
use serde::Deserialize;
use serde_json::Value;
use sqlx::FromRow;
use std::io;
use tokio_util::io::StreamReader;

use crate::{
    cache::{CacheConfig, CachePolicy},
    data_plane::{blob_response, document_response, find_single_proxy, request_base, response, ProxyRepository},
    net::ensure_allowed_host,
    observability::{record_cache, CacheResult},
    state::AppState,
    storage::StorageError,
    upstream::UpstreamError,
};

const JSON_TYPE: &str = "application/vnd.pypi.simple.v1+json";
const HTML_TYPE: &str = "application/vnd.pypi.simple.v1+html";
const DEFAULT_INDEX: &str = "https://pypi.org/simple/";
/// Keys that send clients to PEP 658 metadata files. Those files are not
/// proxied, so the keys are dropped and clients read metadata from the
/// distribution itself.
// ponytail: no PEP 658 proxying; serve `<file>.metadata` when resolver speed on large graphs matters.
const METADATA_KEYS: [&str; 3] = ["core-metadata", "dist-info-metadata", "data-dist-info-metadata"];

#[derive(Debug, Deserialize)]
struct PypiConfig {
    upstream: Option<UpstreamConfig>,
    #[serde(default)]
    cache: CacheConfig,
}

#[derive(Debug, Deserialize)]
struct UpstreamConfig {
    url: String,
    file_hosts: Option<Vec<String>>,
}

#[derive(Debug)]
struct Settings {
    index: reqwest::Url,
    /// Extra hosts files may be downloaded from, besides the index host.
    file_hosts: Vec<String>,
    cache: CachePolicy,
}

#[derive(FromRow)]
struct CachedProject {
    document_json: String,
    etag: Option<String>,
    last_modified: Option<String>,
    fresh: i64,
}

#[derive(FromRow)]
struct CachedFile {
    digest: String,
    content_type: Option<String>,
}

enum Route {
    Project(String),
    File(String, String),
}

pub async fn dispatch(
    State(state): State<AppState>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Response<Body> {
    if method != Method::GET && method != Method::HEAD {
        return response(StatusCode::METHOD_NOT_ALLOWED, "only GET and HEAD are supported");
    }
    let path = uri.path().strip_prefix("/pypi/").unwrap_or_default();
    let route = match path.split('/').collect::<Vec<_>>().as_slice() {
        ["simple", project] | ["simple", project, ""] if valid_project(project) => {
            let normalized = normalize(project);
            // PEP 503: clients may request any spelling; the canonical URL is
            // the normalized name with a trailing slash.
            if *project != normalized || !path.ends_with('/') {
                return redirect(&format!("/pypi/simple/{normalized}/"));
            }
            Route::Project(normalized)
        }
        ["files", project, filename]
            if valid_project(project) && *project == normalize(project) && valid_filename(filename) =>
        {
            Route::File((*project).to_owned(), (*filename).to_owned())
        }
        _ => return response(StatusCode::NOT_FOUND, "unknown PyPI route"),
    };

    let repository = match find_single_proxy(&state, "pypi").await {
        Ok(Some(repository)) => repository,
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled PyPI proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve PyPI proxy repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    if let Err(error) = crate::auth::guard_repository(&state, &headers, &repository.id).await {
        return error;
    }
    let settings = match parse_settings(&repository.config, state.config.allow_private_upstreams) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, repository_id = %repository.id, "invalid PyPI repository configuration");
            return response(StatusCode::BAD_GATEWAY, "invalid PyPI repository configuration");
        }
    };

    match route {
        Route::Project(project) => serve_project(&state, &repository, &settings, &project, &headers, &method).await,
        Route::File(project, filename) => {
            serve_file(&state, &repository, &settings, &project, &filename, &method).await
        }
    }
}

async fn serve_project(
    state: &AppState, repo: &ProxyRepository, settings: &Settings, project: &str,
    headers: &HeaderMap, method: &Method,
) -> Response<Body> {
    let raw = match load_project(state, repo, settings, project).await {
        Ok(raw) => raw,
        Err(status) => return response(status, "PyPI upstream request failed"),
    };
    let Ok(mut document) = serde_json::from_str::<Value>(&raw) else {
        return response(StatusCode::INTERNAL_SERVER_ERROR, "cached project page is not valid JSON");
    };
    let files = client_files(&document, project, &request_base(state, headers));
    let (content_type, bytes) = match negotiate(headers) {
        JSON_TYPE => {
            document["files"] = Value::Array(files);
            match serde_json::to_vec(&document) {
                Ok(bytes) => (JSON_TYPE, bytes),
                Err(_) => return response(StatusCode::INTERNAL_SERVER_ERROR, "project page serialization failed"),
            }
        }
        html => (html, render_html(project, &files).into_bytes()),
    };
    document_response(headers, method, content_type, bytes, settings.cache.client_max_age_seconds)
}

async fn serve_file(
    state: &AppState, repo: &ProxyRepository, settings: &Settings, project: &str, filename: &str,
    method: &Method,
) -> Response<Body> {
    let lock = state.cache_lock(&format!("pypi:file:{}:{project}:{filename}", repo.id));
    let _guard = lock.lock().await;
    let cached = sqlx::query_as::<_, CachedFile>(
        "SELECT digest, content_type FROM pypi_file_cache WHERE repository_id = ? AND project = ? AND filename = ?",
    )
    .bind(&repo.id).bind(project).bind(filename)
    .fetch_optional(&state.db).await;
    if let Ok(Some(cached)) = cached
        && let Ok((metadata, file)) = state.storage.open(&cached.digest).await
    {
        record_cache("pypi", "file", CacheResult::Hit);
        return blob_response(file, metadata.size, cached.content_type.as_deref(), method);
    }

    let raw = match load_project(state, repo, settings, project).await {
        Ok(raw) => raw,
        Err(status) => return response(status, "unable to load project page"),
    };
    let Ok(document) = serde_json::from_str::<Value>(&raw) else {
        return response(StatusCode::INTERNAL_SERVER_ERROR, "cached project page is not valid JSON");
    };
    let Ok(page) = settings.index.join(&format!("{project}/")) else {
        return response(StatusCode::BAD_REQUEST, "invalid project URL");
    };
    let Some((target, expected_sha256)) = find_file(&document, &page, filename) else {
        return response(StatusCode::NOT_FOUND, "file not listed on the project page");
    };
    if !file_url_allowed(settings, &target) {
        return response(StatusCode::BAD_GATEWAY, "upstream file host is not allowed");
    }

    let upstream = match state.upstream.execute(&target, || state.http.get(target.clone())).await {
        Ok(upstream) => upstream,
        Err(UpstreamError::CircuitOpen) => {
            return response(StatusCode::SERVICE_UNAVAILABLE, "file upstream temporarily unavailable");
        }
        Err(error) => {
            tracing::warn!(%error, project, filename, "PyPI file upstream request failed");
            return response(StatusCode::BAD_GATEWAY, "file upstream unavailable");
        }
    };
    if !upstream.status().is_success() {
        return response(StatusCode::BAD_GATEWAY, "file upstream returned an error");
    }
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let reader = StreamReader::new(upstream.bytes_stream().map_err(io::Error::other));
    let blob = match state.storage.put(reader, content_type.as_deref()).await {
        Ok(blob) => blob,
        Err(StorageError::Io(_)) => return response(StatusCode::BAD_GATEWAY, "file stream failed"),
        Err(error) => {
            tracing::error!(%error, "failed to store PyPI file");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "file storage failed");
        }
    };
    // The stored blob stays unreferenced on a mismatch, so GC reclaims it.
    if let Some(expected) = &expected_sha256
        && !expected.eq_ignore_ascii_case(&blob.digest)
    {
        tracing::error!(project, filename, expected, actual = %blob.digest, "PyPI file hash mismatch");
        return response(StatusCode::BAD_GATEWAY, "upstream file does not match the published hash");
    }
    if let Err(error) = sqlx::query(
        "INSERT INTO pypi_file_cache (repository_id, project, filename, digest, upstream_url, content_type) \
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(repository_id, project, filename) DO UPDATE SET \
         digest = excluded.digest, upstream_url = excluded.upstream_url, content_type = excluded.content_type",
    )
    .bind(&repo.id).bind(project).bind(filename).bind(&blob.digest).bind(target.as_str()).bind(&content_type)
    .execute(&state.db).await
    {
        tracing::error!(%error, "failed to persist PyPI file cache entry");
        return response(StatusCode::INTERNAL_SERVER_ERROR, "file cache metadata failed");
    }
    let owner = format!("{}:{project}:{filename}", repo.id);
    if let Err(error) = state.storage.add_reference(&blob.digest, "pypi_file", &owner).await {
        tracing::error!(%error, "failed to add PyPI file blob reference");
    }
    record_cache("pypi", "file", CacheResult::Miss);
    match state.storage.open(&blob.digest).await {
        Ok((metadata, file)) => blob_response(file, metadata.size, content_type.as_deref(), method),
        Err(_) => response(StatusCode::INTERNAL_SERVER_ERROR, "stored file could not be opened"),
    }
}

/// Returns the upstream PEP 691 document for `project`, from cache when fresh,
/// revalidated with the stored validators otherwise.
async fn load_project(
    state: &AppState, repo: &ProxyRepository, settings: &Settings, project: &str,
) -> Result<String, StatusCode> {
    let lock = state.cache_lock(&format!("pypi:project:{}:{project}", repo.id));
    let _guard = lock.lock().await;
    let policy = settings.cache;
    let cached = sqlx::query_as::<_, CachedProject>(
        "SELECT document_json, etag, last_modified, \
         CASE WHEN expires_at > strftime('%Y-%m-%dT%H:%M:%fZ','now') THEN 1 ELSE 0 END AS fresh \
         FROM pypi_project_cache WHERE repository_id = ? AND project = ?",
    )
    .bind(&repo.id).bind(project)
    .fetch_optional(&state.db).await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(cached) = cached.as_ref().filter(|cached| cached.fresh == 1) {
        record_cache("pypi", "index", CacheResult::Hit);
        return Ok(cached.document_json.clone());
    }

    let url = settings.index.join(&format!("{project}/")).map_err(|_| StatusCode::BAD_REQUEST)?;
    let etag = cached.as_ref().and_then(|cached| cached.etag.clone());
    let last_modified = cached.as_ref().and_then(|cached| cached.last_modified.clone());
    let build = || {
        let mut request = state.http.get(url.clone()).header(header::ACCEPT, JSON_TYPE);
        if let Some(etag) = &etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = &last_modified {
            request = request.header(header::IF_MODIFIED_SINCE, last_modified);
        }
        request
    };
    let stale = |cached: Option<CachedProject>, status: StatusCode| match cached {
        Some(cached) if policy.stale_on_error => {
            record_cache("pypi", "index", CacheResult::Stale);
            Ok(cached.document_json)
        }
        _ => Err(status),
    };
    let upstream = match state.upstream.execute(&url, build).await {
        Ok(upstream) => upstream,
        Err(error) => {
            tracing::warn!(%error, project, "PyPI index upstream request failed");
            let status = match error {
                UpstreamError::CircuitOpen => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::BAD_GATEWAY,
            };
            return stale(cached, status);
        }
    };
    let expires = policy.expires_modifier();
    match upstream.status() {
        StatusCode::NOT_MODIFIED => {
            let Some(cached) = cached else { return Err(StatusCode::BAD_GATEWAY) };
            sqlx::query(
                "UPDATE pypi_project_cache SET expires_at = strftime('%Y-%m-%dT%H:%M:%fZ','now', ?), \
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE repository_id = ? AND project = ?",
            )
            .bind(&expires).bind(&repo.id).bind(project)
            .execute(&state.db).await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            record_cache("pypi", "index", CacheResult::Revalidated);
            return Ok(cached.document_json);
        }
        StatusCode::NOT_FOUND => return Err(StatusCode::NOT_FOUND),
        status if status.is_server_error() => return stale(cached, StatusCode::BAD_GATEWAY),
        status if !status.is_success() => return Err(StatusCode::BAD_GATEWAY),
        _ => {}
    }
    let header_value = |name| upstream.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let etag = header_value(header::ETAG);
    let last_modified = header_value(header::LAST_MODIFIED);
    let body = upstream.bytes().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if body.len() > policy.metadata_max_bytes() {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let document: Value = serde_json::from_slice(&body)
        .ok()
        .filter(|document: &Value| document.get("files").is_some_and(Value::is_array))
        .ok_or_else(|| {
            tracing::warn!(project, "PyPI upstream did not return a PEP 691 JSON project page");
            StatusCode::BAD_GATEWAY
        })?;
    let raw = serde_json::to_string(&document).map_err(|_| StatusCode::BAD_GATEWAY)?;
    sqlx::query(
        "INSERT INTO pypi_project_cache (repository_id, project, document_json, etag, last_modified, expires_at) \
         VALUES (?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now', ?)) \
         ON CONFLICT(repository_id, project) DO UPDATE SET document_json = excluded.document_json, \
         etag = excluded.etag, last_modified = excluded.last_modified, expires_at = excluded.expires_at, \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
    )
    .bind(&repo.id).bind(project).bind(&raw).bind(etag).bind(last_modified).bind(&expires)
    .execute(&state.db).await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    record_cache("pypi", "index", CacheResult::Miss);
    Ok(raw)
}

fn parse_settings(config: &str, allow_private_upstreams: bool) -> Result<Settings, String> {
    let parsed: PypiConfig = serde_json::from_str(config).map_err(|error| error.to_string())?;
    let (raw, file_hosts) = match parsed.upstream {
        Some(upstream) => (upstream.url, upstream.file_hosts),
        None => (DEFAULT_INDEX.to_owned(), None),
    };
    let mut index = reqwest::Url::parse(&raw).map_err(|error| error.to_string())?;
    if index.scheme() != "https" || !index.username().is_empty() || index.password().is_some() {
        return Err("upstream must be an HTTPS URL without embedded credentials".into());
    }
    let host = index.host_str().ok_or("upstream must include a host")?.to_owned();
    ensure_allowed_host(&host, allow_private_upstreams)?;
    if !index.path().ends_with('/') {
        let path = format!("{}/", index.path());
        index.set_path(&path);
    }
    // pypi.org serves its files from a separate host.
    let file_hosts = file_hosts.unwrap_or_else(|| {
        if host == "pypi.org" { vec!["files.pythonhosted.org".to_owned()] } else { Vec::new() }
    });
    for file_host in &file_hosts {
        ensure_allowed_host(file_host, allow_private_upstreams)?;
    }
    Ok(Settings { index, file_hosts, cache: CachePolicy::from_config(&parsed.cache) })
}

/// Files may come from the index host and port, or from a listed file host
/// on the default HTTPS port, never with embedded credentials.
fn file_url_allowed(settings: &Settings, target: &reqwest::Url) -> bool {
    let same_index_host = target.host_str() == settings.index.host_str()
        && target.port_or_known_default() == settings.index.port_or_known_default();
    let listed_file_host = target.host_str().is_some_and(|host| settings.file_hosts.iter().any(|h| h == host))
        && target.port_or_known_default() == Some(443);
    target.scheme() == "https"
        && target.username().is_empty()
        && target.password().is_none()
        && (same_index_host || listed_file_host)
}

/// Upstream URL (resolved against the project page, as PEP 691 allows relative
/// URLs) and published SHA-256 of `filename`.
fn find_file(document: &Value, page: &reqwest::Url, filename: &str) -> Option<(reqwest::Url, Option<String>)> {
    let file = document["files"]
        .as_array()?
        .iter()
        .find(|file| file["filename"].as_str() == Some(filename))?;
    let url = page.join(file["url"].as_str()?).ok()?;
    let sha256 = file["hashes"]["sha256"].as_str().map(str::to_owned);
    Some((url, sha256))
}

/// The document's file entries as clients should see them: URLs point at
/// Vectra and PEP 658 metadata keys are removed.
fn client_files(document: &Value, project: &str, base: &str) -> Vec<Value> {
    let Some(files) = document["files"].as_array() else { return Vec::new() };
    files
        .iter()
        .filter_map(|file| {
            let filename = file["filename"].as_str().filter(|name| valid_filename(name))?;
            let mut file = file.as_object()?.clone();
            for key in METADATA_KEYS {
                file.remove(key);
            }
            file.insert("url".to_owned(), Value::String(format!("{base}/pypi/files/{project}/{filename}")));
            Some(Value::Object(file))
        })
        .collect()
}

/// PEP 503 project page for `files` already rewritten by [`client_files`].
fn render_html(project: &str, files: &[Value]) -> String {
    let escape = crate::ui::escape;
    let mut html = format!(
        "<!DOCTYPE html>\n<html><head><meta name=\"pypi:repository-version\" content=\"1.1\">\
         <title>Links for {0}</title></head><body><h1>Links for {0}</h1>\n",
        escape(project)
    );
    for file in files {
        let (Some(filename), Some(url)) = (file["filename"].as_str(), file["url"].as_str()) else { continue };
        let mut href = url.to_owned();
        if let Some(sha256) = file["hashes"]["sha256"].as_str().filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit())) {
            href.push_str("#sha256=");
            href.push_str(sha256);
        }
        let mut attributes = String::new();
        if let Some(requires) = file["requires-python"].as_str() {
            attributes.push_str(&format!(" data-requires-python=\"{}\"", escape(requires)));
        }
        match &file["yanked"] {
            Value::Bool(true) => attributes.push_str(" data-yanked=\"\""),
            Value::String(reason) => attributes.push_str(&format!(" data-yanked=\"{}\"", escape(reason))),
            _ => {}
        }
        html.push_str(&format!("<a href=\"{}\"{attributes}>{}</a><br>\n", escape(&href), escape(filename)));
    }
    html.push_str("</body></html>\n");
    html
}

/// Picks the representation: PEP 691 JSON when the client lists it, otherwise
/// HTML, labelled with the PEP 691 HTML type when the client asked for that.
// ponytail: q-values are ignored; pip and uv rank JSON first anyway.
fn negotiate(headers: &HeaderMap) -> &'static str {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if accept.contains(JSON_TYPE) {
        JSON_TYPE
    } else if accept.contains(HTML_TYPE) {
        HTML_TYPE
    } else {
        "text/html; charset=utf-8"
    }
}

/// PEP 503 normalization: lowercase, runs of `-`, `_` and `.` become one `-`.
fn normalize(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !normalized.ends_with('-') {
                normalized.push('-');
            }
        } else {
            normalized.push(c.to_ascii_lowercase());
        }
    }
    normalized
}

/// Project names as PEP 508 allows them: ASCII letters, digits, `-`, `_`
/// and `.`, starting and ending with a letter or digit.
fn valid_project(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=200).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_filename(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '?', '#', '%', '"', '<', '>'])
        && !name.chars().any(char::is_control)
}

fn redirect(location: &str) -> Response<Body> {
    Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header(header::LOCATION, location)
        .body(Body::empty())
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(config: &str) -> Settings {
        parse_settings(config, false).expect("settings")
    }

    #[test]
    fn normalizes_and_validates_project_names() {
        assert_eq!(normalize("Django_REST.framework"), "django-rest-framework");
        assert_eq!(normalize("a-_.b"), "a-b");
        assert!(valid_project("zope.interface"));
        for name in ["", "-a", "a-", "a/b", "..", "a b"] {
            assert!(!valid_project(name), "{name:?}");
        }
        assert!(valid_filename("pkg-1.0+local-py3-none-any.whl"));
        for name in ["", ".hidden", "a/b", "a%2Fb", "a\"b"] {
            assert!(!valid_filename(name), "{name:?}");
        }
    }

    #[test]
    fn defaults_to_pypi_and_its_file_host() {
        let default = settings("{}");
        assert_eq!(default.index.as_str(), "https://pypi.org/simple/");
        assert_eq!(default.file_hosts, ["files.pythonhosted.org"]);

        let mirror = settings(r#"{"upstream":{"url":"https://mirror.example/pypi/simple"}}"#);
        assert_eq!(mirror.index.path(), "/pypi/simple/", "a trailing slash keeps joins inside the index");
        assert!(mirror.file_hosts.is_empty());

        assert!(parse_settings(r#"{"upstream":{"url":"http://pypi.org/simple/"}}"#, false).is_err());
        assert!(parse_settings(r#"{"upstream":{"url":"https://pypi.org/","file_hosts":["10.0.0.1"]}}"#, false).is_err());
    }

    #[test]
    fn file_urls_are_limited_to_the_index_and_file_hosts() {
        let settings = settings("{}");
        let allowed = |url: &str| file_url_allowed(&settings, &reqwest::Url::parse(url).unwrap());
        assert!(allowed("https://files.pythonhosted.org/packages/a/b/pkg.whl"));
        assert!(allowed("https://pypi.org/packages/pkg.whl"));
        assert!(!allowed("http://files.pythonhosted.org/pkg.whl"));
        assert!(!allowed("https://files.pythonhosted.org:8443/pkg.whl"));
        assert!(!allowed("https://user:pw@files.pythonhosted.org/pkg.whl"));
        assert!(!allowed("https://evil.example/pkg.whl"));
    }

    #[test]
    fn rewrites_files_and_renders_both_representations() {
        let document = json!({
            "meta": {"api-version": "1.1"},
            "name": "demo",
            "files": [
                {"filename": "demo-1.0-py3-none-any.whl", "url": "../../packages/demo-1.0-py3-none-any.whl",
                 "hashes": {"sha256": "ab12"}, "requires-python": ">=3.8", "core-metadata": {"sha256": "cd"},
                 "yanked": "broken build"},
                {"filename": "demo-0.9.tar.gz", "url": "https://files.pythonhosted.org/demo-0.9.tar.gz",
                 "hashes": {}, "yanked": false},
                {"filename": "../escape", "url": "https://files.pythonhosted.org/x"}
            ]
        });
        let files = client_files(&document, "demo", "http://vectra:8080");
        assert_eq!(files.len(), 2, "unsafe filenames are dropped");
        assert_eq!(files[0]["url"], "http://vectra:8080/pypi/files/demo/demo-1.0-py3-none-any.whl");
        assert!(files[0].get("core-metadata").is_none());

        let html = render_html("demo", &files);
        assert!(html.contains(
            r#"<a href="http://vectra:8080/pypi/files/demo/demo-1.0-py3-none-any.whl#sha256=ab12" data-requires-python="&gt;=3.8" data-yanked="broken build">"#
        ), "{html}");
        assert!(html.contains(r#"demo-0.9.tar.gz">demo-0.9.tar.gz</a>"#), "{html}");

        let page = reqwest::Url::parse("https://pypi.org/simple/demo/").unwrap();
        let (url, sha256) = find_file(&document, &page, "demo-1.0-py3-none-any.whl").unwrap();
        assert_eq!(url.as_str(), "https://pypi.org/packages/demo-1.0-py3-none-any.whl");
        assert_eq!(sha256.as_deref(), Some("ab12"));
        assert!(find_file(&document, &page, "missing.whl").is_none());
    }

    #[test]
    fn negotiates_json_for_pip_and_html_otherwise() {
        let with_accept = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT, value.parse().unwrap());
            negotiate(&headers)
        };
        assert_eq!(
            with_accept("application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html; q=0.1, text/html; q=0.01"),
            JSON_TYPE
        );
        assert_eq!(with_accept("application/vnd.pypi.simple.v1+html"), HTML_TYPE);
        assert_eq!(negotiate(&HeaderMap::new()), "text/html; charset=utf-8");
    }
}
