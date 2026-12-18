//! Read-only Go module proxy (the `GOPROXY` protocol).
//!
//! Paths below `/go/` are forwarded to the upstream proxy in their escaped
//! form (`!` before a lowercase letter stands for the uppercase one):
//! - `<module>/@v/list`, `<module>/@latest` and `.info` for a non-canonical
//!   query such as a branch change over time: cached with a TTL.
//! - `.info`, `.mod` and `.zip` of a canonical version never change: cached as
//!   blobs forever.
//!
//! Integrity is the go command's job (`go.sum` and the checksum database), so
//! nothing is verified here. `sumdb/...` paths answer `404`, which makes the
//! go command contact the checksum database directly.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, Response, StatusCode, Uri},
};
use serde::Deserialize;
use serde_json::Value;
use sqlx::FromRow;

use crate::{
    cache::{CacheConfig, CachePolicy},
    data_plane::{
        blob_response, document_response, fetch_to_blob, find_single_proxy, load_index, response, IndexCache,
        RepositoryRecord,
    },
    net::ensure_allowed_host,
    observability::{record_cache, CacheResult},
    state::AppState,
};

const DEFAULT_UPSTREAM: &str = "https://proxy.golang.org/";
const JSON: &str = "application/json";
const TEXT: &str = "text/plain; charset=utf-8";

#[derive(Debug, Deserialize)]
struct GoConfig {
    upstream: Option<UpstreamConfig>,
    #[serde(default)]
    cache: CacheConfig,
}

#[derive(Debug, Deserialize)]
struct UpstreamConfig {
    url: String,
}

#[derive(Debug)]
struct Settings {
    upstream: reqwest::Url,
    cache: CachePolicy,
}

#[derive(FromRow)]
struct CachedFile {
    digest: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    /// Mutable answer, cached with a TTL.
    Index { path: String, content_type: &'static str },
    /// Immutable file of a canonical version, cached as a blob.
    File { path: String, content_type: &'static str },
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
    let Some(route) = uri.path().strip_prefix("/go/").and_then(route) else {
        return response(StatusCode::NOT_FOUND, "not found");
    };

    let repository = match find_single_proxy(&state, "go").await {
        Ok(Some(repository)) => repository,
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled Go proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve Go proxy repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    if let Err(error) = crate::auth::guard_repository(&state, &headers, &repository.id).await {
        return error;
    }
    let settings = match parse_settings(&repository.config, state.config.allow_private_upstreams) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, repository_id = %repository.id, "invalid Go repository configuration");
            return response(StatusCode::BAD_GATEWAY, "invalid Go repository configuration");
        }
    };

    match route {
        Route::Index { path, content_type } => {
            let Ok(url) = settings.upstream.join(&path) else {
                return response(StatusCode::BAD_REQUEST, "invalid module path");
            };
            let cache = IndexCache {
                format: "go",
                table: "go_index_cache",
                key_column: "path",
                repository_id: repository.id.clone(),
                key: path.clone(),
                url,
                accept: None,
                policy: settings.cache,
            };
            let accept_body = move |body: &[u8]| {
                let text = std::str::from_utf8(body).ok()?;
                // `.info` and `@latest` must be JSON naming a version; `list` is text.
                let json_ok = content_type != JSON
                    || serde_json::from_str::<Value>(text).is_ok_and(|info| info["Version"].is_string());
                json_ok.then(|| text.to_owned())
            };
            match load_index(&state, &cache, accept_body).await {
                Ok(document) => document_response(
                    &headers, &method, content_type, document.into_bytes(), settings.cache.client_max_age_seconds,
                ),
                Err(status) => response(status, "Go upstream request failed"),
            }
        }
        Route::File { path, content_type } => {
            serve_file(&state, &repository, &settings, &path, content_type, &method).await
        }
    }
}

