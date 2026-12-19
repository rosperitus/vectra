//! Cargo sparse registries (RFC 2789): a read-only proxy here, hosted
//! repositories in [`crate::cargo_hosted`].
//!
//! `/cargo/index/` and `/cargo/api/` address the single Cargo proxy, as they
//! always have; `/cargo/<repository>/index/` and `/cargo/<repository>/api/`
//! address any Cargo repository by name. Below that prefix:
//! - `index/config.json`: generated here; downloads (and for hosted
//!   repositories the publish API) point at Vectra.
//! - `index/<prefix>/<name>`: index files. A proxy serves them as the upstream
//!   sent them, cached.
//! - `api/v1/crates/<name>/<version>/download`: `.crate` files. A proxy caches
//!   them only when their SHA-256 matches the `cksum` in the index.
//! - `api/v1/crates/new`, `.../yank`, `.../unyank`: hosted repositories only.

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, Response, StatusCode},
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    cache::{CacheConfig, CachePolicy},
    data_plane::{
        blob_response, document_response, fetch_to_blob, find_named, find_single_proxy, load_index, read_sources,
        request_base, response, IndexCache, ProxyRules, RepositoryRecord,
    },
    net::ensure_allowed_host,
    observability::{record_cache, CacheResult},
    state::AppState,
};

const DEFAULT_INDEX: &str = "https://index.crates.io/";
const CRATES_IO_DOWNLOADS: &str = "https://static.crates.io/crates";
pub(crate) const CRATE_CONTENT_TYPE: &str = "application/gzip";

#[derive(Debug, Deserialize)]
struct CargoConfig {
    upstream: Option<UpstreamConfig>,
    #[serde(default)]
    cache: CacheConfig,
}

#[derive(Debug, Deserialize)]
struct UpstreamConfig {
    url: String,
    download_url: Option<String>,
}

#[derive(Debug)]
struct Settings {
    index: reqwest::Url,
    /// Upstream `dl` template, with or without `{crate}`-style markers;
    /// `None` reads it from the upstream `config.json`.
    download: Option<String>,
    cache: CachePolicy,
    rules: ProxyRules,
}

#[derive(FromRow)]
struct CachedCrate {
    digest: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Config,
    /// Lowercase crate name.
    Index(String),
    /// Lowercase crate name and version.
    Download(String, String),
    Publish,
    Yank { name: String, version: String, yanked: bool },
}

impl Route {
    fn writes(&self) -> bool {
        matches!(self, Self::Publish | Self::Yank { .. })
    }
}

pub async fn dispatch(State(state): State<AppState>, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let (method, headers) = (&parts.method, &parts.headers);
    let Some(path) = parts.uri.path().strip_prefix("/cargo/") else {
        return response(StatusCode::NOT_FOUND, "unknown Cargo registry route");
    };
    let (named, prefix, rest) = match path.split_once('/') {
        Some(("index" | "api", _)) => (None, "/cargo".to_owned(), path),
        Some((name, rest)) => (Some(name), format!("/cargo/{name}"), rest),
        None => return response(StatusCode::NOT_FOUND, "unknown Cargo registry route"),
    };
    let Some(route) = route(method, rest) else {
        return response(StatusCode::NOT_FOUND, "unknown Cargo registry route or method");
    };

    let lookup = match named {
        Some(name) => find_named(&state, "cargo", name).await,
        None => find_single_proxy(&state, "cargo").await,
    };
    let repository = match lookup {
        Ok(Some(repository)) => repository,
        Ok(None) if named.is_some() => return response(StatusCode::NOT_FOUND, "no Cargo repository by that name"),
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled Cargo proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve Cargo repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    if route.writes() {
        if let Err(error) = crate::auth::guard_publish(&state, headers, &repository.id).await {
            return error.into_response();
        }
    } else if let Err(error) = crate::auth::guard_repository(&state, headers, &repository.id).await {
        return error;
    }

    match repository.kind.as_str() {
        "proxy" if route.writes() => crate::cargo_hosted::cargo_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "this is a proxy repository; publish to a hosted repository",
        ),
        "proxy" => serve_proxy(&state, &repository, route, &prefix, headers, method).await,
        "hosted" => crate::cargo_hosted::handle(&state, &repository, route, &prefix, headers, method, body).await,
        "group" => {
            let sources = match read_sources(&state, &repository, "cargo").await {
                Ok(sources) if !sources.is_empty() => sources,
                Ok(_) => return response(StatusCode::NOT_FOUND, "Cargo group has no usable members"),
                Err(status) => return response(status, "repository lookup failed"),
            };
            serve_group(&state, &sources, route, &prefix, headers, method).await
        }
        _ => response(StatusCode::NOT_FOUND, "unknown Cargo repository kind"),
    }
}

