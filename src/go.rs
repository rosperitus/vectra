//! Go module proxy protocol (`GOPROXY`): proxy, hosted and group
//! repositories.
//!
//! `/go/<path>` addresses the single Go proxy, as it always has;
//! `/go/<repository>/<path>` addresses any Go repository by name (a name wins
//! over a module path that starts with the same segment). Below that prefix,
//! module paths are in their escaped form (`!` before a lowercase letter
//! stands for the uppercase one):
//! - `<module>/@v/list`, `<module>/@latest` and `.info` for a non-canonical
//!   query such as a branch change over time: a proxy caches them with a TTL.
//! - `.info`, `.mod` and `.zip` of a canonical version never change: cached as
//!   blobs forever.
//! - `PUT <module>/@v/<version>.zip` uploads a version to a hosted repository
//!   ([`crate::go_hosted`]).
//! - `sumdb/sum.golang.org/...`: the checksum database, fetched from
//!   `https://sum.golang.org/` by a proxy (`latest` with a TTL, lookups and
//!   tiles forever; `supported` is answered here), so `GOSUMDB` verification needs no
//!   direct internet access from clients. The data is signed, and the go
//!   command checks it. Other checksum databases answer `404`, and the go
//!   command contacts them itself.

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, Response, StatusCode},
};
use serde::Deserialize;
use serde_json::Value;
use sqlx::FromRow;

use crate::{
    cache::{CacheConfig, CachePolicy},
    data_plane::{
        blob_response, document_response, fetch_to_blob, find_named, find_single_proxy, load_index, read_sources,
        response, IndexCache, ProxyRules, RepositoryRecord,
    },
    net::ensure_allowed_host,
    observability::{record_cache, CacheResult},
    state::AppState,
};

const DEFAULT_UPSTREAM: &str = "https://proxy.golang.org/";
/// proxy.golang.org does not serve `/sumdb/`, so the checksum database is
/// fetched from its own host. Only this one: the name comes from the request.
const SUMDB_NAME: &str = "sum.golang.org";
const SUMDB_URL: &str = "https://sum.golang.org/";
pub(crate) const JSON: &str = "application/json";
pub(crate) const TEXT: &str = "text/plain; charset=utf-8";
pub(crate) const ZIP: &str = "application/zip";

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
    rules: ProxyRules,
}

#[derive(FromRow)]
struct CachedFile {
    digest: String,
}

/// A file of a canonical module version.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Ext {
    Info,
    Mod,
    Zip,
}

/// A request below the repository prefix. Module paths and versions are kept
/// escaped, as the go command sends them.
#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) enum Route {
    List(String),
    Latest(String),
    /// `.info` of a non-canonical version such as a branch.
    Query(String, String),
    File(String, String, Ext),
    Upload(String, String),
    /// Path below `sumdb/`, and whether its answer changes over time.
    Sumdb(String, bool),
}

impl Route {
    fn writes(&self) -> bool {
        matches!(self, Self::Upload(..))
    }

    /// The path below the upstream proxy, also the proxy cache key.
    fn path(&self) -> String {
        match self {
            Self::List(module) => format!("{module}/@v/list"),
            Self::Latest(module) => format!("{module}/@latest"),
            Self::Query(module, version) => format!("{module}/@v/{version}.info"),
            Self::File(module, version, Ext::Info) => format!("{module}/@v/{version}.info"),
            Self::File(module, version, Ext::Mod) => format!("{module}/@v/{version}.mod"),
            Self::File(module, version, Ext::Zip) | Self::Upload(module, version) => format!("{module}/@v/{version}.zip"),
            Self::Sumdb(path, _) => format!("sumdb/{path}"),
        }
    }

    fn content_type(&self) -> &'static str {
        match self {
            Self::Latest(_) | Self::Query(..) | Self::File(_, _, Ext::Info) => JSON,
            Self::File(_, _, Ext::Zip) | Self::Upload(..) => ZIP,
            Self::Sumdb(path, _) if path.contains("/tile/") => "application/octet-stream",
            _ => TEXT,
        }
    }

    /// The module a request is about; `None` for the checksum database.
    fn module(&self) -> Option<&str> {
        match self {
            Self::List(module) | Self::Latest(module) | Self::Query(module, _) | Self::File(module, ..) | Self::Upload(module, _) => Some(module),
            Self::Sumdb(..) => None,
        }
    }
}

