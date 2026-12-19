//! PyPI repositories: a read-only proxy here, hosted repositories in
//! [`crate::pypi_hosted`]. Both serve the PEP 503 HTML and PEP 691 JSON simple
//! index plus distribution files.
//!
//! Routes are `/pypi/simple/<project>/` and `/pypi/files/<project>/<filename>`
//! for the single proxy, the same below `/pypi/<repository>/` for any PyPI
//! repository, and `POST /pypi/<repository>/` for uploads.
//! The upstream is always asked for PEP 691 JSON, which is cached as is; each
//! client gets JSON or HTML depending on `Accept`. File URLs are rewritten to
//! point at Vectra, and a downloaded file is only cached when its SHA-256
//! matches the hash the index published for it.

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, Method, Response, StatusCode},
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    cache::{CacheConfig, CachePolicy},
    data_plane::{
        blob_response, document_response, fetch_to_blob, find_named, find_single_proxy, read_sources,
        request_base, response, IndexCache, ProxyRules, RepositoryRecord,
    },
    net::ensure_allowed_host,
    observability::{record_cache, CacheResult},
    state::AppState,
};

const JSON_TYPE: &str = "application/vnd.pypi.simple.v1+json";
const HTML_TYPE: &str = "application/vnd.pypi.simple.v1+html";
const DEFAULT_INDEX: &str = "https://pypi.org/simple/";
/// Names a file's PEP 658 metadata declaration has had (PEP 714 renamed it).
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
    rules: ProxyRules,
}

#[derive(FromRow)]
struct CachedFile {
    digest: String,
    content_type: Option<String>,
}