async fn serve_proxy(
    state: &AppState, repository: &RepositoryRecord, route: Route, prefix: &str, headers: &HeaderMap,
    method: &Method,
) -> Response<Body> {
    let settings = match parse_settings(&repository.config, state.config.allow_private_upstreams) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, repository_id = %repository.id, "invalid Cargo repository configuration");
            return response(StatusCode::BAD_GATEWAY, "invalid Cargo repository configuration");
        }
    };
    match route {
        Route::Config => {
            // Without markers, cargo appends `/{crate}/{version}/download`.
            let mut config = json!({ "dl": format!("{}{prefix}/api/v1/crates", request_base(state, headers)) });
            if crate::auth::enabled(state) {
                config["auth-required"] = Value::Bool(true);
            }
            let bytes = config.to_string().into_bytes();
            document_response(headers, method, "application/json", bytes, settings.cache.client_max_age_seconds)
        }
        Route::Index(name) => match load_crate_index(state, repository, &settings, &name).await {
            Ok(document) => document_response(
                headers, method, "text/plain; charset=utf-8", document.into_bytes(),
                settings.cache.client_max_age_seconds,
            ),
            Err(status) => response(status, "Cargo index upstream request failed"),
        },
        Route::Download(name, version) => serve_crate(state, repository, &settings, &name, &version, method).await,
        Route::Publish | Route::Yank { .. } => unreachable!("writes are refused before reaching a proxy"),
    }
}

/// Parses a path below the registry prefix. Index file paths must be exactly
/// where cargo looks for the lowercase name; other names may use any case.
fn route(method: &Method, path: &str) -> Option<Route> {
    let read = *method == Method::GET || *method == Method::HEAD;
    if path == "index/config.json" {
        return read.then_some(Route::Config);
    }
    if let Some(index_file) = path.strip_prefix("index/") {
        let name = index_file.rsplit('/').next()?;
        let canonical = valid_crate_name(name) && name == name.to_ascii_lowercase() && index_file == index_path(name);
        return (read && canonical).then(|| Route::Index(name.to_owned()));
    }
    let crate_version = |name: &str, version: &str| {
        (valid_crate_name(name) && valid_version(version)).then(|| (name.to_ascii_lowercase(), version.to_owned()))
    };
    match (method.as_str(), path.split('/').collect::<Vec<_>>().as_slice()) {
        ("PUT", ["api", "v1", "crates", "new"]) => Some(Route::Publish),
        ("GET" | "HEAD", ["api", "v1", "crates", name, version, "download"]) => {
            crate_version(name, version).map(|(name, version)| Route::Download(name, version))
        }
        ("DELETE", ["api", "v1", "crates", name, version, "yank"]) => {
            crate_version(name, version).map(|(name, version)| Route::Yank { name, version, yanked: true })
        }
        ("PUT", ["api", "v1", "crates", name, version, "unyank"]) => {
            crate_version(name, version).map(|(name, version)| Route::Yank { name, version, yanked: false })
        }
        _ => None,
    }
}