async fn serve_file(
    state: &AppState, repo: &RepositoryRecord, settings: &Settings, path: &str, content_type: &'static str,
    method: &Method,
) -> Response<Body> {
    let lock = state.cache_lock(&format!("go:file:{}:{path}", repo.id));
    let _guard = lock.lock().await;
    let cached = sqlx::query_as::<_, CachedFile>("SELECT digest FROM go_file_cache WHERE repository_id = $1 AND path = $2")
        .bind(&repo.id).bind(path)
        .fetch_optional(&state.db).await;
    if let Ok(Some(cached)) = cached
        && let Ok((metadata, file)) = state.storage.open(&cached.digest).await
    {
        record_cache("go", "file", CacheResult::Hit);
        return blob_response(file, metadata.size, Some(content_type), method);
    }

    let Ok(target) = settings.upstream.join(path) else {
        return response(StatusCode::BAD_REQUEST, "invalid module path");
    };
    let blob = match fetch_to_blob(state, &target, None).await {
        Ok((blob, _)) => blob,
        Err(response) => return response,
    };
    if let Err(error) = sqlx::query(
        "INSERT INTO go_file_cache (repository_id, path, digest, upstream_url) VALUES ($1, $2, $3, $4) \
         ON CONFLICT(repository_id, path) DO UPDATE SET digest = excluded.digest, upstream_url = excluded.upstream_url",
    )
    .bind(&repo.id).bind(path).bind(&blob.digest).bind(target.as_str())
    .execute(&state.db).await
    {
        tracing::error!(%error, "failed to persist Go file cache entry");
        return response(StatusCode::INTERNAL_SERVER_ERROR, "file cache metadata failed");
    }
    if let Err(error) = state.storage.add_reference(&blob.digest, "go_file", &format!("{}:{path}", repo.id)).await {
        tracing::error!(%error, "failed to add Go file blob reference");
    }
    record_cache("go", "file", CacheResult::Miss);
    match state.storage.open(&blob.digest).await {
        Ok((metadata, file)) => blob_response(file, metadata.size, Some(content_type), method),
        Err(_) => response(StatusCode::INTERNAL_SERVER_ERROR, "stored file could not be opened"),
    }
}

/// Classifies a request path below `/go/`. The go command percent-encodes the
/// `!` of case escapes (`%21burnt%21sushi`), so the path is decoded first and
/// every check runs on the decoded form.
fn route(raw: &str) -> Option<Route> {
    let decoded = crate::ui::decode_uri_component(raw);
    let path = decoded.as_str();
    if let Some(module) = path.strip_suffix("/@latest") {
        return valid_module_path(module).then(|| Route::Index { path: path.to_owned(), content_type: JSON });
    }
    let (module, rest) = path.split_once("/@v/")?;
    if !valid_module_path(module) {
        return None;
    }
    if rest == "list" {
        return Some(Route::Index { path: path.to_owned(), content_type: TEXT });
    }
    let (version, extension) = rest.rsplit_once('.')?;
    let canonical = valid_escaped_version(version) && unescape(version).is_some_and(|v| canonical_version(&v));
    let path = path.to_owned();
    match extension {
        "info" if canonical => Some(Route::File { path, content_type: JSON }),
        // A branch or other query resolves differently over time.
        "info" if valid_escaped_version(version) => Some(Route::Index { path, content_type: JSON }),
        "mod" if canonical => Some(Route::File { path, content_type: TEXT }),
        "zip" if canonical => Some(Route::File { path, content_type: "application/zip" }),
        _ => None,
    }
}

fn parse_settings(config: &str, allow_private_upstreams: bool) -> Result<Settings, String> {
    let parsed: GoConfig = serde_json::from_str(config).map_err(|error| error.to_string())?;
    let raw = parsed.upstream.map_or_else(|| DEFAULT_UPSTREAM.to_owned(), |upstream| upstream.url);
    let mut upstream = reqwest::Url::parse(&raw).map_err(|error| error.to_string())?;
    if upstream.scheme() != "https" || !upstream.username().is_empty() || upstream.password().is_some() {
        return Err("upstream must be an HTTPS URL without embedded credentials".into());
    }
    ensure_allowed_host(upstream.host_str().ok_or("upstream must include a host")?, allow_private_upstreams)?;
    if !upstream.path().ends_with('/') {
        let path = format!("{}/", upstream.path());
        upstream.set_path(&path);
    }
    Ok(Settings { upstream, cache: CachePolicy::from_config(&parsed.cache) })
}

/// An escaped module path: lowercase letters only (uppercase is `!x`), and no
/// empty, dot-leading or traversal segments, so joining it onto the upstream
/// URL can neither leave the upstream path nor change its host.
fn valid_module_path(path: &str) -> bool {
    (1..=500).contains(&path.len())
        && path.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_' | b'~' | b'/' | b'!'))
        && path.split('/').all(|segment| !segment.is_empty() && !segment.starts_with('.'))
        && unescape(path).is_some()
}

fn valid_escaped_version(version: &str) -> bool {
    (1..=128).contains(&version.len())
        && version.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+' | b'!' | b'_' | b'~'))
        && !version.starts_with('.')
}