pub(crate) enum Route {
    /// Normalized project name.
    Project(String),
    /// Normalized project name and file name.
    File(String, String),
    Upload,
    Admin { project: String, filename: String, action: AdminAction },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AdminAction {
    Yank,
    Unyank,
    Delete,
}

pub async fn dispatch(State(state): State<AppState>, request: Request) -> Response<Body> {
    let (method, headers) = (request.method().clone(), request.headers().clone());
    let full_path = request.uri().path().to_owned();
    let path = full_path.strip_prefix("/pypi/").unwrap_or_default();
    // `/pypi/simple/` and `/pypi/files/` address the single proxy; any PyPI
    // repository is also reachable by name at `/pypi/<repository>/`.
    let (named, rest) = match path.split_once('/') {
        Some(("simple" | "files", _)) => (None, path),
        Some((name, rest)) => (Some(name), rest),
        None => (Some(path), ""),
    };
    let prefix = named.map_or_else(|| "/pypi".to_owned(), |name| format!("/pypi/{name}"));
    let route = match route(&method, rest, &prefix) {
        Ok(route) => route,
        Err(response) => return response,
    };

    let lookup = match named {
        Some(name) => find_named(&state, "pypi", name).await,
        None => find_single_proxy(&state, "pypi").await,
    };
    let repository = match lookup {
        Ok(Some(repository)) => repository,
        Ok(None) if named.is_some() => return response(StatusCode::NOT_FOUND, "no PyPI repository by that name"),
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled PyPI proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve PyPI repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    if matches!(route, Route::Upload) {
        if let Err(error) = crate::auth::guard_publish(&state, &headers, &repository.id).await {
            return error.into_response();
        }
    } else if let Err(error) = crate::auth::guard_repository(&state, &headers, &repository.id).await {
        return error;
    }
    let files_url = format!("{}{prefix}", request_base(&state, &headers));

    match repository.kind.as_str() {
        "proxy" => {
            if matches!(route, Route::Admin { .. }) {
                return response(StatusCode::METHOD_NOT_ALLOWED, "admin actions are only supported for hosted PyPI repositories");
            }
        }
        "hosted" => {
            if let Route::Admin { project, filename, action } = route {
                if let Err(error) = crate::auth::guard_admin(&state, &headers).await {
                    return error.into_response();
                }
                return crate::pypi_hosted::handle_admin_action(&state, &repository.id, &project, &filename, action, request).await;
            }
            return crate::pypi_hosted::handle(&state, &repository.id, &repository.config, route, &files_url, &headers, &method, request)
                .await;
        }
        "group" => {
            if matches!(route, Route::Admin { .. }) {
                return response(StatusCode::METHOD_NOT_ALLOWED, "admin actions are only supported for hosted PyPI repositories");
            }
            let sources = match read_sources(&state, &repository, "pypi").await {
                Ok(sources) if !sources.is_empty() => sources,
                Ok(_) => return response(StatusCode::NOT_FOUND, "PyPI group has no usable members"),
                Err(status) => return response(status, "repository lookup failed"),
            };
            return serve_group(&state, &sources, route, &files_url, &headers, &method).await;
        }
        _ => return response(StatusCode::NOT_FOUND, "unknown PyPI repository kind"),
    }
    let settings = match parse_settings(&repository.config, state.config.allow_private_upstreams) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, repository_id = %repository.id, "invalid PyPI repository configuration");
            return response(StatusCode::BAD_GATEWAY, "invalid PyPI repository configuration");
        }
    };
    match route {
        Route::Project(project) => {
            // Served from a prepared body while the cached document is fresh: a large
            // project (pydantic-core: 10 MB) is otherwise read, parsed and rewritten per request.
            let content_type = negotiate(&headers);
            let key = format!("pypi\n{}\n{project}\n{content_type}\n{files_url}", repository.id);
            let fetch = load_project(&state, &repository, &settings, &project);
            let (name, url) = (project.clone(), files_url.clone());
            let build = move |raw: String| {
                let document = serde_json::from_str::<Value>(&raw).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                project_body(document, &name, &url, content_type)
            };
            match crate::data_plane::prepared(&state, ("pypi", "index"), key, fetch, build).await {
                Ok(document) => crate::data_plane::prepared_response(
                    &headers, &method, content_type, &document, settings.cache.client_max_age_seconds,
                ),
                Err(status) => response(status, "PyPI upstream request failed"),
            }
        }
        Route::File(project, filename) => {
            serve_file(&state, &repository, &settings, &project, &filename, &method).await
        }
        Route::Upload => response(StatusCode::METHOD_NOT_ALLOWED, "this is a proxy repository; upload to a hosted repository"),
        Route::Admin { .. } => response(StatusCode::METHOD_NOT_ALLOWED, "admin actions are only supported for hosted PyPI repositories"),
    }
}

/// Parses a path below the repository prefix. Non-canonical project URLs are
/// redirected (PEP 503: clients may request any spelling; the canonical URL is
/// the normalized name with a trailing slash).
fn route(method: &Method, path: &str, prefix: &str) -> Result<Route, Response<Body>> {
    if *method == Method::POST && matches!(path, "" | "legacy" | "legacy/") {
        return Ok(Route::Upload);
    }
    if let Some(rest) = path.strip_prefix("admin/") {
        let mut parts = rest.splitn(3, '/');
        let (Some(project), Some(filename), action) = (parts.next(), parts.next(), parts.next()) else {
            return Err(response(StatusCode::NOT_FOUND, "unknown PyPI admin route"));
        };
        if !valid_project(project) || !valid_filename(filename) {
            return Err(response(StatusCode::BAD_REQUEST, "invalid project or filename"));
        }
        let project = normalize(project);
        let route = match (method, action) {
            (&Method::POST, Some("yank")) => Route::Admin { project, filename: filename.to_owned(), action: AdminAction::Yank },
            (&Method::POST, Some("unyank")) => Route::Admin { project, filename: filename.to_owned(), action: AdminAction::Unyank },
            (&Method::DELETE, None) => Route::Admin { project, filename: filename.to_owned(), action: AdminAction::Delete },
            (&Method::POST, _) | (&Method::DELETE, _) => return Err(response(StatusCode::NOT_FOUND, "unknown PyPI admin route")),
            _ => return Err(response(StatusCode::METHOD_NOT_ALLOWED, "supported: POST .../yank, POST .../unyank, DELETE .../<filename>")),
        };
        return Ok(route);
    }
    if *method != Method::GET && *method != Method::HEAD {
        return Err(response(StatusCode::METHOD_NOT_ALLOWED, "only GET and HEAD are supported here"));
    }
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["simple", project] | ["simple", project, ""] if valid_project(project) => {
            let normalized = normalize(project);
            if *project != normalized || !path.ends_with('/') {
                return Err(redirect(&format!("{prefix}/simple/{normalized}/")));
            }
            Ok(Route::Project(normalized))
        }
        ["files", project, filename]
            if valid_project(project) && *project == normalize(project) && valid_filename(filename) =>
        {
            Ok(Route::File((*project).to_owned(), (*filename).to_owned()))
        }
        _ => Err(response(StatusCode::NOT_FOUND, "unknown PyPI route")),
    }
}