/// A read through a group. Index files union the versions of every member that
/// has the crate; a crate file is served by the first member that has it.
/// Hosted members shadow proxy members for a crate name, so a private crate
/// cannot be shadowed by a public one with the same name.
async fn serve_group(
    state: &AppState, sources: &[RepositoryRecord], route: Route, prefix: &str, headers: &HeaderMap,
    method: &Method,
) -> Response<Body> {
    if route.writes() {
        return response(StatusCode::METHOD_NOT_ALLOWED, "publish to a hosted member of the group");
    }
    match route {
        Route::Config => {
            let mut config = json!({ "dl": format!("{}{prefix}/api/v1/crates", request_base(state, headers)) });
            if crate::auth::enabled(state) {
                config["auth-required"] = Value::Bool(true);
            }
            let bytes = config.to_string().into_bytes();
            document_response(headers, method, "application/json", bytes, group_max_age(state, sources))
        }
        Route::Index(name) => match group_index(state, sources, &name).await {
            Ok(Some(index)) => document_response(
                headers, method, "text/plain; charset=utf-8", index.into_bytes(),
                group_max_age(state, sources),
            ),
            Ok(None) => response(StatusCode::NOT_FOUND, "crate not found"),
            Err(status) => response(status, "Cargo index upstream request failed"),
        },
        Route::Download(name, version) => group_download(state, sources, &name, &version, method).await,
        Route::Publish | Route::Yank { .. } => unreachable!("writes are refused before reaching a group"),
    }
}

/// Hosted output is not cached by clients; a proxy member's setting otherwise
/// applies, so the shortest one wins.
fn group_max_age(state: &AppState, sources: &[RepositoryRecord]) -> u64 {
    let mut max_age = u64::MAX;
    for source in sources {
        if source.kind == "hosted" {
            return 0;
        }
        match parse_settings(&source.config, state.config.allow_private_upstreams) {
            Ok(settings) => max_age = max_age.min(settings.cache.client_max_age_seconds),
            Err(_) => return 0,
        }
    }
    if max_age == u64::MAX { 0 } else { max_age }
}

