//! Read-only Cargo sparse registry proxy (RFC 2789).
//!
//! Routes, relative to `sparse+<origin>/cargo/index/`:
//! - `config.json`: generated here; downloads point at Vectra.
//! - `<prefix>/<name>`: index files, cached and served as the upstream sent them.
//! - `/cargo/api/v1/crates/<name>/<version>/download`: `.crate` files, cached
//!   only when their SHA-256 matches the `cksum` in the index.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, Response, StatusCode, Uri},
};
use futures_util::TryStreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::FromRow;
use std::io;
use tokio_util::io::StreamReader;

use crate::{
    cache::{CacheConfig, CachePolicy},
    data_plane::{
        blob_response, document_response, find_single_proxy, load_index, request_base, response, IndexCache,
        ProxyRepository,
    },
    net::ensure_allowed_host,
    observability::{record_cache, CacheResult},
    state::AppState,
    storage::StorageError,
    upstream::UpstreamError,
};

const DEFAULT_INDEX: &str = "https://index.crates.io/";
const CRATES_IO_DOWNLOADS: &str = "https://static.crates.io/crates";
const CRATE_CONTENT_TYPE: &str = "application/gzip";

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
    /// Upstream `dl` template, with or without `{crate}`-style markers.
    download: String,
    cache: CachePolicy,
}

#[derive(FromRow)]
struct CachedCrate {
    digest: String,
}

enum Route {
    Config,
    Index(String),
    Download(String, String),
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
    let Some(route) = route(uri.path()) else {
        return response(StatusCode::NOT_FOUND, "unknown Cargo registry route");
    };

    let repository = match find_single_proxy(&state, "cargo").await {
        Ok(Some(repository)) => repository,
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled Cargo proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve Cargo proxy repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    if let Err(error) = crate::auth::guard_repository(&state, &headers, &repository.id).await {
        return error;
    }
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
            let mut config = json!({ "dl": format!("{}/cargo/api/v1/crates", request_base(&state, &headers)) });
            if crate::auth::enabled(&state) {
                config["auth-required"] = Value::Bool(true);
            }
            let bytes = config.to_string().into_bytes();
            document_response(&headers, &method, "application/json", bytes, settings.cache.client_max_age_seconds)
        }
        Route::Index(name) => match load_crate_index(&state, &repository, &settings, &name).await {
            Ok(document) => document_response(
                &headers, &method, "text/plain; charset=utf-8", document.into_bytes(),
                settings.cache.client_max_age_seconds,
            ),
            Err(status) => response(status, "Cargo index upstream request failed"),
        },
        Route::Download(name, version) => {
            serve_crate(&state, &repository, &settings, &name, &version, &method).await
        }
    }
}

/// Parses a registry path. Index file paths must be exactly where cargo looks
/// for the lowercase name; download names may use any case.
fn route(path: &str) -> Option<Route> {
    let path = path.strip_prefix("/cargo/")?;
    if path == "index/config.json" {
        return Some(Route::Config);
    }
    if let Some(index_file) = path.strip_prefix("index/") {
        let name = index_file.rsplit('/').next()?;
        let canonical = valid_crate_name(name) && name == name.to_ascii_lowercase() && index_file == index_path(name);
        return canonical.then(|| Route::Index(name.to_owned()));
    }
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["api", "v1", "crates", name, version, "download"] if valid_crate_name(name) && valid_version(version) => {
            Some(Route::Download(name.to_ascii_lowercase(), (*version).to_owned()))
        }
        _ => None,
    }
}