/// A project page in the representation the client asked for. `document` is
/// PEP 691 JSON; its file URLs are pointed at `files_url`.
pub(crate) fn project_response(
    document: Value, project: &str, files_url: &str, headers: &HeaderMap, method: &Method, max_age: u64,
) -> Response<Body> {
    let content_type = negotiate(headers);
    match project_body(document, project, files_url, content_type) {
        Ok(bytes) => document_response(headers, method, content_type, bytes, max_age),
        Err(status) => response(status, "project page serialization failed"),
    }
}

/// The project page in `content_type` (from [`negotiate`]), file URLs pointed at `files_url`.
fn project_body(mut document: Value, project: &str, files_url: &str, content_type: &str) -> Result<Vec<u8>, StatusCode> {
    let files = client_files(&document, project, files_url);
    if content_type == JSON_TYPE {
        document["files"] = Value::Array(files);
        serde_json::to_vec(&document).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    } else {
        Ok(render_html(project, &files).into_bytes())
    }
}

async fn serve_file(
    state: &AppState, repo: &RepositoryRecord, settings: &Settings, project: &str, filename: &str,
    method: &Method,
) -> Response<Body> {
    if settings.rules.excludes(project, normalize) {
        return response(StatusCode::NOT_FOUND, "file not found");
    }
    let lock = state.cache_lock(&format!("pypi:file:{}:{project}:{filename}", repo.id));
    let _guard = lock.lock().await;
    let cached = sqlx::query_as::<_, CachedFile>(
        "SELECT digest, content_type FROM pypi_file_cache WHERE repository_id = $1 AND project = $2 AND filename = $3",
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
        Ok((raw, _)) => raw,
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

    let (blob, content_type) = match fetch_to_blob(state, &target, expected_sha256.as_deref(), settings.rules.credentials(&settings.index, &target)).await {
        Ok(fetched) => fetched,
        Err(response) => return response,
    };
    if let Err(error) = sqlx::query(
        "INSERT INTO pypi_file_cache (repository_id, project, filename, digest, upstream_url, content_type) \
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT(repository_id, project, filename) DO UPDATE SET \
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

/// A read through a group. Project pages union the files of every member that
/// has the project; a file is served by the first member that has it. Hosted
/// members shadow proxy members for a project name, so a private package
/// cannot be shadowed by a public one with the same name.
async fn serve_group(
    state: &AppState, sources: &[RepositoryRecord], route: Route, files_url: &str, headers: &HeaderMap,
    method: &Method,
) -> Response<Body> {
    match route {
        Route::Project(project) => group_project_page(state, sources, &project, files_url, headers, method).await,
        Route::File(project, filename) => group_file(state, sources, &project, &filename, method).await,
        Route::Upload => response(StatusCode::METHOD_NOT_ALLOWED, "publish to a hosted member of the group"),
        Route::Admin { .. } => response(StatusCode::METHOD_NOT_ALLOWED, "admin actions are only supported for hosted PyPI repositories"),
    }
}

async fn group_project_page(
    state: &AppState, sources: &[RepositoryRecord], project: &str, files_url: &str, headers: &HeaderMap,
    method: &Method,
) -> Response<Body> {
    let mut hosted_files = Vec::new();
    let mut hosted_project = false;
    for source in sources.iter().filter(|source| source.kind == "hosted") {
        match crate::pypi_hosted::project_files(state, &source.id, project).await {
            Ok(files) if !files.is_empty() => {
                hosted_project = true;
                push_unique(&mut hosted_files, files);
            }
            Ok(_) => {}
            Err(error) => return database_failure(error),
        }
    }
    let (files, max_age) = if hosted_project {
        (hosted_files, 0)
    } else {
        let mut files = Vec::new();
        let mut max_age = u64::MAX;
        let mut first_error = None;
        for source in sources.iter().filter(|source| source.kind == "proxy") {
            let settings = match parse_settings(&source.config, state.config.allow_private_upstreams) {
                Ok(settings) => settings,
                Err(error) => {
                    tracing::error!(%error, repository_id = %source.id, "invalid PyPI repository configuration");
                    return response(StatusCode::BAD_GATEWAY, "invalid PyPI repository configuration");
                }
            };
            match load_project(state, source, &settings, project).await {
                Ok((raw, _)) => match serde_json::from_str::<Value>(&raw) {
                    Ok(document) => {
                        if let Some(items) = document["files"].as_array() {
                            push_unique(&mut files, items.iter().cloned());
                        }
                        max_age = max_age.min(settings.cache.client_max_age_seconds);
                    }
                    Err(_) => {
                        return response(StatusCode::INTERNAL_SERVER_ERROR, "cached project page is not valid JSON");
                    }
                },
                Err(StatusCode::NOT_FOUND) => {}
                Err(status) => {
                    first_error.get_or_insert(status);
                }
            }
        }
        if files.is_empty() {
            return response(first_error.unwrap_or(StatusCode::NOT_FOUND), "PyPI upstream request failed");
        }
        (files, if max_age == u64::MAX { 0 } else { max_age })
    };
    let document = json!({ "meta": { "api-version": "1.1" }, "name": project, "files": files });
    project_response(document, project, files_url, headers, method, max_age)
}

async fn group_file(
    state: &AppState, sources: &[RepositoryRecord], project: &str, filename: &str, method: &Method,
) -> Response<Body> {
    let mut hosted_project = false;
    for source in sources.iter().filter(|source| source.kind == "hosted") {
        match crate::pypi_hosted::file_digest(state, &source.id, project, filename).await {
            Ok(Some(digest)) => {
                return match state.storage.open(&digest).await {
                    Ok((metadata, file)) => blob_response(file, metadata.size, None, method),
                    Err(error) => {
                        tracing::error!(%error, digest, "hosted PyPI file could not be opened");
                        response(StatusCode::INTERNAL_SERVER_ERROR, "stored file could not be opened")
                    }
                };
            }
            Ok(None) => {}
            Err(error) => return database_failure(error),
        }
        match crate::pypi_hosted::project_exists(state, &source.id, project).await {
            Ok(true) => hosted_project = true,
            Ok(false) => {}
            Err(error) => return database_failure(error),
        }
    }
    if hosted_project {
        return response(StatusCode::NOT_FOUND, "file not found");
    }

    let mut first_error = None;
    for source in sources.iter().filter(|source| source.kind == "proxy") {
        let settings = match parse_settings(&source.config, state.config.allow_private_upstreams) {
            Ok(settings) => settings,
            Err(error) => {
                tracing::error!(%error, repository_id = %source.id, "invalid PyPI repository configuration");
                return response(StatusCode::BAD_GATEWAY, "invalid PyPI repository configuration");
            }
        };
        let served = serve_file(state, source, &settings, project, filename, method).await;
        match served.status() {
            StatusCode::NOT_FOUND => {}
            // A redirect is a stored object signed for the client (`VECTRA_S3_REDIRECT_SECONDS`).
            status if status.is_success() || status.is_redirection() => return served,
            status => {
                first_error.get_or_insert(status);
            }
        }
    }
    match first_error {
        Some(status) => response(status, "PyPI upstream request failed"),
        None => response(StatusCode::NOT_FOUND, "file not found"),
    }
}

/// Appends files whose name is not present yet; the first member wins when two
/// publish the same file name.
fn push_unique(target: &mut Vec<Value>, files: impl IntoIterator<Item = Value>) {
    for file in files {
        let Some(filename) = file["filename"].as_str() else { continue };
        if target.iter().any(|existing| existing["filename"].as_str() == Some(filename)) {
            continue;
        }
        target.push(file);
    }
}

fn database_failure(error: sqlx::Error) -> Response<Body> {
    tracing::error!(%error, "PyPI repository query failed");
    response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed")
}

/// Returns the upstream PEP 691 document for `project` through the shared
/// index cache.
async fn load_project(
    state: &AppState, repo: &RepositoryRecord, settings: &Settings, project: &str,
) -> Result<(String, std::time::Duration), StatusCode> {
    if settings.rules.excludes(project, normalize) {
        return Err(StatusCode::NOT_FOUND);
    }
    let url = settings.index.join(&format!("{project}/")).map_err(|_| StatusCode::BAD_REQUEST)?;
    let cache = IndexCache {
        format: "pypi",
        table: "pypi_project_cache",
        key_column: "project",
        repository_id: repo.id.clone(),
        key: project.to_owned(),
        auth: settings.rules.credentials(&settings.index, &url),
        url,
        accept: Some(JSON_TYPE),
        policy: settings.cache,
    };
    crate::data_plane::load_index_fresh(state, &cache, |body| {
        let document: Value = serde_json::from_slice(body).ok()?;
        document.get("files").is_some_and(Value::is_array).then(|| serde_json::to_string(&document).ok())?
    })
    .await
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
    Ok(Settings { index, file_hosts, cache: CachePolicy::from_config(&parsed.cache), rules: ProxyRules::from_config(config)? })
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
/// The upstream URL and SHA-256 of `filename`. `<file>.metadata` is the PEP
/// 658 metadata of a listed file that declares one, next to it upstream.
fn find_file(document: &Value, page: &reqwest::Url, filename: &str) -> Option<(reqwest::Url, Option<String>)> {
    let files = document["files"].as_array()?;
    let listed = |name: &str| files.iter().find(|file| file["filename"].as_str() == Some(name));
    if let Some(file) = listed(filename) {
        let url = page.join(file["url"].as_str()?).ok()?;
        return Some((url, file["hashes"]["sha256"].as_str().map(str::to_owned)));
    }
    let file = listed(filename.strip_suffix(".metadata")?)?;
    let declared = core_metadata(file)?;
    let mut url = page.join(file["url"].as_str()?).ok()?;
    url.set_fragment(None);
    let path = format!("{}.metadata", url.path());
    url.set_path(&path);
    Some((url, declared["sha256"].as_str().map(str::to_owned)))
}

/// A file's PEP 658 metadata declaration under any of its names (PEP 714
/// renamed it): `true` or `{"sha256": ...}`; `None` when absent or `false`.
fn core_metadata(file: &Value) -> Option<Value> {
    let declared = METADATA_KEYS.iter().find_map(|key| file.get(*key))?;
    match declared {
        Value::Bool(true) => Some(Value::Bool(true)),
        Value::Object(hashes) => {
            let sha256 = hashes.get("sha256").and_then(Value::as_str).filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
            Some(sha256.map_or(Value::Bool(true), |sha256| serde_json::json!({"sha256": sha256})))
        }
        _ => None,
    }
}

/// The document's file entries as clients should see them: URLs point at
/// Vectra and PEP 658 metadata keys are removed.
fn client_files(document: &Value, project: &str, files_url: &str) -> Vec<Value> {
    let Some(files) = document["files"].as_array() else { return Vec::new() };
    files
        .iter()
        .filter_map(|file| {
            let filename = file["filename"].as_str().filter(|name| valid_filename(name))?;
            let declared = core_metadata(&Value::Object(file.as_object()?.clone()));
            let mut file = file.as_object()?.clone();
            for key in METADATA_KEYS {
                file.remove(key);
            }
            // Both names, as PEP 714 asks of servers while older pip reads the old one.
            if let Some(declared) = declared {
                file.insert("core-metadata".to_owned(), declared.clone());
                file.insert("dist-info-metadata".to_owned(), declared);
            }
            file.insert("url".to_owned(), Value::String(format!("{files_url}/files/{project}/{filename}")));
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
        match &file["core-metadata"] {
            Value::Bool(true) => attributes.push_str(" data-core-metadata=\"true\" data-dist-info-metadata=\"true\""),
            Value::Object(hashes) => {
                if let Some(sha256) = hashes.get("sha256").and_then(Value::as_str) {
                    let value = format!("sha256={}", escape(sha256));
                    attributes.push_str(&format!(" data-core-metadata=\"{value}\" data-dist-info-metadata=\"{value}\""));
                }
            }
            _ => {}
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
pub(crate) fn normalize(name: &str) -> String {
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
pub(crate) fn valid_project(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=200).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn valid_filename(name: &str) -> bool {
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
                 "hashes": {"sha256": "ab12"}, "requires-python": ">=3.8", "data-dist-info-metadata": {"sha256": "cd".repeat(32)},
                 "yanked": "broken build"},
                {"filename": "demo-0.9.tar.gz", "url": "https://files.pythonhosted.org/demo-0.9.tar.gz",
                 "hashes": {}, "yanked": false},
                {"filename": "../escape", "url": "https://files.pythonhosted.org/x"}
            ]
        });
        let files = client_files(&document, "demo", "http://vectra:8080/pypi");
        assert_eq!(files.len(), 2, "unsafe filenames are dropped");
        assert_eq!(files[0]["url"], "http://vectra:8080/pypi/files/demo/demo-1.0-py3-none-any.whl");
        let declared = json!({"sha256": "cd".repeat(32)});
        assert_eq!(files[0]["core-metadata"], declared, "the PEP 658 declaration is kept under its current name");
        assert_eq!(files[0]["dist-info-metadata"], declared, "and its old one");
        assert!(files[0].get("data-dist-info-metadata").is_none() && files[1].get("core-metadata").is_none());

        let html = render_html("demo", &files);
        let digest = "cd".repeat(32);
        assert!(html.contains(&format!(
            r#"<a href="http://vectra:8080/pypi/files/demo/demo-1.0-py3-none-any.whl#sha256=ab12" data-requires-python="&gt;=3.8" data-core-metadata="sha256={digest}" data-dist-info-metadata="sha256={digest}" data-yanked="broken build">"#
        )), "{html}");
        assert!(html.contains(r#"demo-0.9.tar.gz">demo-0.9.tar.gz</a>"#), "{html}");

        let page = reqwest::Url::parse("https://pypi.org/simple/demo/").unwrap();
        let (url, sha256) = find_file(&document, &page, "demo-1.0-py3-none-any.whl").unwrap();
        assert_eq!(url.as_str(), "https://pypi.org/packages/demo-1.0-py3-none-any.whl");
        assert_eq!(sha256.as_deref(), Some("ab12"));
        assert!(find_file(&document, &page, "missing.whl").is_none());
        let (url, sha256) = find_file(&document, &page, "demo-1.0-py3-none-any.whl.metadata").unwrap();
        assert_eq!(url.as_str(), "https://pypi.org/packages/demo-1.0-py3-none-any.whl.metadata");
        assert_eq!(sha256, Some("cd".repeat(32)));
        assert!(find_file(&document, &page, "demo-0.9.tar.gz.metadata").is_none(), "no declaration, no metadata file");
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

    #[tokio::test]
    async fn proxy_project_page_hit_does_not_load_the_document() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use std::sync::atomic::Ordering;
        use tower::ServiceExt;
        // An "upstream" that only counts connections: a load that misses the row reaches it.
        let (port, connections) = crate::testing::counting_upstream(std::time::Duration::ZERO);

        let (_dir, state) = crate::testing::app_state(true).await;
        let index = format!("https://127.0.0.1:{port}/simple/");
        crate::testing::insert_repository(&state, "p", "pypi", "pypi", "proxy", &json!({"upstream": {"url": index}})).await;
        let document = json!({"meta": {"api-version": "1.0"}, "name": "demo", "files": [
            {"filename": "demo-1.0.tar.gz", "url": format!("{index}demo/demo-1.0.tar.gz"), "hashes": {"sha256": "ab12"}}
        ]});
        sqlx::query("INSERT INTO pypi_project_cache (repository_id, project, document_json, expires_at) VALUES ('p', 'demo', $1, strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
            .bind(document.to_string()).execute(&state.db).await.unwrap();
        let app = crate::data_plane::router().with_state(state.clone());
        let get = |accept: &str| Request::builder().uri("/pypi/simple/demo/").header("accept", accept).body(Body::empty()).unwrap();
        let body = |response: Response<Body>| async move { String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap() };

        let json_first = body(app.clone().oneshot(get(JSON_TYPE)).await.unwrap()).await;
        let html_first = body(app.clone().oneshot(get(HTML_TYPE)).await.unwrap()).await;
        assert!(json_first.contains("/pypi/files/demo/demo-1.0.tar.gz"), "{json_first}");
        assert!(html_first.contains("<a href="), "{html_first}");
        // Without the row, loading the page would go upstream; prepared hits must not, per representation.
        sqlx::query("DELETE FROM pypi_project_cache").execute(&state.db).await.unwrap();
        assert_eq!(body(app.clone().oneshot(get(JSON_TYPE)).await.unwrap()).await, json_first);
        assert_eq!(body(app.clone().oneshot(get(HTML_TYPE)).await.unwrap()).await, html_first);
        assert_eq!(connections.load(Ordering::SeqCst), 0, "a prepared hit loaded the project document");
    }

    #[tokio::test]
    async fn stale_project_page_is_answered_at_once_and_revalidated_once() {
        use axum::body::Body;
        use axum::http::Request;
        use std::{sync::atomic::Ordering, time::{Duration, Instant}};
        use tower::ServiceExt;
        let (port, connections) = crate::testing::counting_upstream(Duration::from_millis(400));
        let (_dir, state) = crate::testing::app_state(true).await;
        let index = format!("https://127.0.0.1:{port}/simple/");
        for (id, name, window) in [("p", "pypi", 3600), ("strict", "strict", 0)] {
            crate::testing::insert_repository(&state, id, name, "pypi", "proxy", &json!({
                "upstream": {"url": index}, "cache": {"stale_on_error": false, "stale_while_revalidate_seconds": window}
            })).await;
            let document = json!({"meta": {"api-version": "1.0"}, "name": "demo", "files": [
                {"filename": "demo-1.0.tar.gz", "url": format!("{index}demo/demo-1.0.tar.gz"), "hashes": {"sha256": "ab12"}}
            ]});
            sqlx::query("INSERT INTO pypi_project_cache (repository_id, project, document_json, expires_at) VALUES ($1, 'demo', $2, strftime('%Y-%m-%dT%H:%M:%fZ','now','-60 seconds'))")
                .bind(id).bind(document.to_string()).execute(&state.db).await.unwrap();
        }
        let app = crate::data_plane::router().with_state(state.clone());
        let get = |name: &str| Request::builder().uri(format!("/pypi/{name}/simple/demo/")).header("accept", JSON_TYPE).body(Body::empty()).unwrap();

        let started = Instant::now();
        let responses = futures_util::future::join_all((0..20).map(|_| app.clone().oneshot(get("pypi")))).await;
        assert!(responses.iter().all(|response| response.as_ref().unwrap().status() == StatusCode::OK));
        assert!(started.elapsed() < Duration::from_millis(300), "stale answers waited for the upstream: {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(connections.load(Ordering::SeqCst), 1, "one background revalidation for twenty stale requests");

        assert_eq!(app.clone().oneshot(get("strict")).await.unwrap().status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn group_pages_merge_hosted_members_and_serve_their_files() {
        use axum::body::Body;
        use axum::http::{header, Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;
        for (id, name) in [("h1", "internal"), ("h2", "private")] {
            crate::testing::insert_repository(&state, id, name, "pypi", "hosted", &json!({})).await;
        }
        crate::testing::insert_repository(
            &state, "g", "all", "pypi", "group", &json!({"members": ["h1", "h2"]}),
        ).await;
        for (id, filename, version, bytes) in [
            ("h1", "demo-1.0-py3-none-any.whl", "1.0", b"one".as_slice()),
            ("h2", "demo-2.0-py3-none-any.whl", "2.0", b"two".as_slice()),
        ] {
            let blob = state.storage.put(bytes, None).await.unwrap();
            sqlx::query(
                "INSERT INTO pypi_hosted_files (repository_id, project, filename, version, digest) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(id).bind("demo").bind(filename).bind(version).bind(&blob.digest)
            .execute(&state.db).await.unwrap();
        }

        let app = crate::data_plane::router().with_state(state.clone());
        let response = app.clone().oneshot(
            Request::builder()
                .uri("/pypi/all/simple/demo/")
                .header(header::ACCEPT, JSON_TYPE)
                .body(Body::empty())
                .unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let document: Value = serde_json::from_slice(&body).unwrap();
        let mut files: Vec<&str> = document["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["filename"].as_str().unwrap())
            .collect();
        files.sort_unstable();
        assert_eq!(files, ["demo-1.0-py3-none-any.whl", "demo-2.0-py3-none-any.whl"]);
        let url = document["files"][0]["url"].as_str().unwrap();
        assert!(url.contains("/pypi/all/files/demo/"), "{url}");

        let response = app.oneshot(
            Request::builder()
                .uri("/pypi/all/files/demo/demo-2.0-py3-none-any.whl")
                .body(Body::empty())
                .unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"two");
    }

    #[tokio::test]
    async fn hosted_members_shadow_proxies_for_a_project() {
        use axum::body::Body;
        use axum::http::{header, Request};
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(true).await;
        crate::testing::insert_repository(
            &state, "p", "public", "pypi", "proxy", &json!({"upstream": {"url": "https://127.0.0.1:1/"}}),
        ).await;
        crate::testing::insert_repository(&state, "h", "internal", "pypi", "hosted", &json!({})).await;
        crate::testing::insert_repository(
            &state, "g", "all", "pypi", "group", &json!({"members": ["p", "h"]}),
        ).await;
        let blob = state.storage.put(b"private".as_slice(), None).await.unwrap();
        sqlx::query(
            "INSERT INTO pypi_hosted_files (repository_id, project, filename, version, digest) \
             VALUES ('h', 'demo', 'demo-1.0-py3-none-any.whl', '1.0', $1)",
        )
        .bind(&blob.digest)
        .execute(&state.db)
        .await
        .unwrap();

        let app = crate::data_plane::router().with_state(state.clone());
        // The proxy would fail to connect, so a 200 proves hosted shadowed it.
        let response = app.clone().oneshot(
            Request::builder()
                .uri("/pypi/all/simple/demo/")
                .header(header::ACCEPT, JSON_TYPE)
                .body(Body::empty())
                .unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let document: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(document["files"].as_array().unwrap().len(), 1);

        let response = app.oneshot(
            Request::builder()
                .uri("/pypi/all/files/demo/demo-9.9-py3-none-any.whl")
                .body(Body::empty())
                .unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "a file the hosted member lacks is not proxied");
    }
}