async fn group_index(state: &AppState, sources: &[RepositoryRecord], name: &str) -> Result<Option<String>, StatusCode> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut first_error = None;
    let mut hosted_name = false;
    for source in sources.iter().filter(|source| source.kind == "hosted") {
        match crate::cargo_hosted::render_index(state, &source.id, name).await {
            Ok(Some(index)) => {
                hosted_name = true;
                push_index_entries(&mut entries, &index)?;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(%error, "failed to render hosted Cargo index");
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    }
    if !hosted_name {
        for source in sources.iter().filter(|source| source.kind == "proxy") {
            let settings = match parse_settings(&source.config, state.config.allow_private_upstreams) {
                Ok(settings) => settings,
                Err(error) => {
                    tracing::error!(%error, repository_id = %source.id, "invalid Cargo repository configuration");
                    return Err(StatusCode::BAD_GATEWAY);
                }
            };
            match load_crate_index(state, source, &settings, name).await {
                Ok(document) => push_index_entries(&mut entries, &document)?,
                Err(StatusCode::NOT_FOUND) => {}
                Err(status) => {
                    first_error.get_or_insert(status);
                }
            }
        }
    }
    if entries.is_empty() {
        return Err(first_error.unwrap_or(StatusCode::NOT_FOUND));
    }
    let mut index = entries.into_iter().map(|(_, line)| line).collect::<Vec<_>>().join("\n");
    index.push('\n');
    Ok(Some(index))
}

/// Adds the lines of one index file, keeping the first line for each `vers`.
fn push_index_entries(entries: &mut Vec<(String, String)>, document: &str) -> Result<(), StatusCode> {
    for line in document.lines().filter(|line| !line.trim().is_empty()) {
        let entry: Value = serde_json::from_str(line).map_err(|_| StatusCode::BAD_GATEWAY)?;
        let Some(vers) = entry["vers"].as_str() else { return Err(StatusCode::BAD_GATEWAY) };
        if entries.iter().any(|(existing, _)| existing == vers) {
            continue;
        }
        entries.push((vers.to_owned(), line.to_owned()));
    }
    Ok(())
}

async fn group_download(
    state: &AppState, sources: &[RepositoryRecord], name: &str, version: &str, method: &Method,
) -> Response<Body> {
    let mut hosted_name = false;
    for source in sources.iter().filter(|source| source.kind == "hosted") {
        match crate::cargo_hosted::crate_digest(state, &source.id, name, version).await {
            Ok(Some(digest)) => {
                return match state.storage.open(&digest).await {
                    Ok((metadata, file)) => blob_response(file, metadata.size, Some(CRATE_CONTENT_TYPE), method),
                    Err(error) => {
                        tracing::error!(%error, digest, "published crate could not be opened");
                        response(StatusCode::INTERNAL_SERVER_ERROR, "stored crate could not be opened")
                    }
                };
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(%error, "failed to read hosted Cargo crate");
                return response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed");
            }
        }
        match crate::cargo_hosted::has_crate(state, &source.id, name).await {
            Ok(true) => hosted_name = true,
            Ok(false) => {}
            Err(error) => {
                tracing::error!(%error, "failed to read hosted Cargo index");
                return response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed");
            }
        }
    }
    if hosted_name {
        return response(StatusCode::NOT_FOUND, "crate version not found");
    }

    let mut first_error = None;
    for source in sources.iter().filter(|source| source.kind == "proxy") {
        let settings = match parse_settings(&source.config, state.config.allow_private_upstreams) {
            Ok(settings) => settings,
            Err(error) => {
                tracing::error!(%error, repository_id = %source.id, "invalid Cargo repository configuration");
                return response(StatusCode::BAD_GATEWAY, "invalid Cargo repository configuration");
            }
        };
        let served = serve_crate(state, source, &settings, name, version, method).await;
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
        Some(status) => response(status, "crate could not be loaded from any member"),
        None => response(StatusCode::NOT_FOUND, "crate version not found"),
    }
}

async fn load_crate_index(
    state: &AppState, repo: &RepositoryRecord, settings: &Settings, name: &str,
) -> Result<String, StatusCode> {
    if settings.rules.excludes(name, cargo_canonical) {
        return Err(StatusCode::NOT_FOUND);
    }
    let url = settings.index.join(&index_path(name)).map_err(|_| StatusCode::BAD_REQUEST)?;
    let cache = IndexCache {
        format: "cargo",
        table: "cargo_index_cache",
        key_column: "name",
        repository_id: repo.id.clone(),
        key: name.to_owned(),
        auth: settings.rules.credentials(&settings.index, &url),
        url,
        accept: None,
        policy: settings.cache,
    };
    load_index(state, &cache, |body| {
        let text = std::str::from_utf8(body).ok()?;
        let entries_are_json = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .all(|line| serde_json::from_str::<Value>(line).is_ok_and(|entry| entry["vers"].is_string()));
        entries_are_json.then(|| text.to_owned())
    })
    .await
}

/// The `dl` template from the upstream's own `config.json`, cached like an
/// index file (crate names cannot contain `.`, so the key cannot collide). It
/// must be an HTTPS URL on an allowed host; credentials still go only to the
/// index origin.
async fn upstream_download_template(
    state: &AppState, repo: &RepositoryRecord, settings: &Settings,
) -> Result<String, StatusCode> {
    let url = settings.index.join("config.json").map_err(|_| StatusCode::BAD_GATEWAY)?;
    let cache = IndexCache {
        format: "cargo",
        table: "cargo_index_cache",
        key_column: "name",
        repository_id: repo.id.clone(),
        key: "config.json".to_owned(),
        auth: settings.rules.credentials(&settings.index, &url),
        url,
        accept: None,
        policy: settings.cache,
    };
    let allow_private = state.config.allow_private_upstreams;
    let config = load_index(state, &cache, move |body| {
        let config: Value = serde_json::from_slice(body).ok()?;
        let dl = config["dl"].as_str()?;
        https_url(template_origin(dl), allow_private).ok()?;
        Some(dl.to_owned())
    })
    .await?;
    Ok(config)
}

async fn serve_crate(
    state: &AppState, repo: &RepositoryRecord, settings: &Settings, name: &str, version: &str, method: &Method,
) -> Response<Body> {
    if settings.rules.excludes(name, cargo_canonical) {
        return response(StatusCode::NOT_FOUND, "crate not found");
    }
    let lock = state.cache_lock(&format!("cargo:crate:{}:{name}:{version}", repo.id));
    let _guard = lock.lock().await;
    let cached = sqlx::query_as::<_, CachedCrate>(
        "SELECT digest FROM cargo_crate_cache WHERE repository_id = $1 AND name = $2 AND version = $3",
    )
    .bind(&repo.id).bind(name).bind(version)
    .fetch_optional(&state.db).await;
    if let Ok(Some(cached)) = cached
        && let Ok((metadata, file)) = state.storage.open(&cached.digest).await
    {
        record_cache("cargo", "file", CacheResult::Hit);
        return blob_response(file, metadata.size, Some(CRATE_CONTENT_TYPE), method);
    }

    let index = match load_crate_index(state, repo, settings, name).await {
        Ok(index) => index,
        Err(status) => return response(status, "unable to load the crate index"),
    };
    let Some((published_name, checksum)) = find_version(&index, version) else {
        return response(StatusCode::NOT_FOUND, "version not found in the crate index");
    };
    let template = match &settings.download {
        Some(template) => template.clone(),
        None => match upstream_download_template(state, repo, settings).await {
            Ok(template) => template,
            Err(status) => return response(status, "the upstream config.json has no usable dl"),
        },
    };
    let Some(target) = download_url(&template, &published_name, version, &checksum) else {
        return response(StatusCode::BAD_GATEWAY, "invalid upstream download URL");
    };
    if !download_allowed(&template, &target) {
        return response(StatusCode::BAD_GATEWAY, "upstream download host is not allowed");
    }

    let blob = match fetch_to_blob(state, &target, Some(&checksum), settings.rules.credentials(&settings.index, &target)).await {
        Ok((blob, _)) => blob,
        Err(response) => return response,
    };
    if let Err(error) = sqlx::query(
        "INSERT INTO cargo_crate_cache (repository_id, name, version, digest, upstream_url) VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT(repository_id, name, version) DO UPDATE SET digest = excluded.digest, upstream_url = excluded.upstream_url",
    )
    .bind(&repo.id).bind(name).bind(version).bind(&blob.digest).bind(target.as_str())
    .execute(&state.db).await
    {
        tracing::error!(%error, "failed to persist crate cache entry");
        return response(StatusCode::INTERNAL_SERVER_ERROR, "crate cache metadata failed");
    }
    let owner = format!("{}:{name}:{version}", repo.id);
    if let Err(error) = state.storage.add_reference(&blob.digest, "cargo_crate", &owner).await {
        tracing::error!(%error, "failed to add crate blob reference");
    }
    record_cache("cargo", "file", CacheResult::Miss);
    match state.storage.open(&blob.digest).await {
        Ok((metadata, file)) => blob_response(file, metadata.size, Some(CRATE_CONTENT_TYPE), method),
        Err(_) => response(StatusCode::INTERNAL_SERVER_ERROR, "stored crate could not be opened"),
    }
}

fn parse_settings(config: &str, allow_private_upstreams: bool) -> Result<Settings, String> {
    let parsed: CargoConfig = serde_json::from_str(config).map_err(|error| error.to_string())?;
    let (raw, download) = match parsed.upstream {
        Some(upstream) => (upstream.url, upstream.download_url),
        None => (DEFAULT_INDEX.to_owned(), None),
    };
    let mut index = https_url(raw.strip_prefix("sparse+").unwrap_or(&raw), allow_private_upstreams)?;
    if !index.path().ends_with('/') {
        let path = format!("{}/", index.path());
        index.set_path(&path);
    }
    let download = match download {
        Some(download) => Some(download),
        None if index.host_str() == Some("index.crates.io") => Some(CRATES_IO_DOWNLOADS.to_owned()),
        None => None,
    };
    if let Some(download) = &download {
        https_url(template_origin(download), allow_private_upstreams)?;
    }
    Ok(Settings { index, download, cache: CachePolicy::from_config(&parsed.cache), rules: ProxyRules::from_config(config)? })
}

fn https_url(raw: &str, allow_private_upstreams: bool) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(raw).map_err(|error| error.to_string())?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err("upstream URLs must use HTTPS without embedded credentials".into());
    }
    ensure_allowed_host(url.host_str().ok_or("upstream URL must include a host")?, allow_private_upstreams)?;
    Ok(url)
}