/// Reverses the go command's case escaping; `None` for a malformed escape.
fn unescape(escaped: &str) -> Option<String> {
    let mut out = String::with_capacity(escaped.len());
    let mut bytes = escaped.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'!' {
            let next = bytes.next().filter(u8::is_ascii_lowercase)?;
            out.push(next.to_ascii_uppercase() as char);
        } else {
            out.push(byte as char);
        }
    }
    Some(out)
}

/// Canonical semantic version as the go command writes it: `vX.Y.Z`, an
/// optional pre-release (pseudo-versions included) and `+incompatible`.
fn canonical_version(version: &str) -> bool {
    let Some(rest) = version.strip_prefix('v') else { return false };
    let rest = rest.strip_suffix("+incompatible").unwrap_or(rest);
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (rest, None),
    };
    let number = |n: &&str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && (n.len() == 1 || !n.starts_with('0'));
    let identifier = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3 && parts.iter().all(number) && pre.is_none_or(|pre| pre.split('.').all(identifier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_mutable_and_immutable_routes() {
        let index = |path: &str, content_type| Some(Route::Index { path: path.to_owned(), content_type });
        let file = |path: &str, content_type| Some(Route::File { path: path.to_owned(), content_type });
        assert_eq!(route("golang.org/x/text/@v/list"), index("golang.org/x/text/@v/list", TEXT));
        assert_eq!(route("golang.org/x/text/@latest"), index("golang.org/x/text/@latest", JSON));
        assert_eq!(route("golang.org/x/text/@v/master.info"), index("golang.org/x/text/@v/master.info", JSON));
        assert_eq!(route("golang.org/x/text/@v/v0.3.0.info"), file("golang.org/x/text/@v/v0.3.0.info", JSON));
        assert_eq!(
            route("github.com/!burnt!sushi/toml/@v/v1.3.2.mod"),
            file("github.com/!burnt!sushi/toml/@v/v1.3.2.mod", TEXT)
        );
        assert_eq!(
            route("github.com/%21burnt%21sushi/toml/@v/v1.4.0.info"),
            file("github.com/!burnt!sushi/toml/@v/v1.4.0.info", JSON),
            "the go command percent-encodes `!`"
        );
        assert_eq!(
            route("example.com/m/@v/v0.0.0-20191109021931-daa7c04131f5.zip"),
            file("example.com/m/@v/v0.0.0-20191109021931-daa7c04131f5.zip", "application/zip")
        );
        for path in [
            "golang.org/x/text/@v/master.zip",
            "GitHub.com/x/@v/list",
            "github.com/!/x/@v/list",
            "a//b/@v/list",
            "a/../b/@v/list",
            "a%2F..%2Fb/@v/list",
            "a/%2e%2e/b/@v/list",
            "sumdb/sum.golang.org/supported",
            "golang.org/x/text/@v/v1.0.0.exe",
        ] {
            assert_eq!(route(path), None, "{path}");
        }
    }

    #[test]
    fn recognizes_canonical_versions() {
        for version in ["v1.2.3", "v0.0.0-20191109021931-daa7c04131f5", "v2.0.0+incompatible", "v1.0.0-RC.1"] {
            assert!(canonical_version(version), "{version}");
        }
        for version in ["1.2.3", "v1.2", "v01.2.3", "v1.2.3+build", "master", "v1.2.3-"] {
            assert!(!canonical_version(version), "{version}");
        }
        assert_eq!(unescape("v1.0.0-!r!c.1").as_deref(), Some("v1.0.0-RC.1"));
        assert_eq!(unescape("bad!"), None);
    }

    #[test]
    fn settings_default_to_proxy_golang_org() {
        let settings = parse_settings("{}", false).unwrap();
        assert_eq!(settings.upstream.as_str(), DEFAULT_UPSTREAM);
        let join = settings.upstream.join("github.com/!burnt!sushi/toml/@v/list").unwrap();
        assert_eq!(join.as_str(), "https://proxy.golang.org/github.com/!burnt!sushi/toml/@v/list");
        let mirror = parse_settings(r#"{"upstream":{"url":"https://goproxy.example/sub"}}"#, false).unwrap();
        assert_eq!(mirror.upstream.join("a.b/c/@v/list").unwrap().as_str(), "https://goproxy.example/sub/a.b/c/@v/list");
        assert!(parse_settings(r#"{"upstream":{"url":"http://proxy.golang.org/"}}"#, false).is_err());
    }
}