pub async fn dispatch(State(state): State<AppState>, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let (method, headers) = (&parts.method, &parts.headers);
    let Some(path) = parts.uri.path().strip_prefix("/go/") else {
        return response(StatusCode::NOT_FOUND, "not found");
    };
    let resolved = match path.split_once('/') {
        Some((first, rest)) if first != "sumdb" => match find_named(&state, "go", first).await {
            Ok(Some(repository)) => Ok(Some((repository, rest))),
            Ok(None) => find_single_proxy(&state, "go").await.map(|found| found.map(|repository| (repository, path))),
            Err(error) => Err(error),
        },
        _ => find_single_proxy(&state, "go").await.map(|found| found.map(|repository| (repository, path))),
    };
    let (repository, rest) = match resolved {
        Ok(Some(found)) => found,
        Ok(None) => return response(StatusCode::SERVICE_UNAVAILABLE, "no enabled Go proxy repository configured"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve Go repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    let Some(route) = route(method, rest) else {
        return response(StatusCode::NOT_FOUND, "not found");
    };
    if route.writes() {
        if let Err(error) = crate::auth::guard_publish(&state, headers, &repository.id).await {
            return error.into_response();
        }
    } else if let Err(error) = crate::auth::guard_repository(&state, headers, &repository.id).await {
        return error;
    }

    match repository.kind.as_str() {
        _ if route.writes() && repository.kind != "hosted" => {
            response(StatusCode::METHOD_NOT_ALLOWED, "upload to a hosted Go repository")
        }
        "proxy" => serve_proxy(&state, &repository, &route, headers, method).await,
        "hosted" => crate::go_hosted::handle(&state, &repository, route, headers, method, body).await,
        "group" => match read_sources(&state, &repository, "go").await {
            Ok(sources) if !sources.is_empty() => serve_group(&state, &sources, &route, headers, method).await,
            Ok(_) => response(StatusCode::NOT_FOUND, "Go group has no usable members"),
            Err(status) => response(status, "repository lookup failed"),
        },
        _ => response(StatusCode::NOT_FOUND, "unknown Go repository kind"),
    }
}

async fn serve_proxy(
    state: &AppState, repository: &RepositoryRecord, route: &Route, headers: &HeaderMap, method: &Method,
) -> Response<Body> {
    let settings = match parse_settings(&repository.config, state.config.allow_private_upstreams) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, repository_id = %repository.id, "invalid Go repository configuration");
            return response(StatusCode::BAD_GATEWAY, "invalid Go repository configuration");
        }
    };
    // A checksum lookup names the module too; tiles do not.
    let module = route.module().or_else(|| match route {
        Route::Sumdb(path, _) => path.split_once("/lookup/").and_then(|(_, rest)| rest.rsplit_once('@')).map(|(module, _)| module),
        _ => None,
    });
    if let Some(module) = module.and_then(unescape)
        && settings.rules.excludes(&module, |name| name.to_ascii_lowercase())
    {
        return response(StatusCode::NOT_FOUND, "not found");
    }
    let (path, content_type) = (route.path(), route.content_type());
    if path.ends_with("/supported") {
        // A question to the proxy, not the checksum database: yes.
        return document_response(headers, method, TEXT, Vec::new(), 0);
    }
    let url = match route {
        Route::Sumdb(path, _) => reqwest::Url::parse(SUMDB_URL).and_then(|url| url.join(&path[SUMDB_NAME.len() + 1..])),
        _ => settings.upstream.join(&path),
    };
    let Ok(url) = url else {
        return response(StatusCode::BAD_REQUEST, "invalid module path");
    };
    let mutable = matches!(route, Route::List(_) | Route::Latest(_) | Route::Query(..) | Route::Sumdb(_, true));
    // The checksum database is on its own host: no credentials go there.
    let auth = settings.rules.credentials(&settings.upstream, &url);
    if !mutable {
        return serve_file(state, repository, url, auth, &path, content_type, method).await;
    }
    let cache = IndexCache {
        format: "go",
        table: "go_index_cache",
        key_column: "path",
        repository_id: repository.id.clone(),
        key: path.clone(),
        url,
        accept: None,
        policy: settings.cache,
        auth,
    };
    let accept_body = move |body: &[u8]| {
        let text = std::str::from_utf8(body).ok()?;
        // `.info` and `@latest` must be JSON naming a version; the rest is text.
        let json_ok = content_type != JSON
            || serde_json::from_str::<Value>(text).is_ok_and(|info| info["Version"].is_string());
        json_ok.then(|| text.to_owned())
    };
    match load_index(state, &cache, accept_body).await {
        Ok(document) => document_response(
            headers, method, content_type, document.into_bytes(), settings.cache.client_max_age_seconds,
        ),
        Err(status) => response(status, "Go upstream request failed"),
    }
}