/// The part of a `dl` template before its first marker, which fixes the
/// scheme, host and port of every download.
fn template_origin(template: &str) -> &str {
    template.split('{').next().unwrap_or(template)
}

/// Expands a `dl` template the way cargo does.
fn download_url(template: &str, name: &str, version: &str, checksum: &str) -> Option<reqwest::Url> {
    const MARKERS: [&str; 5] = ["{crate}", "{version}", "{prefix}", "{lowerprefix}", "{sha256-checksum}"];
    let expanded = if MARKERS.iter().any(|marker| template.contains(marker)) {
        let prefix = index_path(name);
        let prefix = prefix.rsplit_once('/').map_or("", |(prefix, _)| prefix);
        template
            .replace("{crate}", name)
            .replace("{version}", version)
            .replace("{prefix}", prefix)
            .replace("{lowerprefix}", &prefix.to_ascii_lowercase())
            .replace("{sha256-checksum}", checksum)
    } else {
        format!("{}/{name}/{version}/download", template.trim_end_matches('/'))
    };
    reqwest::Url::parse(&expanded).ok()
}

fn download_allowed(template: &str, target: &reqwest::Url) -> bool {
    let Ok(origin) = reqwest::Url::parse(template_origin(template)) else { return false };
    target.scheme() == "https"
        && target.username().is_empty()
        && target.password().is_none()
        && target.host_str() == origin.host_str()
        && target.port_or_known_default() == origin.port_or_known_default()
}