async fn load_crate_index(
    state: &AppState, repo: &ProxyRepository, settings: &Settings, name: &str,
) -> Result<String, StatusCode> {
    let url = settings.index.join(&index_path(name)).map_err(|_| StatusCode::BAD_REQUEST)?;
    let cache = IndexCache {
        format: "cargo",
        table: "cargo_index_cache",
        key_column: "name",
        repository_id: &repo.id,
        key: name,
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

async fn serve_crate(
    state: &AppState, repo: &ProxyRepository, settings: &Settings, name: &str, version: &str, method: &Method,
) -> Response<Body> {
    let lock = state.cache_lock(&format!("cargo:crate:{}:{name}:{version}", repo.id));
    let _guard = lock.lock().await;
    let cached = sqlx::query_as::<_, CachedCrate>(
        "SELECT digest FROM cargo_crate_cache WHERE repository_id = ? AND name = ? AND version = ?",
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
    let Some(target) = download_url(&settings.download, &published_name, version, &checksum) else {
        return response(StatusCode::BAD_GATEWAY, "invalid upstream download URL");
    };
    if !download_allowed(&settings.download, &target) {
        return response(StatusCode::BAD_GATEWAY, "upstream download host is not allowed");
    }

    let upstream = match state.upstream.execute(&target, || state.http.get(target.clone())).await {
        Ok(upstream) => upstream,
        Err(UpstreamError::CircuitOpen) => {
            return response(StatusCode::SERVICE_UNAVAILABLE, "crate upstream temporarily unavailable");
        }
        Err(error) => {
            tracing::warn!(%error, name, version, "Cargo crate upstream request failed");
            return response(StatusCode::BAD_GATEWAY, "crate upstream unavailable");
        }
    };
    if !upstream.status().is_success() {
        return response(StatusCode::BAD_GATEWAY, "crate upstream returned an error");
    }
    let reader = StreamReader::new(upstream.bytes_stream().map_err(io::Error::other));
    let blob = match state.storage.put(reader, Some(CRATE_CONTENT_TYPE)).await {
        Ok(blob) => blob,
        Err(StorageError::Io(_)) => return response(StatusCode::BAD_GATEWAY, "crate stream failed"),
        Err(error) => {
            tracing::error!(%error, "failed to store crate");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "crate storage failed");
        }
    };
    // The stored blob stays unreferenced on a mismatch, so GC reclaims it.
    if !checksum.eq_ignore_ascii_case(&blob.digest) {
        tracing::error!(name, version, expected = %checksum, actual = %blob.digest, "crate checksum mismatch");
        return response(StatusCode::BAD_GATEWAY, "upstream crate does not match the index checksum");
    }
    if let Err(error) = sqlx::query(
        "INSERT INTO cargo_crate_cache (repository_id, name, version, digest, upstream_url) VALUES (?, ?, ?, ?, ?) \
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
    // ponytail: the upstream `config.json` is not read; registries other than crates.io must set download_url.
    let download = match download {
        Some(download) => download,
        None if index.host_str() == Some("index.crates.io") => CRATES_IO_DOWNLOADS.to_owned(),
        None => return Err("upstream.download_url is required for registries other than crates.io".into()),
    };
    https_url(template_origin(&download), allow_private_upstreams)?;
    Ok(Settings { index, download, cache: CachePolicy::from_config(&parsed.cache) })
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
fn index_path(name: &str) -> String {
    match name.len() {
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", &name[..1]),
        _ => format!("{}/{}/{name}", &name[..2], &name[2..4]),
    }
}

/// crates.io naming rules: 1–64 ASCII letters, digits, `-` and `_`,
/// starting with a letter.
fn valid_crate_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn valid_version(version: &str) -> bool {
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

        assert!(matches!(route("/cargo/index/config.json"), Some(Route::Config)));
        assert!(matches!(route("/cargo/index/se/rd/serde"), Some(Route::Index(name)) if name == "serde"));
        for path in ["/cargo/index/se/rd/Serde", "/cargo/index/xx/rd/serde", "/cargo/index/../etc", "/cargo/index/3/l/../log"] {
            assert!(route(path).is_none(), "{path}");
        }
        assert!(matches!(
            route("/cargo/api/v1/crates/Serde/1.0.0+build/download"),
            Some(Route::Download(name, version)) if name == "serde" && version == "1.0.0+build"
        ));
        assert!(route("/cargo/api/v1/crates/serde/1.0;rm/download").is_none());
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
    fn settings_default_to_crates_io_and_require_a_download_url_elsewhere() {
        let settings = parse_settings("{}", false).unwrap();
        assert_eq!(settings.index.as_str(), DEFAULT_INDEX);
        assert_eq!(settings.download, CRATES_IO_DOWNLOADS);

        let mirror = parse_settings(
            r#"{"upstream":{"url":"sparse+https://cargo.example/index","download_url":"https://cargo.example/dl"}}"#,
            false,
        )
        .unwrap();
        assert_eq!(mirror.index.as_str(), "https://cargo.example/index/");
        assert!(parse_settings(r#"{"upstream":{"url":"https://cargo.example/index/"}}"#, false).is_err());
        assert!(parse_settings(r#"{"upstream":{"url":"http://index.crates.io/"}}"#, false).is_err());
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
}