/// A read through a group. Hosted members come first and shadow proxy members
/// for a module they have, so a private module cannot be replaced by a public
/// one of the same path. `@v/list` merges the members that have the module;
/// anything else comes from the first member that has it. The checksum
/// database goes to the first proxy member.
async fn serve_group(
    state: &AppState, sources: &[RepositoryRecord], route: &Route, headers: &HeaderMap, method: &Method,
) -> Response<Body> {
    let mut members: Vec<&RepositoryRecord> = Vec::new();
    if let Some(module) = route.module() {
        for source in sources.iter().filter(|source| source.kind == "hosted") {
            match crate::go_hosted::has_module(state, &source.id, module).await {
                Ok(true) => members.push(source),
                Ok(false) => {}
                Err(error) => {
                    tracing::error!(%error, "failed to read hosted Go module");
                    return response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed");
                }
            }
        }
    }
    if members.is_empty() {
        members = sources.iter().filter(|source| source.kind == "proxy").collect();
    }

    if let Route::List(_) = route {
        let mut versions: Vec<String> = Vec::new();
        let mut first_error = None;
        for member in &members {
            let served = serve_member(state, member, route, headers, method).await;
            match served.status() {
                StatusCode::OK => {
                    let Ok(body) = axum::body::to_bytes(served.into_body(), 16 * 1024 * 1024).await else {
                        return response(StatusCode::BAD_GATEWAY, "version list too large");
                    };
                    for version in String::from_utf8_lossy(&body).lines().map(str::trim).filter(|v| !v.is_empty()) {
                        if !versions.iter().any(|known| known == version) {
                            versions.push(version.to_owned());
                        }
                    }
                }
                StatusCode::NOT_FOUND | StatusCode::GONE => {}
                status => {
                    first_error.get_or_insert(status);
                }
            }
        }
        if versions.is_empty() && let Some(status) = first_error {
            return response(status, "Go upstream request failed");
        }
        let mut list = versions.join("\n");
        if !list.is_empty() {
            list.push('\n');
        }
        return document_response(headers, method, TEXT, list.into_bytes(), 0);
    }

    let mut first_error = None;
    for member in &members {
        if matches!(route, Route::Sumdb(..)) && member.kind != "proxy" {
            continue;
        }
        let served = serve_member(state, member, route, headers, method).await;
        match served.status() {
            StatusCode::NOT_FOUND | StatusCode::GONE => {}
            // A redirect is a stored object signed for the client (`VECTRA_S3_REDIRECT_SECONDS`).
            status if status.is_success() || status.is_redirection() => return served,
            status => {
                first_error.get_or_insert(status);
            }
        }
    }
    match first_error {
        Some(status) => response(status, "Go module could not be loaded from any member"),
        None => response(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn serve_member(
    state: &AppState, member: &RepositoryRecord, route: &Route, headers: &HeaderMap, method: &Method,
) -> Response<Body> {
    if member.kind == "hosted" {
        crate::go_hosted::handle(state, member, route.clone(), headers, method, Body::empty()).await
    } else {
        serve_proxy(state, member, route, headers, method).await
    }
}

async fn serve_file(
    state: &AppState, repo: &RepositoryRecord, target: reqwest::Url, auth: Option<axum::http::HeaderValue>, path: &str,
    content_type: &'static str, method: &Method,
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

    let blob = match fetch_to_blob(state, &target, None, auth).await {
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

/// Classifies a request path below the repository prefix. The go command
/// percent-encodes the `!` of case escapes (`%21burnt%21sushi`), so the path is
/// decoded first and every check runs on the decoded form.
fn route(method: &Method, raw: &str) -> Option<Route> {
    let read = *method == Method::GET || *method == Method::HEAD;
    let decoded = crate::ui::decode_uri_component(raw);
    let path = decoded.as_str();
    if let Some(rest) = path.strip_prefix("sumdb/") {
        return read.then(|| sumdb_route(rest)).flatten();
    }
    if let Some(module) = path.strip_suffix("/@latest") {
        return (read && valid_module_path(module)).then(|| Route::Latest(module.to_owned()));
    }
    let (module, rest) = path.split_once("/@v/")?;
    if !valid_module_path(module) {
        return None;
    }
    let module = module.to_owned();
    if rest == "list" {
        return read.then_some(Route::List(module));
    }
    let (version, extension) = rest.rsplit_once('.')?;
    if !valid_escaped_version(version) {
        return None;
    }
    let canonical = unescape(version).is_some_and(|v| canonical_version(&v));
    let version = version.to_owned();
    match (extension, canonical, read) {
        ("info", true, true) => Some(Route::File(module, version, Ext::Info)),
        // A branch or other query resolves differently over time.
        ("info", false, true) => Some(Route::Query(module, version)),
        ("mod", true, true) => Some(Route::File(module, version, Ext::Mod)),
        ("zip", true, true) => Some(Route::File(module, version, Ext::Zip)),
        ("zip", true, false) if *method == Method::PUT => Some(Route::Upload(module, version)),
        _ => None,
    }
}

/// `sum.golang.org/` and then `supported`, `latest`,
/// `lookup/<module>@<version>` or
/// `tile/<height>/<level or data>/<index>[.p/<width>]`.
fn sumdb_route(path: &str) -> Option<Route> {
    let (name, rest) = path.split_once('/')?;
    if name != SUMDB_NAME {
        return None;
    }
    let mutable = match rest {
        "supported" | "latest" => true,
        _ if rest.starts_with("lookup/") => {
            let (module, version) = rest["lookup/".len()..].rsplit_once('@')?;
            if !(valid_module_path(module) && valid_escaped_version(version)) {
                return None;
            }
            false
        }
        _ if rest.starts_with("tile/") => {
            let segments: Vec<&str> = rest["tile/".len()..].split('/').collect();
            let digits = |s: &str| !s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit());
            let tile_segment = |s: &&str| {
                digits(s) || *s == "data" || s.strip_prefix('x').is_some_and(digits) || s.strip_suffix(".p").is_some_and(digits)
            };
            if !(3..=12).contains(&segments.len()) || !segments.iter().all(tile_segment) {
                return None;
            }
            false
        }
        _ => return None,
    };
    Some(Route::Sumdb(path.to_owned(), mutable))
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
    Ok(Settings { upstream, cache: CachePolicy::from_config(&parsed.cache), rules: ProxyRules::from_config(config)? })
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
pub(crate) fn unescape(escaped: &str) -> Option<String> {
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
    use axum::http::Request;
    use serde_json::json;

    #[test]
    fn classifies_routes() {
        let get = |path: &str| route(&Method::GET, path);
        let s = str::to_owned;
        assert_eq!(get("golang.org/x/text/@v/list"), Some(Route::List(s("golang.org/x/text"))));
        assert_eq!(get("golang.org/x/text/@latest"), Some(Route::Latest(s("golang.org/x/text"))));
        assert_eq!(get("golang.org/x/text/@v/master.info"), Some(Route::Query(s("golang.org/x/text"), s("master"))));
        assert_eq!(get("golang.org/x/text/@v/v0.3.0.info"), Some(Route::File(s("golang.org/x/text"), s("v0.3.0"), Ext::Info)));
        assert_eq!(
            get("github.com/!burnt!sushi/toml/@v/v1.3.2.mod"),
            Some(Route::File(s("github.com/!burnt!sushi/toml"), s("v1.3.2"), Ext::Mod))
        );
        assert_eq!(
            get("github.com/%21burnt%21sushi/toml/@v/v1.4.0.info").map(|r| r.path()),
            Some(s("github.com/!burnt!sushi/toml/@v/v1.4.0.info")),
            "the go command percent-encodes `!`"
        );
        let pseudo = get("example.com/m/@v/v0.0.0-20191109021931-daa7c04131f5.zip").unwrap();
        assert_eq!((pseudo.path().as_str(), pseudo.content_type()), ("example.com/m/@v/v0.0.0-20191109021931-daa7c04131f5.zip", ZIP));
        assert_eq!(route(&Method::PUT, "example.com/m/@v/v1.0.0.zip"), Some(Route::Upload(s("example.com/m"), s("v1.0.0"))));
        assert_eq!(get("sumdb/sum.golang.org/supported"), Some(Route::Sumdb(s("sum.golang.org/supported"), true)));
        assert_eq!(get("sumdb/sum.golang.org/latest"), Some(Route::Sumdb(s("sum.golang.org/latest"), true)));
        let lookup = get("sumdb/sum.golang.org/lookup/github.com/!burnt!sushi/toml@v1.3.2").unwrap();
        assert_eq!((lookup.path().as_str(), lookup.content_type()), ("sumdb/sum.golang.org/lookup/github.com/!burnt!sushi/toml@v1.3.2", TEXT));
        for tile in ["sum.golang.org/tile/8/0/x123/456", "sum.golang.org/tile/8/1/789.p/12", "sum.golang.org/tile/8/data/x001/002"] {
            let tile_route = get(&format!("sumdb/{tile}")).unwrap();
            assert_eq!((tile_route.clone(), tile_route.content_type()), (Route::Sumdb(s(tile), false), "application/octet-stream"));
        }
        for path in [
            "golang.org/x/text/@v/master.zip",
            "GitHub.com/x/@v/list",
            "github.com/!/x/@v/list",
            "a//b/@v/list",
            "a/../b/@v/list",
            "a%2F..%2Fb/@v/list",
            "a/%2e%2e/b/@v/list",
            "golang.org/x/text/@v/v1.0.0.exe",
            "sumdb/sum.golang.org/tile/8/../x",
            "sumdb/sum.golang.org/lookup/a/../b@v1.0.0",
            "sumdb/localhost/latest",
            "sumdb/sum.golang.google.cn/latest",
            "sumdb/sum.golang.org/other",
        ] {
            assert_eq!(get(path), None, "{path}");
        }
        assert_eq!(route(&Method::PUT, "example.com/m/@v/v1.0.0.mod"), None);
        assert_eq!(route(&Method::PUT, "example.com/m/@v/master.zip"), None);
        assert_eq!(route(&Method::POST, "example.com/m/@v/v1.0.0.zip"), None);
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

    #[tokio::test]
    async fn hosted_versions_are_uploaded_once_and_shadow_proxies_in_groups() {
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let (_dir, state) = crate::testing::app_state(false).await;

        crate::testing::insert_repository(&state, "h", "internal", "go", "hosted", &json!({})).await;
        // Never reachable: a group must not ask it about a hosted module.
        crate::testing::insert_repository(
            &state, "p", "public", "go", "proxy", &json!({"upstream": {"url": "https://proxy.example.invalid/"}}),
        ).await;
        crate::testing::insert_repository(&state, "g", "all", "go", "group", &json!({"members": ["p", "h"]})).await;
        let zip = {
            use std::io::Write;
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            writer.start_file("example.com/M@v1.0.0/go.mod", zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(b"module example.com/M\n").unwrap();
            writer.finish().unwrap().into_inner()
        };

        let app = crate::data_plane::router().with_state(state.clone());
        let call = |method: Method, uri: &str, body: Vec<u8>| {
            let request = Request::builder().method(method).uri(uri).body(Body::from(body)).unwrap();
            let app = app.clone();
            async move {
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                (status, response.into_body().collect().await.unwrap().to_bytes().to_vec())
            }
        };
        let upload = "/go/internal/example.com/!m/@v/v1.0.0.zip";
        assert_eq!(call(Method::PUT, upload, zip.clone()).await.0, StatusCode::CREATED);
        assert_eq!(call(Method::PUT, upload, zip.clone()).await.0, StatusCode::CONFLICT, "versions are immutable");
        assert_eq!(call(Method::PUT, "/go/internal/example.com/!m/@v/v1.0.1.zip", zip.clone()).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(Method::PUT, "/go/all/example.com/!m/@v/v1.0.1.zip", zip.clone()).await.0, StatusCode::METHOD_NOT_ALLOWED);

        for repo in ["internal", "all"] {
            let get = |path: &str| call(Method::GET, &format!("/go/{repo}/example.com/%21m/{path}"), Vec::new());
            assert_eq!(get("@v/list").await, (StatusCode::OK, b"v1.0.0\n".to_vec()), "{repo}");
            let (status, info) = get("@v/v1.0.0.info").await;
            let info: Value = serde_json::from_slice(&info).unwrap();
            assert_eq!((status, info["Version"].as_str()), (StatusCode::OK, Some("v1.0.0")), "{repo}");
            assert!(info["Time"].as_str().is_some_and(|time| time.ends_with('Z')), "{info}");
            assert_eq!(get("@v/v1.0.0.mod").await, (StatusCode::OK, b"module example.com/M\n".to_vec()), "{repo}");
            assert_eq!(get("@v/v1.0.0.zip").await, (StatusCode::OK, zip.clone()), "{repo}");
            assert_eq!(get("@v/v2.0.0.zip").await.0, StatusCode::NOT_FOUND, "{repo}");
            assert_eq!(get("@latest").await.0, StatusCode::NOT_FOUND, "{repo}");
        }
        assert_eq!(call(Method::GET, "/go/internal/sumdb/sum.golang.org/supported", Vec::new()).await.0, StatusCode::NOT_FOUND);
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