/// Published name and `cksum` of `version` in an index file.
fn find_version(index: &str, version: &str) -> Option<(String, String)> {
    index.lines().find_map(|line| {
        let entry: Value = serde_json::from_str(line).ok()?;
        if entry["vers"].as_str()? != version {
            return None;
        }
        let checksum = entry["cksum"].as_str().filter(|c| c.len() == 64 && c.bytes().all(|b| b.is_ascii_hexdigit()))?;
        let name = entry["name"].as_str().filter(|name| valid_crate_name(name))?;
        Some((name.to_owned(), checksum.to_owned()))
    })
}

/// Sparse index location of a lowercase crate name.
pub(crate) fn index_path(name: &str) -> String {
    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    }
}

/// crates.io naming rules: 1–64 ASCII letters, digits, `-` and `_`,
/// starting with a letter.
pub(crate) fn valid_crate_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Crate names compare case-insensitively with `-` and `_` the same, as
/// crates.io treats them.
fn cargo_canonical(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

pub(crate) fn valid_version(version: &str) -> bool {
    (1..=128).contains(&version.len())
        && version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_paths_follow_the_sparse_layout() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("cc"), "2/cc");
        assert_eq!(index_path("log"), "3/l/log");
        assert_eq!(index_path("serde"), "se/rd/serde");

        let get = Method::GET;
        assert_eq!(route(&get, "index/config.json"), Some(Route::Config));
        assert_eq!(route(&get, "index/se/rd/serde"), Some(Route::Index("serde".to_owned())));
        for path in ["index/se/rd/Serde", "index/xx/rd/serde", "index/../etc", "index/3/l/../log"] {
            assert_eq!(route(&get, path), None, "{path}");
        }
        assert_eq!(
            route(&get, "api/v1/crates/Serde/1.0.0+build/download"),
            Some(Route::Download("serde".to_owned(), "1.0.0+build".to_owned()))
        );
        assert_eq!(route(&get, "api/v1/crates/serde/1.0;rm/download"), None);

        assert_eq!(route(&Method::PUT, "api/v1/crates/new"), Some(Route::Publish));
        assert_eq!(route(&get, "api/v1/crates/new"), None, "publishing needs PUT");
        assert_eq!(
            route(&Method::DELETE, "api/v1/crates/Demo/1.0.0/yank"),
            Some(Route::Yank { name: "demo".to_owned(), version: "1.0.0".to_owned(), yanked: true })
        );
        assert_eq!(
            route(&Method::PUT, "api/v1/crates/demo/1.0.0/unyank"),
            Some(Route::Yank { name: "demo".to_owned(), version: "1.0.0".to_owned(), yanked: false })
        );
        assert_eq!(route(&Method::POST, "index/config.json"), None);
    }

    #[test]
    fn expands_download_templates_like_cargo() {
        let sum = "a".repeat(64);
        assert_eq!(
            download_url(CRATES_IO_DOWNLOADS, "Serde", "1.0.0", &sum).unwrap().as_str(),
            "https://static.crates.io/crates/Serde/1.0.0/download"
        );
        assert_eq!(
            download_url("https://dl.example/{prefix}/{lowerprefix}/{crate}-{version}.crate?h={sha256-checksum}", "Serde", "1.0.0", &sum)
                .unwrap()
                .as_str(),
            format!("https://dl.example/Se/rd/se/rd/Serde-1.0.0.crate?h={sum}")
        );
        let target = |url: &str| reqwest::Url::parse(url).unwrap();
        assert!(download_allowed(CRATES_IO_DOWNLOADS, &target("https://static.crates.io/crates/x/1/download")));
        assert!(!download_allowed(CRATES_IO_DOWNLOADS, &target("https://evil.example/crates/x/1/download")));
        assert!(!download_allowed(CRATES_IO_DOWNLOADS, &target("https://static.crates.io:8443/x")));
    }

    #[test]
    fn settings_default_to_crates_io_and_read_dl_from_other_registries() {
        let settings = parse_settings("{}", false).unwrap();
        assert_eq!(settings.index.as_str(), DEFAULT_INDEX);
        assert_eq!(settings.download.as_deref(), Some(CRATES_IO_DOWNLOADS));

        let mirror = parse_settings(
            r#"{"upstream":{"url":"sparse+https://cargo.example/index","download_url":"https://cargo.example/dl"}}"#,
            false,
        )
        .unwrap();
        assert_eq!(mirror.index.as_str(), "https://cargo.example/index/");
        let read_from_upstream = parse_settings(r#"{"upstream":{"url":"https://cargo.example/index/"}}"#, false).unwrap();
        assert!(read_from_upstream.download.is_none(), "other registries without download_url use their config.json");
        assert!(parse_settings(r#"{"upstream":{"url":"http://index.crates.io/"}}"#, false).is_err());
    }

    #[tokio::test]
    async fn downloads_follow_the_dl_of_the_upstream_config() {
        use axum::{body::Body, http::Request};
        use std::sync::atomic::Ordering;
        use tower::ServiceExt;
        let (index_port, index_connections) = crate::testing::counting_upstream(std::time::Duration::ZERO);
        let (dl_port, dl_connections) = crate::testing::counting_upstream(std::time::Duration::ZERO);
        let (_dir, state) = crate::testing::app_state(true).await;
        crate::testing::insert_repository(
            &state, "c", "other", "cargo", "proxy", &json!({"upstream": {"url": format!("https://127.0.0.1:{index_port}/index/")}}),
        ).await;
        let entry = json!({"name": "demo", "vers": "1.0.0", "deps": [], "cksum": "00".repeat(32), "features": {}, "yanked": false});
        for (key, document) in [
            ("config.json", format!("https://127.0.0.1:{dl_port}/crates/{{crate}}/{{version}}")),
            ("demo", entry.to_string()),
        ] {
            sqlx::query("INSERT INTO cargo_index_cache (repository_id, name, document_json, expires_at) VALUES ('c', $1, $2, strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
                .bind(key).bind(document).execute(&state.db).await.unwrap();
        }
        let app = crate::data_plane::router().with_state(state);
        let request = Request::builder().uri("/cargo/other/api/v1/crates/demo/1.0.0/download").body(Body::empty()).unwrap();
        assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::BAD_GATEWAY, "the dl host hangs up here");
        assert!(dl_connections.load(Ordering::SeqCst) > 0, "the download went to the dl of config.json");
        assert_eq!(index_connections.load(Ordering::SeqCst), 0, "config.json and the index came from the cache");
    }

    #[test]
    fn finds_published_versions_with_checksums() {
        let sum = "b".repeat(64);
        let index = format!(
            "{{\"name\":\"Demo\",\"vers\":\"0.1.0\",\"cksum\":\"{sum}\"}}\n{{\"name\":\"Demo\",\"vers\":\"0.2.0\",\"cksum\":\"short\"}}\n"
        );
        assert_eq!(find_version(&index, "0.1.0"), Some(("Demo".to_owned(), sum)));
        assert_eq!(find_version(&index, "0.2.0"), None, "a malformed checksum is never trusted");
        assert_eq!(find_version(&index, "9.9.9"), None);
    }

    #[test]
    fn merged_index_lines_keep_the_first_version() {
        let mut entries = Vec::new();
        push_index_entries(&mut entries, "{\"name\":\"demo\",\"vers\":\"1.0.0\"}\n").unwrap();
        push_index_entries(
            &mut entries,
            "{\"name\":\"demo\",\"vers\":\"1.0.0\",\"yanked\":true}\n{\"name\":\"demo\",\"vers\":\"2.0.0\"}\n",
        )
        .unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].1.contains("\"1.0.0\"") && !entries[0].1.contains("yanked"));
        assert!(entries[1].1.contains("\"2.0.0\""));
        assert!(push_index_entries(&mut entries, "not json\n").is_err());
    }

    #[tokio::test]
    async fn group_index_merges_hosted_members_and_serves_their_crates() {
        use axum::body::Body;
        use axum::http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;
        for (id, name) in [("h1", "internal"), ("h2", "private")] {
            crate::testing::insert_repository(&state, id, name, "cargo", "hosted", &serde_json::json!({})).await;
        }
        crate::testing::insert_repository(
            &state, "g", "all", "cargo", "group", &serde_json::json!({"members": ["h1", "h2"]}),
        ).await;
        for (id, version, bytes) in [
            ("h1", "1.0.0", b"one".as_slice()),
            ("h2", "2.0.0", b"two".as_slice()),
        ] {
            let blob = state.storage.put(bytes, None).await.unwrap();
            let entry = serde_json::json!({
                "name": "demo", "vers": version, "deps": [], "cksum": blob.digest,
                "features": {}, "yanked": false
            })
            .to_string();
            sqlx::query(
                "INSERT INTO cargo_hosted_versions (repository_id, name, version, index_entry, digest) \
                 VALUES ($1, 'demo', $2, $3, $4)",
            )
            .bind(id).bind(version).bind(entry).bind(&blob.digest)
            .execute(&state.db).await.unwrap();
        }

        let app = crate::data_plane::router().with_state(state.clone());
        let response = app.clone().oneshot(
            Request::builder().uri("/cargo/all/index/config.json").body(Body::empty()).unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let config: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(config["dl"], "http://localhost:0/cargo/all/api/v1/crates");

        let response = app.clone().oneshot(
            Request::builder().uri("/cargo/all/index/de/mo/demo").body(Body::empty()).unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let index = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(index.lines().count(), 2, "{index}");
        assert!(index.contains("\"1.0.0\"") && index.contains("\"2.0.0\""), "{index}");

        let response = app.oneshot(
            Request::builder().uri("/cargo/all/api/v1/crates/demo/2.0.0/download").body(Body::empty()).unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"two");
    }
}
