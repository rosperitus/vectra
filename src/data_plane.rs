use axum::{
    body::Bytes,
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode},
    routing::any,
    Router,
};
use futures_util::{StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::Value;
use sqlx::FromRow;
use std::{collections::{HashMap, VecDeque}, io, sync::{Arc, Mutex as StdMutex}, time::{Duration, Instant}};
use sha2::Digest;
use tokio_util::io::StreamReader;

use crate::{cache::{CacheConfig, CachePolicy}, net::ensure_allowed_host, observability::{record_cache, CacheResult}, state::AppState, storage::StorageError, upstream::UpstreamError};

#[derive(Debug, Deserialize)]
struct RepositoryConfig {
    upstream: Option<UpstreamConfig>,
    upstream_url: Option<String>,
    #[serde(default)]
    cache: CacheConfig,
    min_release_age_days: Option<u64>,
    #[serde(default)]
    min_release_age_allow: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct UpstreamConfig {
    url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetadataVariant {
    Default,
    Full,
    Abbreviated,
}

impl MetadataVariant {
    fn from_headers(headers: &HeaderMap) -> Self {
        let Some(value) = headers.get(header::ACCEPT).and_then(|value| value.to_str().ok()) else {
            return Self::Default;
        };
        let value = value.to_ascii_lowercase();
        if value.contains("application/vnd.npm.install-v1+json") {
            Self::Abbreviated
        } else if value.contains("application/json") {
            Self::Full
        } else {
            Self::Default
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Full => "full",
            Self::Abbreviated => "abbreviated",
        }
    }

    fn upstream_accept(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Full => Some("application/json"),
            Self::Abbreviated => Some("application/vnd.npm.install-v1+json"),
        }
    }

    fn content_type(self) -> &'static str {
        match self {
            Self::Abbreviated => "application/vnd.npm.install-v1+json",
            Self::Default | Self::Full => "application/json",
        }
    }
}

#[derive(Clone, Debug)]
struct RepositorySettings {
    upstream: reqwest::Url,
    cache: CachePolicy,
    rules: ProxyRules,
    /// Versions published more recently than this are hidden from metadata.
    min_release_age: Option<Duration>,
    /// `name` or `name@version` patterns exempt from `min_release_age`.
    release_age_allow: Vec<String>,
}

/// What every proxy repository may add to its config, whatever its format.
/// `exclude` lists name patterns that are never asked upstream: the proxy
/// answers `404` for them, so a private scope or prefix cannot be filled from a
/// public registry before its first hosted publish (dependency confusion).
/// `upstream.auth` names the environment variable holding the upstream's
/// credentials; they are sent only to the upstream's own origin.
#[derive(Clone, Debug, Default)]
pub(crate) struct ProxyRules {
    exclude: Vec<String>,
    auth: Option<HeaderValue>,
}

/// Credentials come only from variables with this prefix: anyone holding an
/// admin token could otherwise point an upstream at their own server and have
/// any secret of the process (`AWS_SECRET_ACCESS_KEY`...) sent to it.
pub(crate) const UPSTREAM_SECRET_PREFIX: &str = "VECTRA_UPSTREAM_";

#[derive(Debug, Deserialize)]
pub(crate) struct UpstreamAuth {
    #[serde(rename = "type")]
    kind: String,
    env: String,
}

impl UpstreamAuth {
    /// The `Authorization` value: `Bearer <token>`, or for `basic` the variable
    /// holds `user:password`.
    pub(crate) fn header(&self) -> Result<HeaderValue, String> {
        use base64::Engine;
        if !self.env.starts_with(UPSTREAM_SECRET_PREFIX) || self.env.len() == UPSTREAM_SECRET_PREFIX.len() {
            return Err(format!("upstream.auth.env must name a variable starting with {UPSTREAM_SECRET_PREFIX}"));
        }
        let secret = std::env::var(&self.env).map_err(|_| format!("environment variable {} is not set", self.env))?;
        let value = match self.kind.as_str() {
            "bearer" => format!("Bearer {secret}"),
            "basic" if secret.contains(':') => format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(secret)),
            "basic" => return Err(format!("{} must hold user:password for basic authentication", self.env)),
            _ => return Err("upstream.auth.type must be bearer or basic".to_owned()),
        };
        let mut value = HeaderValue::from_str(&value).map_err(|_| format!("{} holds characters not allowed in a header", self.env))?;
        value.set_sensitive(true);
        Ok(value)
    }
}

impl ProxyRules {
    pub(crate) fn from_config(config: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Upstream {
            auth: Option<UpstreamAuth>,
        }
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            exclude: Vec<String>,
            upstream: Option<Upstream>,
        }
        let raw: Raw = serde_json::from_str(config).map_err(|error| error.to_string())?;
        let auth = raw.upstream.and_then(|upstream| upstream.auth).map(|auth| auth.header()).transpose()?;
        Ok(Self { exclude: raw.exclude, auth })
    }

    /// The `Authorization` header for a request to `target`, when it is on the
    /// same origin (scheme, host and port) as the configured `upstream`.
    pub(crate) fn credentials(&self, upstream: &reqwest::Url, target: &reqwest::Url) -> Option<HeaderValue> {
        let same_origin = target.scheme() == upstream.scheme()
            && target.host_str() == upstream.host_str()
            && target.port_or_known_default() == upstream.port_or_known_default();
        self.auth.clone().filter(|_| same_origin)
    }

    /// Whether `name` matches an `exclude` pattern once both are in the
    /// format's `canonical` spelling (which must leave `*` alone).
    pub(crate) fn excludes(&self, name: &str, canonical: fn(&str) -> String) -> bool {
        let name = canonical(name);
        self.exclude.iter().any(|pattern| glob_match(&canonical(pattern), &name))
    }
}

/// `*` matches any run of characters, `/` included; everything else matches
/// itself.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let (pattern, text) = (pattern.as_bytes(), text.as_bytes());
    let (mut p, mut t) = (0, 0);
    // Where the last `*` was and the text position it currently covers up to.
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&b| b == b'*')
}

/// npm names compare case-insensitively (old packages have uppercase letters).
fn npm_canonical(name: &str) -> String {
    name.to_ascii_lowercase()
}

#[derive(Clone, Debug, FromRow)]
pub(crate) struct RepositoryRecord {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) config: String,
}

#[derive(Debug, FromRow)]
struct CachedMetadata {
    variant: String,
    metadata_json: String,
    etag: Option<String>,
    last_modified: Option<String>,
    fresh: i64,
    /// Seconds until `expires_at`, zero once expired.
    fresh_seconds: f64,
    /// Seconds since `expires_at`, zero while fresh.
    stale_seconds: f64,
}

#[derive(Debug, FromRow)]
struct CachedTarball {
    digest: String,
    content_type: Option<String>,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/npm", any(npm_dispatch))
        .route(
            "/npm/{*path}",
            any(npm_dispatch).layer(axum::extract::DefaultBodyLimit::max(crate::npm_hosted::MAX_PUBLISH_BYTES_CEILING)),
        )
        .route(
            "/pypi/{*path}",
            any(crate::pypi::dispatch).layer(axum::extract::DefaultBodyLimit::max(crate::pypi_hosted::MAX_UPLOAD_BYTES_CEILING)),
        )
        .route(
            "/go/{*path}",
            any(crate::go::dispatch).layer(axum::extract::DefaultBodyLimit::max(crate::cargo_hosted::MAX_PUBLISH_BYTES_CEILING)),
        )
        .route(
            "/cargo/{*path}",
            any(crate::cargo::dispatch).layer(axum::extract::DefaultBodyLimit::max(crate::cargo_hosted::MAX_PUBLISH_BYTES_CEILING)),
        )
}

async fn npm_dispatch(
    State(state): State<AppState>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let uri = parts.uri.clone();
    let method = parts.method.clone();
    let headers = parts.headers.clone();

    let raw_path = uri.path().strip_prefix("/npm").unwrap_or("").trim_start_matches('/');
    if raw_path.is_empty() || raw_path.contains('\\') || raw_path.split('/').any(|p| p == "." || p == "..") {
        return response(StatusCode::BAD_REQUEST, "invalid npm registry path");
    }

    if let Some((named, endpoint)) = audit_route(raw_path) {
        return npm_audit(&state, named, endpoint, &method, &headers, body).await;
    }
    // Dist-tag commands are registry-level paths: /-/package/<name>/dist-tags[/<tag>]
    // They appear both unnamed (`/-/package/...`) and named (`/<repo>/-/package/...`).
    if let Some(rest) = raw_path.strip_prefix("-/package/") {
        return crate::npm_hosted::dist_tags_dispatch(&state, None, rest, &method, &headers, Request::from_parts(parts, body)).await;
    }
    // npm owner add asks for the target user record.
    if let Some(rest) = raw_path.strip_prefix("-/user/org.couchdb.user:") {
        let name = rest.split('/').next().unwrap_or(rest);
        return crate::npm_hosted::handle_user(&state, &percent_decode_simple(name), &method).await;
    }
    let (named, package_raw) = split_named_route(raw_path);
    let (named, package_raw) = match named {
        Some(repo) if package_raw.starts_with("-/package/") => {
            let rest = package_raw.strip_prefix("-/package/").unwrap();
            return crate::npm_hosted::dist_tags_dispatch(&state, Some(repo), rest, &method, &headers, Request::from_parts(parts, body)).await;
        }
        Some(_repo) if package_raw.starts_with("-/user/org.couchdb.user:") => {
            let rest = package_raw.strip_prefix("-/user/org.couchdb.user:").unwrap();
            let name = rest.split('/').next().unwrap_or(rest);
            return crate::npm_hosted::handle_user(&state, &percent_decode_simple(name), &method).await;
        }
        Some(_) if package_raw.starts_with("-/user/") || (package_raw.starts_with("-/") && !package_raw.starts_with("-/package/")) => {
            // Unscoped tarball/user paths on the unnamed route can look like a
            // named repository; keep the original path as unnamed.
            (None, raw_path)
        }
        Some(repo) => (Some(repo), package_raw),
        None => (None, package_raw),
    };

    let package_path = package_raw
        .split("/-/")
        .next()
        .unwrap_or(package_raw)
        .split("/-rev/")
        .next()
        .unwrap_or(package_raw);
    let package_name = match decode_package_name(package_path) {
        Some(value) => value,
        None => return response(StatusCode::BAD_REQUEST, "invalid package name"),
    };
    let tail = package_raw.strip_prefix(package_path).unwrap_or("");

    let lookup = match named {
        Some(name) => find_named(&state, "npm", name).await,
        None => find_single_proxy(&state, "npm").await,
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
    let is_write = method == Method::PUT || method == Method::DELETE || method == Method::POST;
    if is_write {
        if repository.kind == "hosted" {
            match crate::auth::guard_publish(&state, &headers, &repository.id).await {
                Ok(found) => principal = Some(found),
                Err(error) => return error.into_response(),
            }
        } else if repository.kind == "group" {
            if let Err(error) = crate::auth::guard_repository(&state, &headers, &repository.id).await {
                return error;
            }
            return response(StatusCode::METHOD_NOT_ALLOWED, "publish to a hosted member of the group");
        } else {
            // proxy
            if let Err(error) = crate::auth::guard_repository(&state, &headers, &repository.id).await {
                return error;
            }
            return response(StatusCode::METHOD_NOT_ALLOWED, "this is a proxy repository; publish to a hosted repository");
        }
    } else {
        if method != Method::GET && method != Method::HEAD {
            return response(StatusCode::METHOD_NOT_ALLOWED, "only GET and HEAD are supported");
        }
        if let Err(error) = crate::auth::guard_repository(&state, &headers, &repository.id).await {
            return error;
        }
    }

    let base = format!(
        "{}/npm{}",
        request_base(&state, &headers),
        named.map(|name| format!("/{name}")).unwrap_or_default()
    );

    if repository.kind == "hosted" {
        return crate::npm_hosted::handle(&state, &repository.id, &repository.config, &package_name, tail, &method, &headers, &base, principal.as_ref().and_then(crate::auth::Principal::token), Request::from_parts(parts, body)).await;
    }

    let variant = MetadataVariant::from_headers(&headers);
    let sources = match read_sources(&state, &repository, "npm").await {
        Ok(sources) if !sources.is_empty() => sources,
        Ok(_) => return response(StatusCode::NOT_FOUND, "npm group has no usable members"),
        Err(status) => return response(status, "repository lookup failed"),
    };
    // Reads consult proxies and hosted members (hosted first).
    let mut proxies = Vec::with_capacity(sources.len());
    for source in sources.iter().filter(|source| source.kind == "proxy") {
        match parse_settings(&source.config, state.config.allow_private_upstreams) {
            Ok(settings) => proxies.push((source.clone(), settings)),
            Err(error) => {
                tracing::error!(%error, repository_id = %source.id, "invalid npm repository configuration");
                return response(StatusCode::BAD_GATEWAY, "invalid npm repository configuration");
            }
        }
    }
    // A proxy that excludes the name acts as if it did not have the package.
    proxies.retain(|(_, settings)| !settings.rules.excludes(&package_name, npm_canonical));
    let sources: Vec<RepositoryRecord> = sources
        .into_iter()
        .filter(|source| source.kind != "proxy" || proxies.iter().any(|(kept, _)| kept.id == source.id))
        .collect();
    if sources.is_empty() {
        return response(StatusCode::NOT_FOUND, "package not found");
    }

    if let Some(tarball_tail) = tail.strip_prefix("/-/") {
        return serve_tarball_from_sources(&state, &sources, &proxies, &package_name, tarball_tail, &method, variant, &base).await;
    }

    let max_age = proxies
        .iter()
        .map(|(_, settings)| settings.cache.client_max_age_seconds)
        .min()
        .unwrap_or(0);
    // Not awaited here: prepared_metadata polls it only when the prepared document is missing or stale.
    let fetch = load_group_metadata(&state, &sources, &proxies, &package_name, variant, false, &base);
    match prepared_metadata(&state, &repository.id, &package_name, variant, &base, fetch).await {
        Ok(document) => prepared_response(&headers, &method, variant.content_type(), &document, max_age),
        Err(status) => response(status, "npm upstream request failed"),
    }
}

/// `-/npm/v1/security/<endpoint>`, unnamed or below a repository name.
fn audit_route(raw: &str) -> Option<(Option<&str>, &str)> {
    const PREFIX: &str = "-/npm/v1/security/";
    if let Some(endpoint) = raw.strip_prefix(PREFIX) {
        return Some((None, endpoint));
    }
    let (name, rest) = raw.split_once('/')?;
    rest.strip_prefix(PREFIX).filter(|_| !name.starts_with('@')).map(|endpoint| (Some(name), endpoint))
}

/// Largest audit request accepted, after gzip decoding: `{name: [versions]}`
/// for every installed package, a few hundred KiB for a large lock file.
const AUDIT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// `npm audit` and the audit `npm install` runs: the bulk advisory endpoint is
/// forwarded to the upstream of the repository's (or group's first) proxy.
/// Names published to any hosted npm repository or excluded by that proxy are
/// removed first, so private package names never reach the public registry.
/// The older quick-audit endpoint carries the whole dependency tree and is not
/// offered (`404`); npm only falls back to it when the bulk request fails.
async fn npm_audit(
    state: &AppState, named: Option<&str>, endpoint: &str, method: &Method, headers: &HeaderMap, body: Body,
) -> Response<Body> {
    if endpoint != "advisories/bulk" {
        return response(StatusCode::NOT_FOUND, "only the bulk advisory endpoint is supported");
    }
    if *method != Method::POST {
        return response(StatusCode::METHOD_NOT_ALLOWED, "use POST");
    }
    let lookup = match named {
        Some(name) => find_named(state, "npm", name).await,
        None => find_single_proxy(state, "npm").await,
    };
    let repository = match lookup {
        Ok(Some(repository)) => repository,
        Ok(None) => return response(StatusCode::NOT_FOUND, "no npm repository by that name"),
        Err(error) => {
            tracing::error!(%error, "failed to resolve npm repository");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "repository lookup failed");
        }
    };
    if let Err(error) = crate::auth::guard_repository(state, headers, &repository.id).await {
        return error;
    }
    let proxy = match read_sources(state, &repository, "npm").await {
        Ok(sources) => sources.into_iter().find(|source| source.kind == "proxy"),
        Err(status) => return response(status, "repository lookup failed"),
    };
    let Some(proxy) = proxy else {
        return response(StatusCode::NOT_FOUND, "no proxy to ask for advisories");
    };
    let settings = match parse_settings(&proxy.config, state.config.allow_private_upstreams) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, repository_id = %proxy.id, "invalid npm repository configuration");
            return response(StatusCode::BAD_GATEWAY, "invalid npm repository configuration");
        }
    };

    let Ok(raw) = axum::body::to_bytes(body, AUDIT_MAX_BYTES).await else {
        return response(StatusCode::PAYLOAD_TOO_LARGE, "audit request too large");
    };
    let gzipped = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("gzip"));
    let decoded = if gzipped {
        use std::io::Read;
        let mut decoded = Vec::new();
        let read = flate2::read::GzDecoder::new(&raw[..]).take(AUDIT_MAX_BYTES as u64 + 1).read_to_end(&mut decoded);
        if read.is_err() {
            return response(StatusCode::BAD_REQUEST, "invalid gzip body");
        }
        if decoded.len() > AUDIT_MAX_BYTES {
            return response(StatusCode::PAYLOAD_TOO_LARGE, "audit request too large");
        }
        decoded
    } else {
        raw.to_vec()
    };
    let Ok(mut packages) = serde_json::from_slice::<serde_json::Map<String, Value>>(&decoded) else {
        return response(StatusCode::BAD_REQUEST, "expected a JSON object of package names");
    };
    let hosted: Vec<String> = match sqlx::query_scalar("SELECT DISTINCT package_name FROM npm_hosted_versions")
        .fetch_all(&state.db)
        .await
    {
        Ok(names) => names,
        Err(error) => {
            tracing::error!(%error, "failed to list hosted npm packages");
            return response(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed");
        }
    };
    let hosted: std::collections::HashSet<String> = hosted.into_iter().collect();
    packages.retain(|name, _| !hosted.contains(name) && !settings.rules.excludes(name, npm_canonical));
    if packages.is_empty() {
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"));
    }

    let Ok(url) = settings.upstream.join("-/npm/v1/security/advisories/bulk") else {
        return response(StatusCode::BAD_GATEWAY, "invalid upstream URL");
    };
    let payload = Bytes::from(Value::Object(packages).to_string());
    let auth = settings.rules.credentials(&settings.upstream, &url);
    let build = || {
        with_auth(state.http.post(url.clone()), auth.as_ref())
            .header(header::CONTENT_TYPE, "application/json")
            .body(payload.clone())
    };
    let upstream = match state.upstream.execute(&url, build).await {
        Ok(upstream) => upstream,
        Err(error) => {
            tracing::warn!(%error, "npm audit upstream request failed");
            return response(StatusCode::BAD_GATEWAY, "audit upstream unavailable");
        }
    };
    let status = upstream.status();
    if status.is_server_error() {
        return response(StatusCode::BAD_GATEWAY, "audit upstream returned an error");
    }
    let body = match read_capped(upstream, AUDIT_MAX_BYTES).await {
        Ok(body) => body,
        Err(status) => return response(status, "audit upstream answer could not be read"),
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// Splits an npm path into an optional repository name and the package path.
/// A scoped package starts with `@`. A bare unscoped package has no slash.
/// Tarball paths (`pkg/-/file`) and owner-mutation paths (`pkg/-rev/...`) on
/// the unnamed route have `-` as the second segment; dist-tag command paths
/// use `-/package/...` and must be treated as a named repository candidate when
/// a repo name precedes them.
fn split_named_route(raw: &str) -> (Option<&str>, &str) {
    match raw.split_once('/') {
        Some((name, rest))
            if !name.starts_with('@')
                && (!rest.starts_with("-/") || rest.starts_with("-/package/") || rest.starts_with("-/user/"))
                && !rest.starts_with("-rev/") =>
        {
            (Some(name), rest)
        }
        _ => (None, raw),
    }
}

/// Package metadata merged from every member that has the package. Members are
/// already ordered hosted-first; every entry of `versions`, `dist-tags` and
/// `time` keeps the value from the first member that has it.
async fn load_group_metadata(
    state: &AppState,
    sources: &[RepositoryRecord],
    proxies: &[(RepositoryRecord, RepositorySettings)],
    package: &str,
    variant: MetadataVariant,
    search_all_variants: bool,
    base: &str,
) -> Result<(String, Duration), StatusCode> {
    let mut documents = Vec::new();
    let mut first_error = None;
    for source in sources {
        match source.kind.as_str() {
            "hosted" => match crate::npm_hosted::render_packument(state, &source.id, package, base).await {
                Ok(Some(doc)) => {
                    let raw = serde_json::to_string(&doc).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                    documents.push((raw, Duration::ZERO));
                }
                Ok(None) => {}
                Err(_) => { first_error.get_or_insert(StatusCode::INTERNAL_SERVER_ERROR); }
            },
            "proxy" => {
                let Some((repository, settings)) = proxies.iter().find(|(r, _)| r.id == source.id) else { continue; };
                // Only full documents carry the publish times the age filter needs.
                let variant = if settings.min_release_age.is_some() { MetadataVariant::Full } else { variant };
                let loaded = match load_metadata(state, repository, settings, package, variant, search_all_variants).await {
                    Ok((raw, fresh_for)) => apply_release_age(state, settings, package, raw).await.map(|raw| (raw, fresh_for)),
                    Err(status) => Err(status),
                };
                match loaded {
                    Ok((raw, fresh_for)) => documents.push((raw, fresh_for)),
                    Err(StatusCode::NOT_FOUND) => {}
                    Err(status) => { first_error.get_or_insert(status); }
                }
            }
            _ => {}
        }
    }
    if documents.is_empty() {
        return Err(first_error.unwrap_or(StatusCode::NOT_FOUND));
    }
    merge_metadata(documents)
}

/// An allow entry: `name`, or `name@version` (a scoped name's leading `@`
/// is part of the name). Both parts may use `*`.
pub(crate) fn split_allow_entry(entry: &str) -> (&str, Option<&str>) {
    match entry.rsplit_once('@') {
        Some((name, version)) if !name.is_empty() => (name, Some(version)),
        _ => (entry, None),
    }
}

/// The document with the proxy's `min_release_age` applied, if it has one.
/// A package named in `min_release_age_allow` is left whole; `name@version`
/// entries keep just those versions, however recent (an urgent fix).
async fn apply_release_age(state: &AppState, settings: &RepositorySettings, package: &str, raw: String) -> Result<String, StatusCode> {
    let Some(min_age) = settings.min_release_age else { return Ok(raw) };
    let package = npm_canonical(package);
    let mut allowed_versions = Vec::new();
    for (name, version) in settings.release_age_allow.iter().map(|entry| split_allow_entry(entry)) {
        if !glob_match(&npm_canonical(name), &package) {
            continue;
        }
        match version {
            None => return Ok(raw),
            Some(version) => allowed_versions.push(version.to_owned()),
        }
    }
    let now = std::time::SystemTime::now();
    // A JSON tree is several times the document: share the preparation limit.
    let permit = state.npm_prepare.clone().acquire_owned().await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hold_back_recent(&raw, min_age, now, &allowed_versions)
    })
    .await
    .unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR))
}

/// Removes versions published less than `min_age` before `now` (and versions
/// without a publish time) from a full package document. A dist-tag left
/// pointing at a removed version is dropped, except `latest`, which moves to
/// the highest remaining release below it by version, not by date: packages
/// that keep several lines publish backports (node-fetch 2.6.x after 3.0.0),
/// and the most recent of those would be a major downgrade. A prerelease
/// becomes `latest` only if no release is left.
fn hold_back_recent(raw: &str, min_age: Duration, now: std::time::SystemTime, allowed: &[String]) -> Result<String, StatusCode> {
    let cutoff = iso_utc(now.checked_sub(min_age).unwrap_or(std::time::UNIX_EPOCH));
    let mut document: Value = serde_json::from_str(raw).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let times = document.get("time").and_then(Value::as_object).cloned().unwrap_or_default();
    // npm writes UTC times as `2024-01-31T12:00:00.000Z`; the second-precision prefix compares as text.
    let published = |version: &str| times.get(version).and_then(Value::as_str).filter(|t| t.len() >= 19).map(|t| &t[..19]);
    let old_enough = |version: &str| {
        published(version).is_some_and(|t| t <= &cutoff[..19]) || allowed.iter().any(|pattern| glob_match(pattern, version))
    };
    let Some(versions) = document.get_mut("versions").and_then(Value::as_object_mut) else { return Ok(raw.to_owned()) };
    versions.retain(|version, _| old_enough(version));
    let kept: Vec<String> = versions.keys().cloned().collect();
    let ceiling = document.pointer("/dist-tags/latest").and_then(Value::as_str).and_then(release_number);
    let highest_release = |limit: Option<(u64, u64, u64)>| {
        kept.iter()
            .filter_map(|version| release_number(version).map(|number| (number, version)))
            .filter(|(number, _)| limit.is_none_or(|limit| *number <= limit))
            .max()
            .map(|(_, version)| version.clone())
    };
    let latest = highest_release(ceiling)
        .or_else(|| highest_release(None))
        .or_else(|| kept.iter().max_by_key(|version| published(version)).cloned());
    if let Some(tags) = document.get_mut("dist-tags").and_then(Value::as_object_mut) {
        tags.retain(|tag, version| tag == "latest" || version.as_str().is_some_and(|v| kept.iter().any(|k| k == v)));
        let stale_latest = tags.get("latest").and_then(Value::as_str).is_none_or(|v| !kept.iter().any(|k| k == v));
        match (stale_latest, latest) {
            (true, Some(latest)) => { tags.insert("latest".to_owned(), Value::String(latest)); }
            (true, None) => { tags.remove("latest"); }
            (false, _) => {}
        }
    }
    if let Some(time) = document.get_mut("time").and_then(Value::as_object_mut) {
        time.retain(|key, _| key == "created" || key == "modified" || kept.iter().any(|k| k == key));
    }
    serde_json::to_string(&document).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// `major.minor.patch` of a release version (build metadata ignored); `None`
/// for prereleases and anything that is not semver.
fn release_number(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split('+').next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
    let number = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(number)
}

/// `time` as `YYYY-MM-DDTHH:MM:SS.mmmZ`, the form npm uses.
fn iso_utc(time: std::time::SystemTime) -> String {
    let since = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let (days, seconds) = ((since.as_secs() / 86_400) as i64, since.as_secs() % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds / 3600, seconds % 3600 / 60, seconds % 60, since.subsec_millis()
    )
}

fn merge_metadata(documents: Vec<(String, Duration)>) -> Result<(String, Duration), StatusCode> {
    // One member (every plain proxy): nothing to merge, so no DOM round trip.
    if documents.len() == 1 {
        return documents.into_iter().next().ok_or(StatusCode::NOT_FOUND);
    }
    let mut documents = documents.into_iter();
    let (first, mut fresh_for) = documents.next().ok_or(StatusCode::NOT_FOUND)?;
    let mut merged: Value = serde_json::from_str(&first).map_err(|_| StatusCode::BAD_GATEWAY)?;
    for (raw, member_fresh) in documents {
        let other: Value = serde_json::from_str(&raw).map_err(|_| StatusCode::BAD_GATEWAY)?;
        for key in ["versions", "dist-tags", "time"] {
            let Some(other) = other.get(key).and_then(Value::as_object) else { continue };
            let target = merged
                .as_object_mut()
                .ok_or(StatusCode::BAD_GATEWAY)?
                .entry(key)
                .or_insert_with(|| Value::Object(Default::default()));
            if let Some(target) = target.as_object_mut() {
                for (name, value) in other {
                    target.entry(name.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        fresh_for = fresh_for.min(member_fresh);
    }
    serde_json::to_string(&merged)
        .map(|raw| (raw, fresh_for))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Serves a tarball from the first member that has it. A member answering
/// `404` is passed over; other failures are remembered and reported only when
/// no member could serve, so one broken member does not hide the others.
async fn serve_tarball_from_sources(
    state: &AppState,
    sources: &[RepositoryRecord],
    proxies: &[(RepositoryRecord, RepositorySettings)],
    package: &str,
    filename: &str,
    method: &Method,
    variant: MetadataVariant,
    base: &str,
) -> Response<Body> {
    let mut first_error = None;
    for source in sources {
        let served = match source.kind.as_str() {
            "hosted" => crate::npm_hosted::handle(state, &source.id, &source.config, package, &format!("/-/{filename}"), method, &HeaderMap::new(), base, None, Request::builder().body(Body::empty()).unwrap()).await,
            "proxy" => {
                let Some((repository, settings)) = proxies.iter().find(|(r, _)| r.id == source.id) else { continue; };
                serve_tarball(state, repository, settings, package, filename, method, variant).await
            }
            _ => continue,
        };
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
        Some(status) => response(status, "tarball could not be loaded from any member"),
        None => response(StatusCode::NOT_FOUND, "tarball not found"),
    }
}

/// npm metadata as sent for one request base: tarball URLs rewritten, its
/// ETag and a gzip copy. Building one costs a parse, a rewrite, a hash and a
/// compression of the whole document (about 0.3 s for `next`, 26 MB), so
/// documents are kept until their cache row stops being fresh.
pub(crate) struct PreparedDocument {
    body: Bytes,
    gzip: Bytes,
    /// SHA-256 of `body`, hex.
    digest: String,
    fresh_until: Instant,
}

impl PreparedDocument {
    fn size(&self) -> usize {
        self.body.len() + self.gzip.len()
    }
}

/// Prepared documents held in memory within a byte budget.
// ponytail: oldest-first eviction; switch to LRU if the hit rate on many hot packages suffers.
pub(crate) struct PreparedCache {
    budget: usize,
    inner: StdMutex<PreparedEntries>,
}

impl PreparedCache {
    pub(crate) fn with_budget(budget: usize) -> Self {
        Self { budget, inner: StdMutex::default() }
    }
}

#[derive(Default)]
struct PreparedEntries {
    documents: HashMap<String, Arc<PreparedDocument>>,
    order: VecDeque<String>,
    bytes: usize,
}

impl PreparedCache {
    fn get(&self, key: &str) -> Option<Arc<PreparedDocument>> {
        let entries = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        entries.documents.get(key).filter(|document| document.fresh_until > Instant::now()).cloned()
    }

    fn insert(&self, key: String, document: Arc<PreparedDocument>) {
        let size = document.size();
        if size > self.budget {
            return;
        }
        let mut entries = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = entries.documents.remove(&key) {
            entries.bytes -= old.size();
            entries.order.retain(|existing| *existing != key);
        }
        while entries.bytes + size > self.budget {
            let Some(oldest) = entries.order.pop_front() else { break };
            if let Some(old) = entries.documents.remove(&oldest) {
                entries.bytes -= old.size();
            }
        }
        entries.bytes += size;
        entries.order.push_back(key.clone());
        entries.documents.insert(key, document);
    }
}

/// The prepared metadata document for `package`, from memory while its cache
/// row is fresh, otherwise built from `fetch` (which reads one repository or
/// merges a group's members). The key includes the request base, which comes
/// from the `Host` header; the budget bounds what varied hosts can make it hold.
async fn prepared_metadata(
    state: &AppState, repository_id: &str, package: &str, variant: MetadataVariant, base: &str,
    fetch: impl std::future::Future<Output = Result<(String, Duration), StatusCode>>,
) -> Result<Arc<PreparedDocument>, StatusCode> {
    let key = format!("{repository_id}\n{}\n{package}\n{base}", variant.as_str());
    let (package, base) = (package.to_owned(), base.to_owned());
    prepared(state, ("npm", "metadata"), key, fetch, move |raw| npm_document_body(&raw, &package, &base)).await
}

/// The npm document as served: tarball URLs pointed at `base`.
fn npm_document_body(raw: &str, package: &str, base: &str) -> Result<Vec<u8>, StatusCode> {
    // Validate JSON without building a DOM tree, preserving BAD_GATEWAY on corrupt upstream/cache data.
    serde_json::from_str::<serde::de::IgnoredAny>(raw).map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(rewrite_tarball_urls_in_json(raw, package, base).into_bytes())
}

/// A response body ready to send, from memory while it is fresh. On a miss
/// (coalesced per `key`) `fetch` loads the source document with how long it
/// stays fresh, and `build` turns it into the body on the blocking pool. A hit
/// polls neither. `metric` is the `(format, kind)` recorded for hits.
pub(crate) async fn prepared(
    state: &AppState, metric: (&'static str, &'static str), key: String,
    fetch: impl std::future::Future<Output = Result<(String, Duration), StatusCode>>,
    build: impl FnOnce(String) -> Result<Vec<u8>, StatusCode> + Send + 'static,
) -> Result<Arc<PreparedDocument>, StatusCode> {
    if let Some(document) = state.prepared.get(&key) {
        record_cache(metric.0, metric.1, CacheResult::Hit);
        return Ok(document);
    }
    let lock = state.cache_lock(&format!("prepared:{key}"));
    let _guard = lock.lock().await;
    if let Some(document) = state.prepared.get(&key) {
        record_cache(metric.0, metric.1, CacheResult::Hit);
        return Ok(document);
    }
    let (raw, fresh_for) = fetch.await?;
    // Limit concurrent preparations: each holds the raw document, its rewrite and gzip.
    // The permit moves into the blocking task so a cancelled request cannot release it early.
    let permit = state
        .npm_prepare
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let document = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        PreparedDocument::from_body(build(raw)?, fresh_for)
    })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    let document = Arc::new(document);
    if !fresh_for.is_zero() {
        state.prepared.insert(key, document.clone());
    }
    Ok(document)
}

impl PreparedDocument {
    fn from_body(body: Vec<u8>, fresh_for: Duration) -> Result<Self, StatusCode> {
        use std::io::Write;
        // Level 4: `next` (26 MB) takes 106 ms instead of 187 ms at the default 6, for 5% more bytes.
        let mut encoder = flate2::write::GzEncoder::new(Vec::with_capacity(body.len() / 8), flate2::Compression::new(4));
        encoder.write_all(&body).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let gzip = encoder.finish().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(Self {
            digest: hex::encode(sha2::Sha256::digest(&body)),
            body: body.into(),
            gzip: gzip.into(),
            fresh_until: Instant::now() + fresh_for,
        })
    }
}

/// Rewrites `"tarball":"..."` values without building a JSON DOM.
/// Keeps memory to roughly raw + rewritten body + gzip (no Value tree).
fn rewrite_tarball_urls_in_json(raw: &str, package: &str, base: &str) -> String {
    const KEY: &str = "\"tarball\"";
    let mut out = String::with_capacity(raw.len() + 64);
    let mut rest = raw;
    while let Some(at) = rest.find(KEY) {
        out.push_str(&rest[..at]);
        out.push_str(KEY);
        rest = &rest[at + KEY.len()..];
        // `raw` is valid JSON (checked by the caller), so a string after `"tarball":` is its value.
        let Some(value) = rest.trim_start().strip_prefix(':').map(str::trim_start).filter(|v| v.starts_with('"')) else { continue };
        let mut strings = serde_json::Deserializer::from_str(value).into_iter::<String>();
        if let Some(Ok(url)) = strings.next() && let Some(filename) = tarball_filename(&url) {
            let local = format!("{base}/{}/-/{filename}", encode_package_name(package));
            out.push(':');
            out.push_str(&serde_json::to_string(&local).expect("a string serializes"));
            rest = &value[strings.byte_offset()..];
        }
    }
    out.push_str(rest);
    out
}

/// Last path segment of an absolute tarball URL, as `serve_tarball` receives
/// it back; `None` (leave the value alone) for anything that is not one.
fn tarball_filename(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    parsed.path_segments()?.next_back().filter(|segment| !segment.is_empty()).map(str::to_owned)
}

/// Sends a prepared document, gzip-encoded to clients that accept it. Each
/// encoding has its own strong ETag; `If-None-Match` matches either, since
/// both carry the same document.
pub(crate) fn prepared_response(
    headers: &HeaderMap, method: &Method, content_type: &'static str, document: &PreparedDocument, max_age: u64,
) -> Response<Body> {
    let gzip = accepts_gzip(headers);
    let identity_tag = format!("\"{}\"", document.digest);
    let gzip_tag = format!("\"{}-gz\"", document.digest);
    let matches = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| {
        v.split(',').map(str::trim).any(|candidate| candidate == identity_tag || candidate == gzip_tag || candidate == "*")
    });
    let builder = Response::builder()
        .header(header::ETAG, if gzip { &gzip_tag } else { &identity_tag })
        .header(header::CACHE_CONTROL, format!("public, max-age={max_age}"))
        .header(header::VARY, "Accept, Accept-Encoding");
    if matches {
        return builder.status(StatusCode::NOT_MODIFIED).body(Body::empty()).unwrap_or_else(|_| Response::new(Body::empty()));
    }
    let (builder, body) = if gzip {
        (builder.header(header::CONTENT_ENCODING, "gzip"), document.gzip.clone())
    } else {
        (builder, document.body.clone())
    };
    builder
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, body.len().to_string())
        .body(if *method == Method::HEAD { Body::empty() } else { Body::from(body) })
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// Whether `Accept-Encoding` lists gzip with a nonzero weight.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()) else { return false };
    value.split(',').any(|coding| {
        let mut parts = coding.split(';').map(str::trim);
        let named = parts.next().is_some_and(|name| name.eq_ignore_ascii_case("gzip"));
        let refused = parts.any(|param| param.strip_prefix("q=").and_then(|q| q.parse::<f32>().ok()) == Some(0.0));
        named && !refused
    })
}

/// Index document response shared by the protocol adapters: a content ETag,
/// `304` for a matching `If-None-Match`, and `Vary: Accept` because every
/// adapter negotiates the representation.
pub(crate) fn document_response(
    headers: &HeaderMap, method: &Method, content_type: &'static str, bytes: Vec<u8>, max_age: u64,
) -> Response<Body> {
    let etag = format!("\"{}\"", hex::encode(sha2::Sha256::digest(&bytes)));
    let cache_control = format!("public, max-age={max_age}");
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| v.split(',').any(|candidate| candidate.trim() == etag || candidate.trim() == "*")) {
        return Response::builder().status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, &cache_control)
            .header(header::VARY, "Accept")
            .body(Body::empty()).unwrap_or_else(|_| Response::new(Body::empty()));
    }
    let builder = Response::builder().status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, &cache_control)
        .header(header::VARY, "Accept")
        .header(header::CONTENT_LENGTH, bytes.len().to_string());
    builder.body(if *method == Method::HEAD { Body::empty() } else { Body::from(bytes) })
        .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// The proxy repository serving `format`. Adapters route by protocol prefix,
/// so exactly one proxy per format is supported; zero or several yield `None`.
pub(crate) async fn find_single_proxy(state: &AppState, format: &str) -> Result<Option<RepositoryRecord>, sqlx::Error> {
    let rows = sqlx::query_as::<_, RepositoryRecord>(
        "SELECT id, kind, config FROM repositories WHERE format = $1 AND kind = 'proxy' ORDER BY name LIMIT 2"
    ).bind(format).fetch_all(&state.db).await?;
    if rows.len() != 1 { return Ok(None); }
    Ok(rows.into_iter().next())
}

/// The `format` repository called `name`, whatever its kind.
pub(crate) async fn find_named(state: &AppState, format: &str, name: &str) -> Result<Option<RepositoryRecord>, sqlx::Error> {
    sqlx::query_as::<_, RepositoryRecord>("SELECT id, kind, config FROM repositories WHERE format = $1 AND name = $2")
        .bind(format).bind(name).fetch_optional(&state.db).await
}

/// Ordered member ids of a group repository, parsed from its `config`.
pub(crate) fn group_member_ids(config: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(default)]
        members: Vec<String>,
    }
    let parsed: Config = serde_json::from_str(config).ok()?;
    (!parsed.members.is_empty()).then_some(parsed.members)
}

/// The repositories a read from `repository` consults. A plain repository is
/// its own only source; a group expands to its members, keeping the configured
/// order but putting hosted members first so a private package can never be
/// shadowed by a public one. Members that were deleted, changed format or are
/// themselves groups are skipped, so a stale id cannot break the whole group.
pub(crate) async fn read_sources(
    state: &AppState, repository: &RepositoryRecord, format: &str,
) -> Result<Vec<RepositoryRecord>, StatusCode> {
    if repository.kind != "group" {
        return Ok(vec![repository.clone()]);
    }
    let Some(ids) = group_member_ids(&repository.config) else {
        tracing::error!(repository_id = %repository.id, "group repository config has no member list");
        return Err(StatusCode::BAD_GATEWAY);
    };
    let mut sources = Vec::with_capacity(ids.len());
    for id in ids {
        match sqlx::query_as::<_, RepositoryRecord>(
            "SELECT id, kind, config FROM repositories WHERE id = $1 AND format = $2 AND kind != 'group'",
        )
        .bind(&id)
        .bind(format)
        .fetch_optional(&state.db)
        .await
        {
            Ok(Some(source)) => sources.push(source),
            Ok(None) => tracing::warn!(
                repository_id = %repository.id, member = %id,
                "group member is missing, has another format or is a group"
            ),
            Err(error) => {
                tracing::error!(%error, "failed to load group member");
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    }
    sources.sort_by_key(|source| source.kind != "hosted");
    Ok(sources)
}

fn parse_settings(config: &str, allow_private_upstreams: bool) -> Result<RepositorySettings, String> {
    let parsed: RepositoryConfig = serde_json::from_str(config).map_err(|e| e.to_string())?;
    let raw = parsed.upstream.map(|u| u.url).or(parsed.upstream_url)
        .unwrap_or_else(|| "https://registry.npmjs.org".to_owned());
    let url = reqwest::Url::parse(&raw).map_err(|e| e.to_string())?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err("upstream must be an HTTPS URL without embedded credentials".into());
    }
    let host = url.host_str().ok_or_else(|| "upstream must include a host".to_owned())?;
    ensure_allowed_host(host, allow_private_upstreams)?;
    Ok(RepositorySettings {
        upstream: url,
        cache: CachePolicy::from_config(&parsed.cache),
        rules: ProxyRules::from_config(config)?,
        min_release_age: parsed.min_release_age_days.filter(|days| *days > 0).map(|days| Duration::from_secs(days * 86_400)),
        release_age_allow: parsed.min_release_age_allow,
    })
}

async fn load_metadata(
    state: &AppState, repo: &RepositoryRecord, settings: &RepositorySettings, package: &str,
    variant: MetadataVariant, search_all_variants: bool,
) -> Result<(String, Duration), StatusCode> {
    // Without the per-key lock, which a revalidation holds while it waits for the upstream.
    if let Some(cached) = read_metadata_row(state, repo, package, variant, search_all_variants).await? {
        if cached.fresh == 1 {
            record_cache("npm", "metadata", CacheResult::Hit);
            return Ok((cached.metadata_json, Duration::from_secs_f64(cached.fresh_seconds)));
        }
        let key = format!("npm:metadata:{}:{}:{}", repo.id, variant.as_str(), package);
        let refresh = {
            let (state, repo, settings, package) = (state.clone(), repo.clone(), settings.clone(), package.to_owned());
            async move { revalidate_metadata(&state, &repo, &settings, &package, variant, search_all_variants).await }
        };
        return answer_expired(state, ("npm", "metadata"), &key, cached.metadata_json, cached.stale_seconds, &settings.cache, refresh).await;
    }
    revalidate_metadata(state, repo, settings, package, variant, search_all_variants).await
}

/// The cached row for `variant`; tarball lookups (`search_all_variants`) may
/// reuse metadata cached under a different `Accept` variant.
async fn read_metadata_row(
    state: &AppState, repo: &RepositoryRecord, package: &str, variant: MetadataVariant, search_all_variants: bool,
) -> Result<Option<CachedMetadata>, StatusCode> {
    let cached = sqlx::query_as::<_, CachedMetadata>(&format!(
        "SELECT variant, metadata_json, etag, last_modified, {FRESHNESS_COLUMNS} FROM npm_package_cache WHERE repository_id = $1 AND package_name = $2 AND variant = $3"
    )).bind(&repo.id).bind(package).bind(variant.as_str()).fetch_optional(&state.db).await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if cached.is_some() || !search_all_variants {
        return Ok(cached);
    }
    sqlx::query_as::<_, CachedMetadata>(&format!(
        "SELECT variant, metadata_json, etag, last_modified, {FRESHNESS_COLUMNS} FROM npm_package_cache WHERE repository_id = $1 AND package_name = $2 ORDER BY expires_at DESC LIMIT 1"
    )).bind(&repo.id).bind(package).fetch_optional(&state.db).await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The document after revalidating it upstream if it is not fresh, coalesced
/// per key: whoever waited for the lock finds the refreshed row.
async fn revalidate_metadata(
    state: &AppState, repo: &RepositoryRecord, settings: &RepositorySettings, package: &str,
    variant: MetadataVariant, search_all_variants: bool,
) -> Result<(String, Duration), StatusCode> {
    let key = format!("npm:metadata:{}:{}:{}", repo.id, variant.as_str(), package);
    let lock = state.cache_lock(&key);
    let _guard = lock.lock().await;
    let policy = settings.cache;
    let upstream = &settings.upstream;
    let expires = policy.expires_modifier();
    let fresh_for = Duration::from_secs(policy.metadata_ttl_seconds);

    let cached = read_metadata_row(state, repo, package, variant, search_all_variants).await?;
    if let Some(value) = cached.as_ref().filter(|v| v.fresh == 1) {
        record_cache("npm", "metadata", CacheResult::Hit);
        return Ok((value.metadata_json.clone(), Duration::from_secs_f64(value.fresh_seconds)));
    }

    // npm expects scoped package names as one escaped path segment.
    let upstream_path = package.replace('/', "%2F");
    let url = upstream.join(&upstream_path).map_err(|_| StatusCode::BAD_REQUEST)?;
    let accept = variant.upstream_accept();
    let etag = cached.as_ref().and_then(|value| value.etag.clone());
    let last_modified = cached.as_ref().and_then(|value| value.last_modified.clone());
    let auth = settings.rules.credentials(upstream, &url);
    let build = || {
        let mut request = state.http.get(url.clone());
        if let Some(auth) = &auth {
            request = request.header(header::AUTHORIZATION, auth.clone());
        }
        if let Some(accept) = accept {
            request = request.header(header::ACCEPT, accept);
        }
        if let Some(etag) = &etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = &last_modified {
            request = request.header(header::IF_MODIFIED_SINCE, last_modified);
        }
        request
    };
    let response = match fetch_document(state, &url, build, policy.metadata_max_bytes()).await {
        Ok(value) => value,
        Err(error) => {
            let status = if matches!(error, UpstreamError::CircuitOpen) {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_GATEWAY
            };
            tracing::warn!(%error, package, "npm metadata upstream request failed");
            if policy.stale_on_error && let Some(value) = cached {
                record_cache("npm", "metadata", CacheResult::Stale);
                return Ok((value.metadata_json, Duration::ZERO));
            }
            return Err(status);
        }
    };
    if response.status == StatusCode::NOT_MODIFIED {
        if let Some(value) = cached {
            let stored = sqlx::query("UPDATE npm_package_cache SET expires_at = strftime('%Y-%m-%dT%H:%M:%fZ','now', $1), updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE repository_id = $2 AND package_name = $3 AND variant = $4")
                .bind(&expires).bind(&repo.id).bind(package).bind(&value.variant).execute(&state.db).await;
    warn_unstored(stored, package);
            record_cache("npm", "metadata", CacheResult::Revalidated);
            return Ok((value.metadata_json, fresh_for));
        }
        return Err(StatusCode::BAD_GATEWAY);
    }
    if response.status == StatusCode::NOT_FOUND { return Err(StatusCode::NOT_FOUND); }
    if !response.status.is_success() {
        if response.status.is_server_error() && policy.stale_on_error
            && let Some(value) = cached
        {
            record_cache("npm", "metadata", CacheResult::Stale);
            return Ok((value.metadata_json, Duration::ZERO));
        }
        return Err(StatusCode::BAD_GATEWAY);
    }
    let etag = response.headers.get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let last_modified = response.headers.get(header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let body = response.body?;
    // Validate without a DOM (a Value tree is several times the document) and keep the upstream bytes.
    serde_json::from_slice::<serde::de::IgnoredAny>(&body).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let raw = String::from_utf8(body).map_err(|_| StatusCode::BAD_GATEWAY)?;
    let stored = sqlx::query("INSERT INTO npm_package_cache(repository_id, package_name, variant, metadata_json, etag, last_modified, expires_at) VALUES ($1, $2, $3, $4, $5, $6, strftime('%Y-%m-%dT%H:%M:%fZ','now', $7)) ON CONFLICT(repository_id, package_name, variant) DO UPDATE SET metadata_json=excluded.metadata_json, etag=excluded.etag, last_modified=excluded.last_modified, expires_at=excluded.expires_at, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')")
        .bind(&repo.id).bind(package).bind(variant.as_str()).bind(&raw).bind(etag).bind(last_modified).bind(&expires).execute(&state.db).await;
    warn_unstored(stored, package);
    record_cache("npm", "metadata", CacheResult::Miss);
    Ok((raw, fresh_for))
}

/// An upstream answer with its body already read (empty unless successful).
struct FetchedDocument {
    status: StatusCode,
    headers: HeaderMap,
    /// `Err` when the body is over the limit.
    body: Result<Vec<u8>, StatusCode>,
}

/// How often a document whose body breaks off is asked for in all.
const DOCUMENT_ATTEMPTS: usize = 3;

/// Requests an index document and reads it whole. One cut short is requested
/// again (compressed bodies cannot be continued); if that does not help it
/// fails like an unreachable upstream, so a stale copy can be served.
async fn fetch_document(
    state: &AppState, url: &reqwest::Url, build: impl Fn() -> reqwest::RequestBuilder, max: usize,
) -> Result<FetchedDocument, UpstreamError> {
    for attempt in 1..=DOCUMENT_ATTEMPTS {
        let answer = state.upstream.execute(url, &build).await?;
        let (status, headers) = (answer.status(), answer.headers().clone());
        let body = if status.is_success() { read_capped(answer, max).await } else { Ok(Vec::new()) };
        if body != Err(StatusCode::BAD_GATEWAY) {
            return Ok(FetchedDocument { status, headers, body });
        }
        tracing::warn!(%url, attempt, "upstream document broke off");
    }
    Err(UpstreamError::Exhausted("the document broke off".to_owned()))
}

/// The client gets a fetched document even when it could not be cached (disk
/// full, database locked).
fn warn_unstored<T>(stored: Result<T, sqlx::Error>, key: &str) {
    if let Err(error) = stored {
        tracing::warn!(%error, key, "upstream document could not be cached");
    }
}

/// Reads an upstream body, stopping once it exceeds `max` bytes. Bodies arrive
/// gzip-decoded, so the limit applies to what is held in memory and a small
/// compressed body cannot expand without bound.
async fn read_capped(response: reqwest::Response, max: usize) -> Result<Vec<u8>, StatusCode> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    // Silence counts as a broken connection.
    let next = async |stream: &mut _| tokio::time::timeout(DOWNLOAD_IDLE, TryStreamExt::try_next(stream)).await.map_err(|_| StatusCode::BAD_GATEWAY)?.map_err(|_| StatusCode::BAD_GATEWAY);
    while let Some(chunk) = next(&mut stream).await? {
        if body.len() + chunk.len() > max {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// An upstream index document cached in `table`, which has the columns
/// `repository_id`, `key_column`, `document_json`, `etag`, `last_modified`,
/// `expires_at` and `updated_at`. `format` labels locks and metrics.
#[derive(Clone)]
pub(crate) struct IndexCache {
    pub(crate) format: &'static str,
    pub(crate) table: &'static str,
    pub(crate) key_column: &'static str,
    pub(crate) repository_id: String,
    pub(crate) key: String,
    pub(crate) url: reqwest::Url,
    pub(crate) accept: Option<&'static str>,
    pub(crate) policy: CachePolicy,
    /// Sent as `Authorization` (see [`ProxyRules::credentials`]).
    pub(crate) auth: Option<HeaderValue>,
}

#[derive(FromRow)]
struct CachedIndex {
    document_json: String,
    etag: Option<String>,
    last_modified: Option<String>,
    fresh: i64,
    fresh_seconds: f64,
    stale_seconds: f64,
}

/// How long a document answered stale-while-revalidating counts as fresh for
/// what is built from it (prepared bodies), so a large document is rebuilt at
/// most this often while its refresh runs.
const STALE_SERVE_FOR: Duration = Duration::from_secs(5);

/// How long a request waits for a slow upstream before it gets the stale copy
/// (with `stale_on_error`) of a document too old for the revalidation window.
const STALE_PATIENCE: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(3) };

/// Answers with an expired document or what `refresh` makes of it: at once
/// within the revalidation window; past it once the upstream has answered, or
/// after [`STALE_PATIENCE`] while the refresh goes on in the background.
async fn answer_expired(
    state: &AppState, metric: (&'static str, &'static str), key: &str, document: String, stale_seconds: f64, policy: &CachePolicy,
    refresh: impl std::future::Future<Output = Result<(String, Duration), StatusCode>> + Send + 'static,
) -> Result<(String, Duration), StatusCode> {
    let at_once = within_revalidate_window(stale_seconds, policy);
    if !at_once && !policy.stale_on_error {
        return refresh.await;
    }
    // One request finding the upstream silent is enough: an install asks for
    // documents level by level and would wait on each level.
    let at_once = at_once || state.is_silent(metric.0);
    let answer = match state.start_refresh(key) {
        Some(guard) => {
            let key = key.to_owned();
            let task = tokio::spawn(async move {
                let _guard = guard;
                let result = refresh.await;
                if let Err(status) = &result {
                    tracing::warn!(%status, key, "revalidation of an expired document failed");
                }
                result
            });
            if at_once { None } else { tokio::time::timeout(STALE_PATIENCE, task).await.ok().and_then(Result::ok) }
        }
        None if at_once => None,
        // Waits for the running refresh; dropping this wait does not stop it.
        None => tokio::time::timeout(STALE_PATIENCE, refresh).await.ok(),
    };
    answer.unwrap_or_else(|| {
        if !at_once {
            state.note_silent(metric.0);
        }
        record_cache(metric.0, metric.1, CacheResult::StaleRevalidating);
        Ok((document, STALE_SERVE_FOR))
    })
}

/// Whether a row `stale_seconds` past its TTL may be answered at once while it
/// is revalidated in the background.
fn within_revalidate_window(stale_seconds: f64, policy: &CachePolicy) -> bool {
    policy.stale_while_revalidate_seconds > 0 && stale_seconds <= policy.stale_while_revalidate_seconds as f64
}

/// SQL columns that say whether a cache row is fresh, for how much longer, or
/// how long ago it expired.
const FRESHNESS_COLUMNS: &str = "CASE WHEN expires_at > strftime('%Y-%m-%dT%H:%M:%fZ','now') THEN 1 ELSE 0 END AS fresh, \
     CASE WHEN julianday(expires_at) > julianday('now') THEN (julianday(expires_at) - julianday('now')) * 86400.0 ELSE 0.0 END AS fresh_seconds, \
     CASE WHEN julianday('now') > julianday(expires_at) THEN (julianday('now') - julianday(expires_at)) * 86400.0 ELSE 0.0 END AS stale_seconds";

/// Returns the cached document when fresh; otherwise revalidates it with the
/// stored `ETag` / `Last-Modified`, serving the stale copy on upstream failure
/// when the policy allows. `accept_body` turns a fresh upstream body into the
/// stored text, or rejects it with `None` (answered as `502`). Concurrent
/// misses for one key are coalesced.
pub(crate) async fn load_index(
    state: &AppState,
    cache: &IndexCache,
    accept_body: impl Fn(&[u8]) -> Option<String> + Send + 'static,
) -> Result<String, StatusCode> {
    load_index_fresh(state, cache, accept_body).await.map(|(document, _)| document)
}

/// [`load_index`] that also says how long the document stays fresh (zero for
/// a stale copy served after an upstream failure).
pub(crate) async fn load_index_fresh(
    state: &AppState,
    cache: &IndexCache,
    accept_body: impl Fn(&[u8]) -> Option<String> + Send + 'static,
) -> Result<(String, Duration), StatusCode> {
    // Without the per-key lock, which a revalidation holds while it waits for the upstream.
    if let Some(cached) = read_index_row(state, cache).await? {
        if cached.fresh == 1 {
            record_cache(cache.format, "index", CacheResult::Hit);
            return Ok((cached.document_json, Duration::from_secs_f64(cached.fresh_seconds)));
        }
        let key = format!("{}:index:{}:{}", cache.format, cache.repository_id, cache.key);
        let refresh = {
            let (state, cache) = (state.clone(), cache.clone());
            async move { revalidate_index(&state, &cache, accept_body).await }
        };
        return answer_expired(state, (cache.format, "index"), &key, cached.document_json, cached.stale_seconds, &cache.policy, refresh).await;
    }
    revalidate_index(state, cache, accept_body).await
}

async fn read_index_row(state: &AppState, cache: &IndexCache) -> Result<Option<CachedIndex>, StatusCode> {
    sqlx::query_as::<_, CachedIndex>(&format!(
        "SELECT document_json, etag, last_modified, {FRESHNESS_COLUMNS} FROM {} WHERE repository_id = $1 AND {} = $2",
        cache.table, cache.key_column
    ))
    .bind(&cache.repository_id).bind(&cache.key)
    .fetch_optional(&state.db).await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The document after revalidating it upstream if it is not fresh, coalesced
/// per key: whoever waited for the lock finds the refreshed row.
async fn revalidate_index(
    state: &AppState,
    cache: &IndexCache,
    accept_body: impl Fn(&[u8]) -> Option<String>,
) -> Result<(String, Duration), StatusCode> {
    let IndexCache { format, table, key_column, ref repository_id, ref key, ref url, accept, policy, ref auth } = *cache;
    let lock = state.cache_lock(&format!("{format}:index:{repository_id}:{key}"));
    let _guard = lock.lock().await;
    let cached = read_index_row(state, cache).await?;
    if let Some(cached) = cached.as_ref().filter(|cached| cached.fresh == 1) {
        record_cache(format, "index", CacheResult::Hit);
        return Ok((cached.document_json.clone(), Duration::from_secs_f64(cached.fresh_seconds)));
    }

    let etag = cached.as_ref().and_then(|cached| cached.etag.clone());
    let last_modified = cached.as_ref().and_then(|cached| cached.last_modified.clone());
    let build = || {
        let mut request = with_auth(state.http.get(url.clone()), auth.as_ref());
        if let Some(accept) = accept {
            request = request.header(header::ACCEPT, accept);
        }
        if let Some(etag) = &etag {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        if let Some(last_modified) = &last_modified {
            request = request.header(header::IF_MODIFIED_SINCE, last_modified);
        }
        request
    };
    let stale = |cached: Option<CachedIndex>, status: StatusCode| match cached {
        Some(cached) if policy.stale_on_error => {
            record_cache(format, "index", CacheResult::Stale);
            Ok((cached.document_json, Duration::ZERO))
        }
        _ => Err(status),
    };
    let upstream = match fetch_document(state, url, build, policy.metadata_max_bytes()).await {
        Ok(upstream) => upstream,
        Err(error) => {
            tracing::warn!(%error, format, key, "index upstream request failed");
            let status = match error {
                UpstreamError::CircuitOpen => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::BAD_GATEWAY,
            };
            return stale(cached, status);
        }
    };
    let expires = policy.expires_modifier();
    let fresh_for = Duration::from_secs(policy.metadata_ttl_seconds);
    match upstream.status {
        StatusCode::NOT_MODIFIED => {
            let Some(cached) = cached else { return Err(StatusCode::BAD_GATEWAY) };
            let stored = sqlx::query(&format!(
                "UPDATE {table} SET expires_at = strftime('%Y-%m-%dT%H:%M:%fZ','now', $1), \
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE repository_id = $2 AND {key_column} = $3"
            ))
            .bind(&expires).bind(repository_id).bind(key)
            .execute(&state.db).await;
            warn_unstored(stored, key);
            record_cache(format, "index", CacheResult::Revalidated);
            return Ok((cached.document_json, fresh_for));
        }
        StatusCode::NOT_FOUND | StatusCode::GONE => return Err(StatusCode::NOT_FOUND),
        status if status.is_server_error() => return stale(cached, StatusCode::BAD_GATEWAY),
        status if !status.is_success() => return Err(StatusCode::BAD_GATEWAY),
        _ => {}
    }
    let header_value = |name| upstream.headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let etag = header_value(header::ETAG);
    let last_modified = header_value(header::LAST_MODIFIED);
    let body = upstream.body?;
    let document = accept_body(&body).ok_or_else(|| {
        tracing::warn!(format, key, "upstream index document has an unexpected format");
        StatusCode::BAD_GATEWAY
    })?;
    let stored = sqlx::query(&format!(
        "INSERT INTO {table} (repository_id, {key_column}, document_json, etag, last_modified, expires_at) \
         VALUES ($1, $2, $3, $4, $5, strftime('%Y-%m-%dT%H:%M:%fZ','now', $6)) \
         ON CONFLICT(repository_id, {key_column}) DO UPDATE SET document_json = excluded.document_json, \
         etag = excluded.etag, last_modified = excluded.last_modified, expires_at = excluded.expires_at, \
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')"
    ))
    .bind(repository_id).bind(key).bind(&document).bind(etag).bind(last_modified).bind(&expires)
    .execute(&state.db).await;
    warn_unstored(stored, key);
    record_cache(format, "index", CacheResult::Miss);
    Ok((document, fresh_for))
}

/// Registry APIs answer a download with one redirect to their CDN.
const MAX_DOWNLOAD_REDIRECTS: usize = 3;

/// Downloads `target` through the resilience layer into blob storage and
/// returns the blob with the upstream `Content-Type`. With `expected_sha256`
/// a download whose digest differs is refused; its blob stays unreferenced,
/// so GC reclaims it. Upstream `404`/`410` become `404`, so clients that try
/// several proxies move on.
pub(crate) async fn fetch_to_blob(
    state: &AppState,
    target: &reqwest::Url,
    expected_sha256: Option<&str>,
    auth: Option<HeaderValue>,
) -> Result<(crate::storage::BlobMetadata, Option<String>), Response<Body>> {
    // Redirects are followed only for downloads checked against a published
    // digest (a registry API that sends to its CDN): what arrives is verified,
    // every hop is HTTPS through the same address policy, and credentials do
    // not follow to another origin.
    let (mut url, mut auth) = (target.clone(), auth);
    let mut hops = 0;
    let upstream = loop {
        let upstream = match state.upstream.execute(&url, || with_auth(state.http.get(url.clone()), auth.as_ref())).await {
            Ok(upstream) => upstream,
            Err(UpstreamError::CircuitOpen) => {
                return Err(response(StatusCode::SERVICE_UNAVAILABLE, "upstream temporarily unavailable"));
            }
            Err(error) => {
                tracing::warn!(%error, %url, "upstream download failed");
                return Err(response(StatusCode::BAD_GATEWAY, "upstream unavailable"));
            }
        };
        if !upstream.status().is_redirection() || expected_sha256.is_none() || hops == MAX_DOWNLOAD_REDIRECTS {
            break upstream;
        }
        let next = upstream
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|location| url.join(location).ok())
            .filter(|next| next.scheme() == "https" && next.username().is_empty() && next.password().is_none());
        let Some(next) = next else {
            tracing::warn!(%url, "upstream redirect without an HTTPS location");
            return Err(response(StatusCode::BAD_GATEWAY, "upstream redirect is not allowed"));
        };
        if next.origin() != url.origin() {
            auth = None;
        }
        url = next;
        hops += 1;
    };
    match upstream.status() {
        StatusCode::NOT_FOUND | StatusCode::GONE => return Err(response(StatusCode::NOT_FOUND, "not found upstream")),
        status if !status.is_success() => return Err(response(StatusCode::BAD_GATEWAY, "upstream returned an error")),
        _ => {}
    }
    let content_type = upstream.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let reader = StreamReader::new(resumable_body(state, url, auth, upstream).boxed());
    let blob = match state.storage.put(reader, content_type.as_deref()).await {
        Ok(blob) => blob,
        Err(StorageError::Io(_)) => return Err(response(StatusCode::BAD_GATEWAY, "upstream download was interrupted")),
        Err(error) => {
            tracing::error!(%error, url = %target, "failed to store upstream download");
            return Err(response(StatusCode::INTERNAL_SERVER_ERROR, "storage failed"));
        }
    };
    if let Some(expected) = expected_sha256
        && !expected.eq_ignore_ascii_case(&blob.digest)
    {
        tracing::error!(url = %target, expected, actual = %blob.digest, "upstream download does not match its published SHA-256");
        return Err(response(StatusCode::BAD_GATEWAY, "upstream download does not match the published checksum"));
    }
    Ok((blob, content_type))
}

/// How often in a row a download is continued without getting [`RESUME_PROGRESS`]
/// more bytes; a download that moves on starts counting (and waiting) anew.
const MAX_RESUMES: u32 = 5;
const RESUME_PROGRESS: u64 = 1024 * 1024;

/// How long an upstream body may stay silent before it counts as broken.
const DOWNLOAD_IDLE: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(15) };

/// The body of a download, continued with a `Range` request when it breaks or
/// goes silent: the client already has the first bytes, and npm does not retry
/// a response cut short. Only for a body with a strong `ETag` (sent as
/// `If-Range`, so parts of two different files are never joined) and a known
/// length (absent when reqwest decoded the body, whose offsets then differ).
fn resumable_body(
    state: &AppState, url: reqwest::Url, auth: Option<HeaderValue>, answer: reqwest::Response,
) -> impl futures_util::Stream<Item = io::Result<Bytes>> + Send + 'static {
    let text = |name| answer.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let length = text(header::CONTENT_LENGTH).and_then(|v| v.parse::<u64>().ok());
    let source = text(header::ETAG).filter(|etag| etag.starts_with('"')).zip(length);
    let context = Arc::new((state.clone(), url, auth, source));
    futures_util::stream::try_unfold((answer.bytes_stream().boxed(), 0u64, 0u32, 0u64), move |(mut body, at, mut resumes, mut resumed_at)| {
        let context = context.clone();
        async move {
            let (state, url, auth, source) = &*context;
            let Some((etag, length)) = source else {
                return Ok(body.try_next().await.map_err(io::Error::other)?.map(|chunk| (chunk, (body, at, resumes, resumed_at))));
            };
            loop {
                let mut error = match tokio::time::timeout(DOWNLOAD_IDLE, body.try_next()).await {
                    Ok(Ok(Some(chunk))) => {
                        let at = at + chunk.len() as u64;
                        return Ok(Some((chunk, (body, at, resumes, resumed_at))));
                    }
                    Ok(Ok(None)) => return Ok(None),
                    Ok(Err(error)) => io::Error::other(error),
                    Err(_) => io::Error::new(io::ErrorKind::TimedOut, "upstream stopped sending"),
                };
                if at >= *length {
                    return Ok(None);
                }
                if at - resumed_at >= RESUME_PROGRESS {
                    resumes = 0;
                }
                resumed_at = at;
                body = loop {
                    if resumes == MAX_RESUMES {
                        return Err(error);
                    }
                    // 1, 2, 4, 8, 16 s by default: outlasts an open circuit (30 s).
                    tokio::time::sleep(Duration::from_millis(state.config.upstream_retry_base_ms * 10) * (1 << resumes)).await;
                    resumes += 1;
                    tracing::warn!(%error, %url, at, "upstream download broke, continuing it");
                    let request = || with_auth(state.http.get(url.clone()), auth.as_ref())
                        .header(header::RANGE, format!("bytes={at}-"))
                        .header(header::IF_RANGE, etag);
                    match state.upstream.execute(url, request).await {
                        Ok(rest) => {
                            let range = rest.headers().get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok());
                            if rest.status() != StatusCode::PARTIAL_CONTENT || range != Some(&format!("bytes {at}-{}/{length}", length - 1)) {
                                return Err(error); // the file changed, or the upstream has no ranges
                            }
                            break rest.bytes_stream().boxed();
                        }
                        Err(failure) => error = io::Error::other(failure.to_string()),
                    }
                };
            }
        }
    })
}

fn with_auth(request: reqwest::RequestBuilder, auth: Option<&HeaderValue>) -> reqwest::RequestBuilder {
    match auth {
        Some(auth) => request.header(header::AUTHORIZATION, auth.clone()),
        None => request,
    }
}

/// The origin clients should use in the links Vectra hands out (tarballs,
/// files, the Cargo `dl` and `api` URLs): `VECTRA_PUBLIC_URL` when set,
/// otherwise built from the request. Reverse proxies terminate TLS and may
/// rewrite the host, so `X-Forwarded-Proto` and `X-Forwarded-Host` are honoured.
/// They are taken from any client: they only shape the links in that client's
/// own response.
pub(crate) fn request_base(state: &AppState, headers: &HeaderMap) -> String {
    base_url(state.config.public_url.as_deref(), state.config.port, headers)
}

fn base_url(public_url: Option<&str>, port: u16, headers: &HeaderMap) -> String {
    if let Some(public_url) = public_url {
        return public_url.to_owned();
    }
    let first = |name: &str| {
        headers.get(name).and_then(|v| v.to_str().ok())
            .map(|v| v.split(',').next().unwrap_or(v).trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let scheme = first("x-forwarded-proto").filter(|v| v == "http" || v == "https").unwrap_or_else(|| "http".to_owned());
    match first("x-forwarded-host").or_else(|| first(header::HOST.as_str())) {
        Some(host) => format!("{scheme}://{host}"),
        None => format!("{scheme}://localhost:{port}"),
    }
}


async fn serve_tarball(
    state: &AppState, repo: &RepositoryRecord, settings: &RepositorySettings,
    package: &str, filename: &str, method: &Method, variant: MetadataVariant,
) -> Response<Body> {
    if filename.is_empty() || filename.contains('/') || filename.contains('\\') || filename == "." || filename == ".." {
        return response(StatusCode::BAD_REQUEST, "invalid tarball filename");
    }
    let key = format!("npm:tarball:{}:{}:{}", repo.id, package, filename);
    let lock = state.cache_lock(&key);
    let guard = lock.lock_owned().await;
    let cached = sqlx::query_as::<_, CachedTarball>(
        "SELECT digest, content_type FROM npm_tarball_cache WHERE repository_id = $1 AND package_name = $2 AND filename = $3"
    ).bind(&repo.id).bind(package).bind(filename).fetch_optional(&state.db).await;
    if let Ok(Some(cached)) = cached
        && let Ok((metadata, file)) = state.storage.open(&cached.digest).await
    {
        record_cache("npm", "tarball", CacheResult::Hit);
        return blob_response(file, metadata.size, cached.content_type.as_deref(), method);
    }

    let failed = |error: UpstreamError| match error {
        UpstreamError::CircuitOpen => response(StatusCode::SERVICE_UNAVAILABLE, "tarball upstream temporarily unavailable"),
        error => {
            tracing::warn!(%error, "npm tarball upstream request failed");
            response(StatusCode::BAD_GATEWAY, "tarball upstream unavailable")
        }
    };
    // `npm ci` asks for tarballs only: loading the package document (`next`: 32 MB)
    // just to learn a URL that nearly always has the standard form is the slow part.
    // A release age needs the document, which says whether the version is held back.
    let direct = if settings.min_release_age.is_none() {
        match fetch_standard_tarball(state, settings, package, filename).await {
            Ok(found) => found,
            Err(error) => return failed(error),
        }
    } else {
        None
    };
    let mut checksum = None;
    let (target, upstream_response) = match direct {
        Some(found) => found,
        None => {
            // A held-back version is not in the filtered document, so its tarball is
            // not fetched (one already cached is served above, as in Verdaccio).
            let variant = if settings.min_release_age.is_some() { MetadataVariant::Full } else { variant };
            let loaded = match load_metadata(state, repo, settings, package, variant, true).await {
                Ok((value, _)) => apply_release_age(state, settings, package, value).await,
                Err(status) => Err(status),
            };
            let raw = match loaded {
                Ok(value) => value,
                Err(status) => return response(status, "unable to load package metadata"),
            };
            let url = match find_tarball(&raw, filename) {
                Ok(Some((url, published))) => { checksum = published; url }
                Ok(None) => return response(StatusCode::NOT_FOUND, "tarball not found in package metadata"),
                Err(_) => return response(StatusCode::BAD_GATEWAY, "invalid package metadata"),
            };
            let target = match reqwest::Url::parse(&url) { Ok(v) => v, Err(_) => return response(StatusCode::BAD_GATEWAY, "invalid upstream tarball URL") };
            if !tarball_url_allowed(&settings.upstream, &target) {
                return response(StatusCode::BAD_GATEWAY, "upstream tarball host is not allowed");
            }
            let auth = settings.rules.credentials(&settings.upstream, &target);
            match state.upstream.execute(&target, || with_auth(state.http.get(target.clone()), auth.as_ref())).await {
                Ok(value) => (target, value),
                Err(error) => return failed(error),
            }
        }
    };
    if !upstream_response.status().is_success() { return response(StatusCode::BAD_GATEWAY, "tarball upstream returned an error"); }
    let content_type = upstream_response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let content_length = upstream_response.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    let auth = settings.rules.credentials(&settings.upstream, &target);
    let body = resumable_body(state, target.clone(), auth, upstream_response).boxed();
    if *method == Method::GET && !state.storage.has_room(content_length.unwrap_or(0)) {
        tracing::warn!(package, filename, "disk almost full: passing a tarball through without caching it");
        record_cache("npm", "tarball", CacheResult::Miss);
        return cold_tarball_response(Body::from_stream(body), content_length, content_type.as_deref());
    }
    let hashes = Arc::new(StdMutex::new((sha2::Sha512::new(), sha1::Sha1::new())));
    let hashing = hashes.clone();
    let mut reader = StreamReader::new(body.inspect_ok(move |chunk| {
        let mut hashes = hashing.lock().unwrap_or_else(|e| e.into_inner());
        hashes.0.update(chunk);
        hashes.1.update(chunk);
    }));
    let entry = CachedTarballEntry {
        repository_id: repo.id.clone(), package: package.to_owned(), filename: filename.to_owned(),
        upstream_url: target.to_string(), content_type: content_type.clone(), hashes,
    };
    let published = {
        let (state, settings, package, filename) = (state.clone(), settings.clone(), package.to_owned(), filename.to_owned());
        async move {
            match checksum {
                Some(checksum) => Some(checksum),
                None => published_checksum(&state, &settings, &package, &filename).await,
            }
        }
    };
    if *method == Method::HEAD {
        let (blob, published) = tokio::join!(state.storage.put(reader, content_type.as_deref()), published);
        let blob = match blob {
            Ok(v) => v,
            Err(StorageError::Io(_)) => return response(StatusCode::BAD_GATEWAY, "tarball stream failed"),
            Err(error) => { tracing::error!(%error, "failed to store npm tarball"); return response(StatusCode::INTERNAL_SERVER_ERROR, "tarball storage failed"); }
        };
        if let Err(status) = entry.save(state, &blob.digest, published).await {
            return response(status, "tarball could not be cached");
        }
        record_cache("npm", "tarball", CacheResult::Miss);
        return blob_response_body(Body::empty(), blob.size, content_type.as_deref());
    }

    let (file_tx, file_rx) = tokio::sync::oneshot::channel();
    let (progress_tx, progress_rx) = tokio::sync::watch::channel(crate::storage::TeeProgress::default());
    let tee = crate::storage::Tee { file: file_tx, progress: progress_tx };
    let state_for_store = state.clone();
    let content_type_owned = content_type.clone();
    tokio::spawn(async move {
        // The lock is held while storing at upstream speed, not at the client's.
        let _guard = guard;
        let stored = state_for_store.storage.put_with_tee(&mut reader, content_type_owned.as_deref(), Some(tee));
        let (result, published) = tokio::join!(stored, published);
        match result {
            // The client has every byte already: a file that is not cached (`save`
            // logs why) only costs the next request a miss.
            Ok(blob) => { let _ = entry.save(&state_for_store, &blob.digest, published).await; }
            Err(error) => {
                // A failure before the last byte ends the client's stream with
                // an error; one after it (fsync, publish) only costs the cache.
                tracing::error!(%error, "failed to store npm tarball");
            }
        }
    });
    let Ok(file) = file_rx.await else {
        // The temporary file could not be created or opened; the task logged why.
        return response(StatusCode::INTERNAL_SERVER_ERROR, "tarball storage failed");
    };
    record_cache("npm", "tarball", CacheResult::Miss);
    cold_tarball_response(Body::from_stream(crate::storage::follow(file, progress_rx)), content_length, content_type.as_deref())
}

fn cold_tarball_response(body: Body, content_length: Option<u64>, content_type: Option<&str>) -> Response<Body> {
    let mut builder = Response::builder().status(StatusCode::OK)
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable");
    if let Some(len) = content_length { builder = builder.header(header::CONTENT_LENGTH, len.to_string()); }
    if let Some(value) = content_type.and_then(|v| HeaderValue::from_str(v).ok()) {
        builder = builder.header(header::CONTENT_TYPE, value);
    }
    builder.body(body).unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// Where npm registries keep `filename`: `<upstream>/<package>/-/<filename>`.
/// `None` for names the standard form does not cover. Only plain characters
/// pass, so an escaped `../` cannot reach another (perhaps excluded) package.
fn standard_tarball_url(upstream: &reqwest::Url, package: &str, filename: &str) -> Option<reqwest::Url> {
    let leaf = package.rsplit('/').next()?;
    filename.strip_prefix(leaf)?.strip_prefix('-')?.strip_suffix(".tgz")?;
    let plain = |text: &str, extra: &str| text.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
    if !plain(package, "@/._-~") || !plain(filename, "._-~+") {
        return None;
    }
    upstream.join(&format!("{package}/-/{filename}")).ok().filter(|url| url.origin() == upstream.origin())
}

/// Requests the tarball at its standard URL. `None` when the upstream does not
/// have it there (or answers a web page), so the package document decides.
async fn fetch_standard_tarball(
    state: &AppState, settings: &RepositorySettings, package: &str, filename: &str,
) -> Result<Option<(reqwest::Url, reqwest::Response)>, UpstreamError> {
    let Some(url) = standard_tarball_url(&settings.upstream, package, filename) else { return Ok(None) };
    let auth = settings.rules.credentials(&settings.upstream, &url);
    let answer = state.upstream.execute(&url, || with_auth(state.http.get(url.clone()), auth.as_ref())).await?;
    let html = answer.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/html"));
    Ok((answer.status().is_success() && !html).then_some((url, answer)))
}

fn tarball_url_allowed(upstream: &reqwest::Url, target: &reqwest::Url) -> bool {
    target.scheme() == "https"
        && target.host_str() == upstream.host_str()
        && target.port_or_known_default() == upstream.port_or_known_default()
        && target.username().is_empty()
        && target.password().is_none()
}

/// A published checksum: 64 bytes of SHA-512 or 20 of SHA-1.
type Checksum = Vec<u8>;

/// The strongest checksum in a version's `dist`: `integrity`, else `shasum`.
fn dist_checksum(dist: &Value) -> Option<Checksum> {
    use base64::Engine;
    let integrity = dist.get("integrity").and_then(Value::as_str).unwrap_or_default();
    let of = |algorithm: &str, length: usize| {
        integrity.split_whitespace()
            .filter_map(|entry| entry.strip_prefix(algorithm)?.split('?').next())
            .find_map(|value| base64::engine::general_purpose::STANDARD.decode(value).ok().filter(|sum| sum.len() == length))
    };
    of("sha512-", 64).or_else(|| of("sha1-", 20))
        .or_else(|| hex::decode(dist.get("shasum")?.as_str()?).ok().filter(|sum| sum.len() == 20))
}

/// The checksum of `filename` from its version's own document (a few KB),
/// `None` when the upstream does not offer one: the file is then cached unchecked.
async fn published_checksum(state: &AppState, settings: &RepositorySettings, package: &str, filename: &str) -> Option<Checksum> {
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    #[derive(Deserialize)]
    struct Version { dist: Value }
    // Only names that passed the checks there are asked for.
    standard_tarball_url(&settings.upstream, package, filename)?;
    let version = filename.strip_prefix(package.rsplit('/').next()?)?.strip_prefix('-')?.strip_suffix(".tgz")?;
    let url = settings.upstream.join(&format!("{}/{version}", package.replace('/', "%2F"))).ok()?;
    let auth = settings.rules.credentials(&settings.upstream, &url);
    let answer = fetch_document(state, &url, || with_auth(state.http.get(url.clone()), auth.as_ref()), MAX_BYTES).await.ok()?;
    let dist = serde_json::from_slice::<Version>(&answer.body.ok()?).ok()?.dist;
    let same_file = tarball_filename(dist.get("tarball")?.as_str()?)? == filename;
    same_file.then(|| dist_checksum(&dist)).flatten()
}

/// A downloaded tarball about to enter the cache.
struct CachedTarballEntry {
    repository_id: String,
    package: String,
    filename: String,
    upstream_url: String,
    content_type: Option<String>,
    /// Fed while the file was stored.
    hashes: Arc<StdMutex<(sha2::Sha512, sha1::Sha1)>>,
}

impl CachedTarballEntry {
    /// Adds the stored blob to the cache unless its bytes are not the published
    /// ones: it would fail npm's integrity check on every install. The blob then
    /// stays unreferenced for GC and the next request fetches it again.
    async fn save(&self, state: &AppState, digest: &str, published: Option<Checksum>) -> Result<(), StatusCode> {
        let (sha512, sha1) = self.hashes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let actual = match &published {
            Some(sum) if sum.len() == 64 => sha512.finalize().to_vec(),
            _ => sha1.finalize().to_vec(),
        };
        if published.is_some_and(|published| published != actual) {
            tracing::error!(url = %self.upstream_url, "npm tarball does not match its published checksum; not cached");
            return Err(StatusCode::BAD_GATEWAY);
        }
        if let Err(error) = sqlx::query("INSERT INTO npm_tarball_cache(repository_id, package_name, filename, digest, upstream_url, content_type) VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT(repository_id, package_name, filename) DO UPDATE SET digest=excluded.digest, upstream_url=excluded.upstream_url, content_type=excluded.content_type")
            .bind(&self.repository_id).bind(&self.package).bind(&self.filename).bind(digest).bind(&self.upstream_url).bind(&self.content_type).execute(&state.db).await {
            tracing::error!(%error, "failed to persist npm tarball cache entry");
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        if let Err(error) = state.storage.add_reference(digest, "npm_tarball", &format!("{}:{}:{}", self.repository_id, self.package, self.filename)).await {
            tracing::error!(%error, "failed to add npm tarball blob reference");
        }
        Ok(())
    }
}

/// The upstream URL and checksum of `filename` in a package document.
/// Deserializes only `versions.*.dist`, skipping everything else: a full DOM of
/// a large package (`next`: 32 MB) costs several hundred MB on every cold tarball.
fn find_tarball(raw: &str, filename: &str) -> Result<Option<(String, Option<Checksum>)>, serde_json::Error> {
    #[derive(Deserialize)]
    struct Document { #[serde(default)] versions: HashMap<String, Version> }
    #[derive(Deserialize)]
    struct Version { #[serde(default)] dist: Option<Value> }
    let document: Document = serde_json::from_str(raw)?;
    Ok(document.versions.into_values().find_map(|version| {
        let dist = version.dist?;
        let url = dist.get("tarball")?.as_str()?.to_owned();
        (tarball_filename(&url)? == filename).then(|| (url, dist_checksum(&dist)))
    }))
}

pub(crate) fn blob_response(blob: crate::storage::BlobBody, size: i64, content_type: Option<&str>, method: &Method) -> Response<Body> {
    use crate::storage::BlobBody;
    let file = match blob {
        BlobBody::File(file) => file,
        // A signed URL expires, so the redirect itself must not be cached.
        BlobBody::Redirect(url) => {
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, url)
                .header(header::CACHE_CONTROL, "no-store")
                .body(Body::empty())
                .unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"));
        }
        BlobBody::Stream(stream) => {
            let body = if *method == Method::HEAD || size == 0 { Body::empty() } else { Body::from_stream(stream) };
            return blob_response_body(body, size, content_type);
        }
    };
    let mut builder = Response::builder().status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable");
    if let Some(value) = content_type && let Ok(value) = HeaderValue::from_str(value) { builder = builder.header(header::CONTENT_TYPE, value); }
    let body = if *method == Method::HEAD || size == 0 {
        Body::empty()
    } else {
        // One trip to the blocking pool per response maps the whole file (prefaulted), then
        // hyper writes straight from the page cache. Reading it in chunks cost a pool round
        // trip, a buffer and an extra copy per chunk: about half the server's system time.
        Body::from_stream(futures_util::stream::once(async move {
            let file = file.into_std().await;
            tokio::task::spawn_blocking(move || {
                // SAFETY: blobs are immutable once published (written to a temporary file,
                // then hard-linked) and only ever unlinked, which leaves a mapping intact.
                // ponytail: something truncating a blob file in place would SIGBUS the server.
                let map = unsafe { memmap2::MmapOptions::new().populate().map(&file) }?;
                Ok::<_, io::Error>(axum::body::Bytes::from_owner(map))
            })
            .await
            .map_err(io::Error::other)?
        }))
    };
    builder.body(body).unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

fn blob_response_body(body: Body, size: i64, content_type: Option<&str>) -> Response<Body> {
    let mut builder = Response::builder().status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, size.to_string())
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable");
    if let Some(value) = content_type && let Ok(value) = HeaderValue::from_str(value) { builder = builder.header(header::CONTENT_TYPE, value); }
    builder.body(body).unwrap_or_else(|_| response(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

pub(crate) fn response(status: StatusCode, message: impl Into<String>) -> Response<Body> {
    Response::builder().status(status).header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(message.into())).unwrap_or_else(|_| Response::new(Body::empty()))
}

fn percent_decode_simple(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = (bytes[i + 1] as char).to_digit(16);
            let l = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_owned())
}

pub(crate) fn decode_package_name(raw: &str) -> Option<String> {
    let decoded = raw.replace("%40", "@").replace("%2f", "/").replace("%2F", "/")
        .replace("%2e", ".").replace("%2E", ".");
    if decoded.is_empty() || decoded.starts_with('/') || decoded.split('/').any(|p| p.is_empty() || p == "." || p == "..") { return None; }
    Some(decoded)
}

pub(crate) fn encode_package_name(package: &str) -> String { package.replace('/', "%2F") }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_base_prefers_the_public_url_then_forwarded_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "10.0.0.5:8080".parse().unwrap());
        assert_eq!(base_url(None, 8080, &headers), "http://10.0.0.5:8080");
        headers.insert("x-forwarded-proto", "https, http".parse().unwrap());
        headers.insert("x-forwarded-host", "vectra.example.com".parse().unwrap());
        assert_eq!(base_url(None, 8080, &headers), "https://vectra.example.com");
        assert_eq!(base_url(Some("https://registry.example.com"), 8080, &headers), "https://registry.example.com");
        assert_eq!(base_url(None, 9000, &HeaderMap::new()), "http://localhost:9000");
    }

    #[tokio::test]
    async fn prepared_documents_are_sent_gzipped_and_kept_while_fresh() {
        use http_body_util::BodyExt;
        use std::io::Read;
        let with = |name: header::HeaderName, value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(name, value.parse().unwrap());
            headers
        };
        assert!(accepts_gzip(&with(header::ACCEPT_ENCODING, "gzip, deflate, br")));
        assert!(accepts_gzip(&with(header::ACCEPT_ENCODING, "br;q=1.0, GZIP;q=0.5")));
        assert!(!accepts_gzip(&with(header::ACCEPT_ENCODING, "gzip;q=0, br")));
        assert!(!accepts_gzip(&with(header::ACCEPT_ENCODING, "identity")));

        let raw = r#"{"name":"demo","versions":{"1.0.0":{"dist":{"tarball":"https://registry.npmjs.org/demo/-/demo-1.0.0.tgz"}}}}"#;
        let document = PreparedDocument::from_body(npm_document_body(raw, "demo", "http://vectra:8080/npm").unwrap(), Duration::from_secs(60)).unwrap();
        let identity = String::from_utf8(document.body.to_vec()).unwrap();
        assert!(identity.contains("http://vectra:8080/npm/demo/-/demo-1.0.0.tgz"), "{identity}");

        let response = prepared_response(&with(header::ACCEPT_ENCODING, "gzip"), &Method::GET, "application/json", &document, 60);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "Accept, Accept-Encoding");
        let gzip_tag = response.headers()[header::ETAG].to_str().unwrap().to_owned();
        let compressed = response.into_body().collect().await.unwrap().to_bytes();
        let mut decoded = String::new();
        flate2::read::GzDecoder::new(&compressed[..]).read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, identity);

        let plain = prepared_response(&HeaderMap::new(), &Method::GET, "application/json", &document, 60);
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        let identity_tag = plain.headers()[header::ETAG].to_str().unwrap().to_owned();
        assert_ne!(identity_tag, gzip_tag, "each encoding has its own strong ETag");
        for tag in [&identity_tag, &gzip_tag] {
            let revalidate = prepared_response(&with(header::IF_NONE_MATCH, tag), &Method::GET, "application/json", &document, 60);
            assert_eq!(revalidate.status(), StatusCode::NOT_MODIFIED);
        }

        let cache = PreparedCache::with_budget(300);
        let sized = |bytes: usize, fresh_for: Duration| Arc::new(PreparedDocument {
            body: vec![0; bytes].into(), gzip: Bytes::new(), digest: String::new(), fresh_until: Instant::now() + fresh_for,
        });
        let third = 100;
        for key in ["a", "b", "c"] {
            cache.insert(key.to_owned(), sized(third, Duration::from_secs(60)));
        }
        cache.insert("d".to_owned(), sized(third, Duration::from_secs(60)));
        assert!(cache.get("a").is_none(), "the oldest document makes room");
        assert!(cache.get("b").is_some() && cache.get("d").is_some());
        cache.insert("expired".to_owned(), sized(1, Duration::ZERO));
        assert!(cache.get("expired").is_none(), "documents are only served while fresh");
        cache.insert("huge".to_owned(), sized(301, Duration::from_secs(60)));
        assert!(cache.get("huge").is_none() && cache.get("d").is_some(), "an oversized document is not kept");
    }

    #[tokio::test]
    async fn upstream_bodies_are_gzip_decoded_and_capped_after_decoding() {
        use std::io::Write;
        let document = format!("{{\"padding\":\"{}\"}}", "0".repeat(100_000));
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(document.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < 1_000, "the fixture compresses well");

        let served = compressed.clone();
        let app = axum::Router::new().route("/doc", axum::routing::get(move |headers: HeaderMap| {
            let served = served.clone();
            async move {
                let asked = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
                assert!(asked.contains("gzip"), "metadata is requested compressed");
                ([(header::CONTENT_ENCODING, "gzip")], served)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/doc", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let body = read_capped(client.get(&url).send().await.unwrap(), 200_000).await.unwrap();
        assert_eq!(body, document.as_bytes());
        let capped = read_capped(client.get(&url).send().await.unwrap(), 50_000).await;
        assert_eq!(capped, Err(StatusCode::PAYLOAD_TOO_LARGE), "the limit counts decoded bytes");
    }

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
        let raw = r#"{"versions":{"1.0.0":{"dist":{"tarball":"https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz","shasum":"abc"}}},"other":"keep"}"#;
        let rewritten = rewrite_tarball_urls_in_json(raw, "pkg", "http://registry.example:8080/npm");
        let metadata: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(metadata["versions"]["1.0.0"]["dist"]["tarball"], "http://registry.example:8080/npm/pkg/-/pkg-1.0.0.tgz");
        assert_eq!(metadata["other"], "keep");
        assert_eq!(metadata["versions"]["1.0.0"]["dist"]["shasum"], "abc");

        let scoped = r#"{"versions":{"1.0.0":{"dist":{"tarball":"https://registry.npmjs.org/@scope/pkg/-/pkg-1.0.0.tgz"}}}}"#;
        let rewritten = rewrite_tarball_urls_in_json(scoped, "@scope/pkg", "http://registry.example:8080/npm/ns");
        let metadata: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(metadata["versions"]["1.0.0"]["dist"]["tarball"], "http://registry.example:8080/npm/ns/@scope%2Fpkg/-/pkg-1.0.0.tgz");
    }

    #[test]
    fn tarball_rewrite_takes_the_url_path_and_leaves_other_text_alone() {
        let raw = r#"{"description":"emoji \ud83d\ude00 and \"tarball\" in text","versions":{
            "1.0.0":{"dist":{"tarball" : "https:\/\/registry.npmjs.org\/pkg\/-\/pkg-1.0.0.tgz?sig=abc#frag"}},
            "2.0.0":{"dist":{"tarball":"not a url"}},
            "3.0.0":{"dist":{"tarball":""}},
            "4.0.0":{"dist":{"tarball":7}}}}"#;
        let rewritten = rewrite_tarball_urls_in_json(raw, "pkg", "http://vectra/npm");
        let before: Value = serde_json::from_str(raw).unwrap();
        let after: Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(after["versions"]["1.0.0"]["dist"]["tarball"], "http://vectra/npm/pkg/-/pkg-1.0.0.tgz");
        for version in ["2.0.0", "3.0.0", "4.0.0"] {
            assert_eq!(after["versions"][version], before["versions"][version], "{version}");
        }
        assert_eq!(after["description"], before["description"]);
        // The served URL and the upstream lookup agree on the file name.
        let upstream = before["versions"]["1.0.0"]["dist"]["tarball"].as_str().unwrap();
        assert_eq!(tarball_filename(upstream).as_deref(), Some("pkg-1.0.0.tgz"));
        assert_eq!(find_tarball(raw, "pkg-1.0.0.tgz").unwrap().map(|(url, _)| url).as_deref(), Some(upstream));
        assert_eq!(find_tarball(raw, "missing.tgz").unwrap(), None);
        assert!(find_tarball("not json", "pkg-1.0.0.tgz").is_err());
    }

    #[test]
    fn npm_document_body_rejects_invalid_json() {
        let result = npm_document_body("not json", "pkg", "http://localhost/npm");
        assert!(matches!(result, Err(status) if status == StatusCode::BAD_GATEWAY));
    }

    #[test]
    fn parses_cache_policy_and_defaults() {
        let settings = parse_settings(
            r#"{"cache":{"metadata_ttl_seconds":30,"metadata_max_bytes":2048,"client_max_age_seconds":5,"stale_on_error":false}}"#,
            false,
        )
        .expect("settings");
        assert_eq!(settings.upstream.as_str(), "https://registry.npmjs.org/");
        assert_eq!(settings.cache.metadata_ttl_seconds, 30);
        assert_eq!(settings.cache.metadata_max_bytes, 2048);
        assert_eq!(settings.cache.client_max_age_seconds, 5);
        assert!(!settings.cache.stale_on_error);
        assert_eq!(settings.cache.expires_modifier(), "+30 seconds");

        let defaults = parse_settings("{}", false).expect("defaults");
        assert_eq!(defaults.cache.metadata_ttl_seconds, 300);
        assert_eq!(defaults.cache.client_max_age_seconds, 60);
        assert!(defaults.cache.stale_on_error);
    }

    #[test]
    fn rejects_insecure_upstream() {
        assert!(parse_settings(r#"{"upstream":{"url":"http://registry.npmjs.org"}}"#, false).is_err());
        assert!(parse_settings(r#"{"upstream_url":"https://user:pass@registry.npmjs.org"}"#, false).is_err());
        assert!(parse_settings(r#"{"upstream":{"url":"https://10.0.0.5"}}"#, false).is_err());
        assert!(parse_settings(r#"{"upstream":{"url":"https://169.254.169.254"}}"#, false).is_err());
        assert!(parse_settings(r#"{"upstream":{"url":"https://10.0.0.5"}}"#, true).is_ok());
    }

    #[test]
    fn classifies_metadata_variants() {
        let mut headers = HeaderMap::new();
        assert_eq!(MetadataVariant::from_headers(&headers), MetadataVariant::Default);
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/vnd.npm.install-v1+json"));
        assert_eq!(MetadataVariant::from_headers(&headers), MetadataVariant::Abbreviated);
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        assert_eq!(MetadataVariant::from_headers(&headers), MetadataVariant::Full);
        headers.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        assert_eq!(MetadataVariant::from_headers(&headers), MetadataVariant::Default);
        assert_eq!(MetadataVariant::Abbreviated.content_type(), "application/vnd.npm.install-v1+json");
        assert_eq!(MetadataVariant::Full.content_type(), "application/json");
    }

    #[test]
    fn tarball_url_policy_checks_scheme_host_port_and_credentials() {
        let upstream = reqwest::Url::parse("https://registry.npmjs.org").expect("upstream");
        let allowed = |url: &str| tarball_url_allowed(&upstream, &reqwest::Url::parse(url).expect("url"));
        assert!(allowed("https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz"));
        assert!(!allowed("https://registry.npmjs.org:8443/pkg/-/pkg-1.0.0.tgz"));
        assert!(!allowed("http://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz"));
        assert!(!allowed("https://user@registry.npmjs.org/pkg/-/pkg-1.0.0.tgz"));
        assert!(!allowed("https://evil.example/pkg/-/pkg-1.0.0.tgz"));
    }

    #[test]
    fn splits_named_npm_routes_from_package_paths() {
        assert_eq!(split_named_route("grp/demo"), (Some("grp"), "demo"));
        assert_eq!(split_named_route("grp/@scope/name"), (Some("grp"), "@scope/name"));
        assert_eq!(split_named_route("grp/demo/-/demo-1.0.0.tgz"), (Some("grp"), "demo/-/demo-1.0.0.tgz"));
        assert_eq!(split_named_route("@scope/name"), (None, "@scope/name"));
        assert_eq!(split_named_route("demo/-/demo-1.0.0.tgz"), (None, "demo/-/demo-1.0.0.tgz"));
        assert_eq!(split_named_route("demo"), (None, "demo"));
    }

    #[test]
    fn merged_metadata_keeps_the_first_member_value() {
        let first = r#"{"name":"demo","versions":{"1.0.0":{"dist":{"tarball":"https://a/demo-1.0.0.tgz"}}},"dist-tags":{"latest":"1.0.0"}}"#;
        let second = r#"{"name":"demo","versions":{"1.0.0":{"dist":{"tarball":"https://b/demo-1.0.0.tgz"}},"2.0.0":{}},"dist-tags":{"latest":"2.0.0","next":"2.0.0"},"time":{"2.0.0":"2020-01-01"}}"#;
        let (raw, fresh_for) = merge_metadata(vec![
            (first.to_owned(), Duration::from_secs(30)),
            (second.to_owned(), Duration::from_secs(60)),
        ])
        .expect("merged");
        let document: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(document["versions"].as_object().unwrap().len(), 2);
        assert_eq!(document["versions"]["1.0.0"]["dist"]["tarball"], "https://a/demo-1.0.0.tgz");
        assert_eq!(document["dist-tags"]["latest"], "1.0.0");
        assert_eq!(document["dist-tags"]["next"], "2.0.0");
        assert_eq!(document["time"]["2.0.0"], "2020-01-01");
        assert_eq!(fresh_for, Duration::from_secs(30), "the shortest freshness wins");
    }

    #[tokio::test]
    async fn blob_response_serves_the_mapped_file_and_empty_files() {
        use http_body_util::BodyExt;
        let dir = tempfile::tempdir().unwrap();
        let content: Vec<u8> = (0..300_000).map(|i| (i % 253) as u8).collect();
        for (name, bytes, method, expected) in [
            ("full", &content[..], Method::GET, &content[..]),
            ("empty", &b""[..], Method::GET, &b""[..]),
            ("head", &content[..], Method::HEAD, &b""[..]),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            let file = tokio::fs::File::open(&path).await.unwrap();
            let response = blob_response(crate::storage::BlobBody::File(file), bytes.len() as i64, None, &method);
            assert_eq!(response.headers()[header::CONTENT_LENGTH], bytes.len().to_string(), "{name}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], expected, "{name}");
        }
    }

    #[test]
    fn glob_patterns_match_whole_names() {
        assert!(glob_match("@company/*", "@company/ui"));
        assert!(glob_match("*", ""));
        assert!(glob_match("acme-*-sdk", "acme-pay-sdk"));
        assert!(glob_match("github.com/acme/*", "github.com/acme/tools/cmd"));
        assert!(glob_match("a*b*c", "aXbYbZc"));
        assert!(!glob_match("@company/*", "@company"));
        assert!(!glob_match("acme", "acme-extra"), "a pattern without * is an exact name");
        assert!(!glob_match("*-sdk", "acme-sdk-v2"));
    }

    #[tokio::test]
    async fn upstream_credentials_come_from_prefixed_variables_and_stay_on_the_upstream_origin() {
        // SAFETY: names unique to this test; nothing else reads them.
        unsafe {
            std::env::set_var("VECTRA_UPSTREAM_TEST_TOKEN", "s3cret");
            std::env::set_var("VECTRA_UPSTREAM_TEST_BASIC", "ci:pa55");
        }
        let rules = |auth: serde_json::Value| ProxyRules::from_config(&serde_json::json!({"upstream": {"url": "https://x", "auth": auth}}).to_string());
        assert!(rules(serde_json::json!({"type": "bearer", "env": "AWS_SECRET_ACCESS_KEY"})).unwrap_err().contains("VECTRA_UPSTREAM_"));
        assert!(rules(serde_json::json!({"type": "bearer", "env": "VECTRA_UPSTREAM_MISSING"})).unwrap_err().contains("not set"));
        assert!(rules(serde_json::json!({"type": "digest", "env": "VECTRA_UPSTREAM_TEST_TOKEN"})).is_err());
        assert!(rules(serde_json::json!({"type": "basic", "env": "VECTRA_UPSTREAM_TEST_TOKEN"})).is_err(), "basic needs user:password");
        let basic = rules(serde_json::json!({"type": "basic", "env": "VECTRA_UPSTREAM_TEST_BASIC"})).unwrap();
        let upstream = reqwest::Url::parse("https://registry.example/npm/").unwrap();
        let url = |raw: &str| reqwest::Url::parse(raw).unwrap();
        assert_eq!(basic.credentials(&upstream, &url("https://registry.example/other")).unwrap(), "Basic Y2k6cGE1NQ==");
        for elsewhere in ["https://files.example/x", "http://registry.example/x", "https://registry.example:8443/x"] {
            assert!(basic.credentials(&upstream, &url(elsewhere)).is_none(), "{elsewhere}");
        }

        // Index documents and downloads both carry the header.
        let seen = Arc::new(StdMutex::new(Vec::<String>::new()));
        let record = seen.clone();
        let app = axum::Router::new().fallback(move |headers: HeaderMap| {
            let record = record.clone();
            async move {
                record.lock().unwrap().push(headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("none").to_owned());
                "{}"
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, state) = crate::testing::app_state(true).await;
        let bearer = ProxyRules::from_config(r#"{"upstream": {"url": "https://x", "auth": {"type": "bearer", "env": "VECTRA_UPSTREAM_TEST_TOKEN"}}}"#).unwrap();
        let base = url(&origin);
        let cache = IndexCache {
            format: "go", table: "go_index_cache", key_column: "path", repository_id: "r".to_owned(), key: "k".to_owned(),
            url: base.join("index").unwrap(), accept: None, policy: CachePolicy::default(),
            auth: bearer.credentials(&base, &base.join("index").unwrap()),
        };
        crate::testing::insert_repository(&state, "r", "go", "go", "proxy", &serde_json::json!({})).await;
        load_index(&state, &cache, |body| Some(String::from_utf8_lossy(body).into_owned())).await.unwrap();
        fetch_to_blob(&state, &base.join("file").unwrap(), None, bearer.credentials(&base, &base.join("file").unwrap())).await.unwrap();
        assert_eq!(*seen.lock().unwrap(), ["Bearer s3cret", "Bearer s3cret"]);
    }

    #[tokio::test]
    async fn recent_versions_are_held_back_and_latest_moves_to_an_older_release() {
        use std::time::{SystemTime, UNIX_EPOCH};
        assert_eq!(iso_utc(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(UNIX_EPOCH + Duration::from_millis(951_782_400_250)), "2000-02-29T00:00:00.250Z");
        assert_eq!(iso_utc(UNIX_EPOCH + Duration::from_secs(1_798_761_599)), "2026-12-31T23:59:59.000Z");

        let now = UNIX_EPOCH + Duration::from_secs(1_798_761_599); // 2026-12-31T23:59:59Z
        let document = serde_json::json!({
            "name": "demo",
            "dist-tags": {"latest": "2.0.0", "next": "3.0.0-rc.1", "lts": "1.0.0"},
            "versions": {"1.0.0": {}, "1.1.0": {}, "1.2.0-beta": {}, "2.0.0": {}, "3.0.0-rc.1": {}, "9.9.9": {}},
            "time": {
                "created": "2020-01-01T00:00:00.000Z", "modified": "2026-12-31T00:00:00.000Z",
                "1.0.0": "2020-01-01T00:00:00.000Z", "1.1.0": "2026-12-01T00:00:00.000Z",
                "1.2.0-beta": "2026-12-20T00:00:00.000Z", "2.0.0": "2026-12-30T00:00:00.000Z",
                "3.0.0-rc.1": "2026-12-31T00:00:00.000Z"
            }
        });
        let held: Value = serde_json::from_str(&hold_back_recent(&document.to_string(), Duration::from_secs(7 * 86_400), now, &[]).unwrap()).unwrap();
        let versions: Vec<&String> = held["versions"].as_object().unwrap().keys().collect();
        assert_eq!(versions, ["1.0.0", "1.1.0", "1.2.0-beta"], "recent versions and 9.9.9 (no publish time) are hidden");
        assert_eq!(held["dist-tags"], serde_json::json!({"latest": "1.1.0", "lts": "1.0.0"}), "latest skips the newer prerelease");
        assert!(held["time"].get("2.0.0").is_none() && held["time"]["created"].is_string());

        // A backport published after the newer line must not become latest.
        let backports = serde_json::json!({
            "dist-tags": {"latest": "3.1.0"},
            "versions": {"2.6.4": {}, "3.0.0": {}, "3.1.0": {}, "4.0.0": {}},
            "time": {
                "3.0.0": "2026-01-01T00:00:00.000Z", "2.6.4": "2026-06-01T00:00:00.000Z",
                "3.1.0": "2026-12-30T00:00:00.000Z", "4.0.0": "2026-02-01T00:00:00.000Z"
            }
        });
        let held: Value = serde_json::from_str(&hold_back_recent(&backports.to_string(), Duration::from_secs(7 * 86_400), now, &[]).unwrap()).unwrap();
        assert_eq!(held["dist-tags"]["latest"], "3.0.0", "highest below the old latest, not the newest backport nor 4.0.0 (never latest)");
        assert_eq!(release_number("1.2.3+build.5"), Some((1, 2, 3)));
        assert_eq!(release_number("1.2.3-rc.1"), None);
        assert_eq!(release_number("1.2"), None);

        // Through the proxy: the full document is used whatever the client asked for.
        let (_dir, state) = crate::testing::app_state(true).await;
        crate::testing::insert_repository(&state, "p", "npmjs", "npm", "proxy", &serde_json::json!({
            "upstream": {"url": "https://127.0.0.1:1/"}, "min_release_age_days": 7
        })).await;
        let mut document = document;
        for version in ["2.0.0", "9.9.9"] {
            document["versions"][version] = serde_json::json!({"dist": {"tarball": format!("https://127.0.0.1:1/demo/-/demo-{version}.tgz")}});
        }
        document["time"]["9.9.9"] = Value::String(iso_utc(SystemTime::now()));
        document["time"]["2.0.0"] = Value::String("2021-01-01T00:00:00.000Z".to_owned());
        for (id, name, allow) in [("p", "npmjs", None), ("q", "whole", Some("DEMO")), ("r", "one", Some("demo@9.9.*"))] {
            if let Some(allow) = allow {
                crate::testing::insert_repository(&state, id, name, "npm", "proxy", &serde_json::json!({
                    "upstream": {"url": "https://127.0.0.1:1/"}, "min_release_age_days": 7, "min_release_age_allow": [allow]
                })).await;
            }
            sqlx::query("INSERT INTO npm_package_cache(repository_id, package_name, variant, metadata_json, expires_at) VALUES ($1, 'demo', 'full', $2, strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
                .bind(id).bind(document.to_string()).execute(&state.db).await.unwrap();
        }
        let request = Request::builder().uri("/npm/npmjs/demo").header(header::ACCEPT, "application/vnd.npm.install-v1+json").body(Body::empty()).unwrap();
        let app = router().with_state(state);
        let answer = tower::ServiceExt::oneshot(app.clone(), request).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        let tarball = |version: &str| Request::builder().uri(format!("/npm/npmjs/demo/-/demo-{version}.tgz")).body(Body::empty()).unwrap();
        let held = tower::ServiceExt::oneshot(app.clone(), tarball("9.9.9")).await.unwrap();
        assert_eq!(held.status(), StatusCode::NOT_FOUND, "a held-back version's tarball is not fetched");
        let kept = tower::ServiceExt::oneshot(app.clone(), tarball("2.0.0")).await.unwrap();
        assert_eq!(kept.status(), StatusCode::BAD_GATEWAY, "an old enough version is fetched (the upstream is unreachable here)");
        let body: Value = serde_json::from_slice(&http_body_util::BodyExt::collect(answer.into_body()).await.unwrap().to_bytes()).unwrap();
        assert!(body["versions"].get("9.9.9").is_none() && body["versions"].get("2.0.0").is_some());
        assert_eq!(body["dist-tags"]["latest"], "2.0.0");

        // Allowed: a whole package, or one version however recent (metadata and tarball).
        assert_eq!(split_allow_entry("@acme/*"), ("@acme/*", None));
        assert_eq!(split_allow_entry("@acme/ui@1.*"), ("@acme/ui", Some("1.*")));
        assert_eq!(split_allow_entry("esbuild@0.25.1"), ("esbuild", Some("0.25.1")));
        for (name, allow) in [("whole", "DEMO"), ("one", "demo@9.9.*")] {
            let body: Value = serde_json::from_slice(&http_body_util::BodyExt::collect(
                tower::ServiceExt::oneshot(app.clone(), Request::builder().uri(format!("/npm/{name}/demo")).body(Body::empty()).unwrap())
                    .await.unwrap().into_body(),
            ).await.unwrap().to_bytes()).unwrap();
            assert!(body["versions"].get("9.9.9").is_some(), "{allow}");
            assert_eq!(body["versions"].get("3.0.0-rc.1").is_some(), name == "whole", "{allow}: only the named version is exempt");
            let tarball = Request::builder().uri(format!("/npm/{name}/demo/-/demo-9.9.9.tgz")).body(Body::empty()).unwrap();
            assert_eq!(tower::ServiceExt::oneshot(app.clone(), tarball).await.unwrap().status(), StatusCode::BAD_GATEWAY, "{allow}");
        }
    }

    #[tokio::test]
    async fn download_redirects_need_a_digest_and_an_https_location() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().fallback(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "http://127.0.0.1:1/plain")]) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/crate", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, state) = crate::testing::app_state(true).await;
        let digest = "00".repeat(32);
        let error = fetch_to_blob(&state, &url, Some(&digest), None).await.unwrap_err();
        let body = http_body_util::BodyExt::collect(error.into_body()).await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("redirect is not allowed"), "a checked download refuses a plain-HTTP hop");
        let error = fetch_to_blob(&state, &url, None, None).await.unwrap_err();
        let body = http_body_util::BodyExt::collect(error.into_body()).await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("returned an error"), "an unchecked download does not follow at all");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn audit_requests_drop_private_names_before_going_upstream() {
        use std::{io::Write, sync::atomic::Ordering};
        use tower::ServiceExt;
        let (port, connections) = crate::testing::counting_upstream(Duration::ZERO);
        let (_dir, state) = crate::testing::app_state(true).await;
        crate::testing::insert_repository(&state, "p", "npmjs", "npm", "proxy", &serde_json::json!({
            "upstream": {"url": format!("https://127.0.0.1:{port}/")}, "exclude": ["@acme/*"]
        })).await;
        crate::testing::insert_repository(&state, "h", "internal", "npm", "hosted", &serde_json::json!({})).await;
        let blob = state.storage.put(&b"tarball"[..], None).await.unwrap();
        sqlx::query("INSERT INTO npm_hosted_versions (repository_id, package_name, version, manifest_json, digest, filename) VALUES ('h', 'private-pkg', '1.0.0', '{}', $1, 'private-pkg-1.0.0.tgz')")
            .bind(&blob.digest).execute(&state.db).await.unwrap();
        let app = router().with_state(state.clone());
        let gzip = |body: &str| {
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(body.as_bytes()).unwrap();
            encoder.finish().unwrap()
        };
        let post = |uri: &str, body: Vec<u8>| Request::builder().method(Method::POST).uri(uri)
            .header(header::CONTENT_ENCODING, "gzip").body(Body::from(body)).unwrap();

        // Only private names: answered here, nothing sent.
        let private = gzip(r#"{"@acme/ui":["1.0.0"],"private-pkg":["1.0.0"]}"#);
        for uri in ["/npm/-/npm/v1/security/advisories/bulk", "/npm/npmjs/-/npm/v1/security/advisories/bulk"] {
            let answer = app.clone().oneshot(post(uri, private.clone())).await.unwrap();
            assert_eq!(answer.status(), StatusCode::OK, "{uri}");
            assert_eq!(http_body_util::BodyExt::collect(answer.into_body()).await.unwrap().to_bytes(), "{}");
        }
        assert_eq!(connections.load(Ordering::SeqCst), 0, "private names went upstream");
        // A public name goes upstream (which hangs up here).
        let public = app.clone().oneshot(post("/npm/npmjs/-/npm/v1/security/advisories/bulk", gzip(r#"{"left-pad":["1.3.0"]}"#))).await.unwrap();
        assert_eq!(public.status(), StatusCode::BAD_GATEWAY);
        assert!(connections.load(Ordering::SeqCst) > 0);

        let quick = app.clone().oneshot(post("/npm/npmjs/-/npm/v1/security/audits/quick", gzip("{}"))).await.unwrap();
        assert_eq!(quick.status(), StatusCode::NOT_FOUND);
        let get = Request::builder().uri("/npm/npmjs/-/npm/v1/security/advisories/bulk").body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(get).await.unwrap().status(), StatusCode::METHOD_NOT_ALLOWED);
        let hosted_only = app.oneshot(post("/npm/internal/-/npm/v1/security/advisories/bulk", private)).await.unwrap();
        assert_eq!(hosted_only.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn excluded_names_are_never_asked_upstream_in_any_format() {
        use std::sync::atomic::Ordering;
        use tower::ServiceExt;
        let (port, connections) = crate::testing::counting_upstream(Duration::ZERO);
        let (_dir, state) = crate::testing::app_state(true).await;
        let upstream = format!("https://127.0.0.1:{port}/");
        for (id, format, exclude) in [
            ("n", "npm", serde_json::json!(["@Acme/*"])),
            ("p", "pypi", serde_json::json!(["acme_*"])),
            ("c", "cargo", serde_json::json!(["acme_*"])),
            ("g", "go", serde_json::json!(["github.com/acme/*"])),
        ] {
            let config = serde_json::json!({"upstream": {"url": upstream, "download_url": upstream}, "exclude": exclude});
            crate::testing::insert_repository(&state, id, &format!("{format}-proxy"), format, "proxy", &config).await;
        }
        // A cached document must not leak either: the check comes before the cache.
        sqlx::query("INSERT INTO npm_package_cache(repository_id, package_name, variant, metadata_json, expires_at) VALUES ('n', $1, 'default', '{}', strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
            .bind("@acme/ui").execute(&state.db).await.unwrap();
        sqlx::query("INSERT INTO npm_package_cache(repository_id, package_name, variant, metadata_json, expires_at) VALUES ('n', 'left-pad', 'default', '{\"name\":\"left-pad\"}', strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
            .execute(&state.db).await.unwrap();
        let app = router().with_state(state.clone());
        let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
        for uri in [
            "/npm/npm-proxy/@acme%2fui",
            "/npm/npm-proxy/@acme%2fui/-/ui-1.0.0.tgz",
            "/pypi/pypi-proxy/simple/acme-tools/",
            "/pypi/pypi-proxy/files/acme-tools/acme_tools-1.0-py3-none-any.whl",
            "/cargo/cargo-proxy/index/ac/me/acme-core",
            "/cargo/cargo-proxy/api/v1/crates/Acme-Core/1.0.0/download",
            "/go/go-proxy/github.com/acme/tools/@v/list",
            "/go/go-proxy/github.com/!acme/tools/@v/v1.0.0.zip",
            "/go/go-proxy/sumdb/sum.golang.org/lookup/github.com/acme/tools@v1.0.0",
        ] {
            assert_eq!(app.clone().oneshot(get(uri)).await.unwrap().status(), StatusCode::NOT_FOUND, "{uri}");
        }
        assert_eq!(connections.load(Ordering::SeqCst), 0, "an excluded name was asked upstream");
        assert_eq!(app.oneshot(get("/npm/npm-proxy/left-pad")).await.unwrap().status(), StatusCode::OK, "other names still pass");
    }

    #[tokio::test]
    async fn prepared_metadata_hit_does_not_load_the_package_document() {
        use std::sync::atomic::Ordering;
        use tower::ServiceExt;
        // An "upstream" that only counts connections: any metadata load that misses the row reaches it.
        let (port, connections) = crate::testing::counting_upstream(Duration::ZERO);

        let (_dir, state) = crate::testing::app_state(true).await;
        let upstream = format!("https://127.0.0.1:{port}");
        crate::testing::insert_repository(&state, "p", "npmjs", "npm", "proxy", &serde_json::json!({"upstream_url": upstream})).await;
        sqlx::query("INSERT INTO npm_package_cache(repository_id, package_name, variant, metadata_json, expires_at) VALUES ('p', 'pkg', 'default', $1, strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 hour'))")
            .bind(format!(r#"{{"name":"pkg","versions":{{"1.0.0":{{"dist":{{"tarball":"{upstream}/pkg/-/pkg-1.0.0.tgz"}}}}}}}}"#))
            .execute(&state.db).await.unwrap();
        let app = router().with_state(state.clone());
        let get = || Request::builder().uri("/npm/npmjs/pkg").body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(get()).await.unwrap().status(), StatusCode::OK);
        // Without the row, loading the document would go upstream; a prepared hit must not load it.
        sqlx::query("DELETE FROM npm_package_cache").execute(&state.db).await.unwrap();
        assert_eq!(app.clone().oneshot(get()).await.unwrap().status(), StatusCode::OK);
        assert_eq!(connections.load(Ordering::SeqCst), 0, "a prepared-cache hit loaded the package document");
    }

    #[tokio::test]
    async fn a_broken_download_continues_where_it_stopped() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Sends half of the file, then breaks (or falls silent for /silent). A range
        // request gets the rest, except where the file has changed or has no strong ETag.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = reqwest::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = vec![0; 4096];
                    let read = socket.read(&mut buffer).await.unwrap();
                    let request = String::from_utf8_lossy(&buffer[..read]).to_lowercase();
                    let etag = if request.contains("/weak") { "W/\"v1\"" } else { "\"v1\"" };
                    let full = format!("HTTP/1.1 200 OK\r\netag: {etag}\r\ncontent-length: 10\r\nconnection: close\r\n\r\n01234");
                    let answer = if !request.contains("range: bytes=5-") || request.contains("/changed") {
                        full
                    } else {
                        assert!(request.contains("if-range: \"v1\"") && request.contains("authorization: bearer t"), "{request}");
                        "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 5-9/10\r\ncontent-length: 5\r\nconnection: close\r\n\r\n56789".to_owned()
                    };
                    socket.write_all(answer.as_bytes()).await.unwrap();
                    if request.contains("/silent") {
                        std::future::pending::<()>().await;
                    }
                });
            }
        });
        let (_dir, state) = crate::testing::app_state(true).await;
        let digest = hex::encode(sha2::Sha256::digest(b"0123456789"));
        for (path, whole) in [("cut", true), ("silent", true), ("changed", false), ("weak", false)] {
            let result = fetch_to_blob(&state, &base.join(path).unwrap(), None, Some(HeaderValue::from_static("Bearer t"))).await;
            assert_eq!(result.ok().map(|(blob, _)| blob.digest), whole.then(|| digest.clone()), "{path}");
        }
    }

    #[tokio::test]
    async fn a_broken_document_is_asked_for_again_and_served_even_if_it_cannot_be_stored() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        // `once` breaks off the first time, anything else every time.
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 4096];
                let read = socket.read(&mut buffer).await.unwrap();
                let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
                let whole = String::from_utf8_lossy(&buffer[..read]).contains("/once") && !first;
                let body = if whole { "{\"a\":1}" } else { "{\"a" };
                socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\n{body}").as_bytes()).await.unwrap();
            }
        });
        let (_dir, state) = crate::testing::app_state(true).await;
        crate::testing::insert_repository(&state, "p", "npmjs", "npm", "proxy", &serde_json::json!({})).await;
        let repo = find_named(&state, "npm", "npmjs").await.unwrap().unwrap();
        let mut settings = parse_settings("{}", true).unwrap();
        settings.upstream = reqwest::Url::parse(&origin).unwrap();
        // SQLite trigger syntax: on PostgreSQL only the retry is tested.
        let blocked = sqlx::query("CREATE TRIGGER full_disk BEFORE INSERT ON npm_package_cache BEGIN SELECT RAISE(ABORT, 'full'); END").execute(&state.db).await.is_ok();
        let load = async |package: &str| load_metadata(&state, &repo, &settings, package, MetadataVariant::Default, false).await.map(|(raw, _)| raw);
        assert_eq!(load("once").await.as_deref(), Ok("{\"a\":1}"));
        assert_eq!(asked.swap(1, Ordering::SeqCst), 2);
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM npm_package_cache").fetch_one(&state.db).await.unwrap();
        assert_eq!(stored == 0, blocked);
        assert_eq!(load("never").await, Err(StatusCode::BAD_GATEWAY));
        assert_eq!(asked.load(Ordering::SeqCst), 1 + DOCUMENT_ATTEMPTS);
    }

    #[tokio::test]
    async fn a_tarball_enters_the_cache_only_with_its_published_checksum() {
        use base64::Engine;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let (sha512, sha1) = (sha2::Sha512::digest(b"bytes").to_vec(), sha1::Sha1::digest(b"bytes").to_vec());
        let both = serde_json::json!({"integrity": format!("sha1-{} sha512-{}?x", b64(&sha1), b64(&sha512)), "shasum": "00"});
        assert_eq!(dist_checksum(&both), Some(sha512.clone()));
        assert_eq!(dist_checksum(&serde_json::json!({"shasum": hex::encode(&sha1)})), Some(sha1.clone()));
        assert_eq!(dist_checksum(&serde_json::json!({"integrity": "md5-AAAA"})), None);

        // Every tarball is "bytes"; the version document says what was published.
        let good = serde_json::json!({"integrity": format!("sha512-{}", b64(&sha512))});
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let good = good.clone();
            async move {
                let path = uri.path().trim_start_matches('/').to_owned();
                if path.ends_with(".tgz") { return (StatusCode::OK, "bytes".to_owned()); }
                let (package, version) = path.split_once('/').unwrap_or((&path, ""));
                let mut dist = match package {
                    "good" => good,
                    "old" => serde_json::json!({"shasum": hex::encode(sha1::Sha1::digest(b"bytes"))}),
                    "bad" => serde_json::json!({"shasum": "00".repeat(20)}),
                    _ => return (StatusCode::NOT_FOUND, String::new()),
                };
                dist["tarball"] = format!("https://x/{package}/-/{package}-{version}.tgz").into();
                (StatusCode::OK, serde_json::json!({"dist": dist}).to_string())
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, state) = crate::testing::app_state(true).await;
        crate::testing::insert_repository(&state, "p", "npmjs", "npm", "proxy", &serde_json::json!({})).await;
        let repo = find_named(&state, "npm", "npmjs").await.unwrap().unwrap();
        let mut settings = parse_settings("{}", true).unwrap();
        settings.upstream = reqwest::Url::parse(&origin).unwrap();
        for (package, cached) in [("good", 1), ("old", 1), ("unknown", 1), ("bad", 0)] {
            let file = format!("{package}-1.0.0.tgz");
            let get = serve_tarball(&state, &repo, &settings, package, &file, &Method::GET, MetadataVariant::Default).await;
            assert_eq!(http_body_util::BodyExt::collect(get.into_body()).await.unwrap().to_bytes(), "bytes", "{package}");
            // Waits for the store, which holds the lock.
            let _ = state.cache_lock(&format!("npm:tarball:p:{package}:{file}")).lock().await;
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM npm_tarball_cache WHERE package_name = $1").bind(package).fetch_one(&state.db).await.unwrap();
            assert_eq!(rows, cached, "{package}");
        }
        let head = serve_tarball(&state, &repo, &settings, "bad", "bad-1.0.0.tgz", &Method::HEAD, MetadataVariant::Default).await;
        assert_eq!(head.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn cold_tarball_skips_the_package_document_unless_it_is_needed() {
        let upstream = reqwest::Url::parse("https://registry.npmjs.org/").unwrap();
        let standard = |package: &str, file: &str| standard_tarball_url(&upstream, package, file).map(String::from);
        assert_eq!(standard("@s/ui", "ui-1.0.0+b.1.tgz").as_deref(), Some("https://registry.npmjs.org/@s/ui/-/ui-1.0.0+b.1.tgz"));
        for (package, file) in [("ui", "other-1.0.0.tgz"), ("ui", "0a1b2c"), ("ui", "ui-%2F..%2Fsecret.tgz"), ("ui%2e", "ui%2e-1.tgz"), ("http:/x", "x-1.tgz")] {
            assert_eq!(standard(package, file), None, "{package} {file}");
        }

        let seen = Arc::new(StdMutex::new(Vec::<String>::new()));
        let record = seen.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let record = record.clone();
            async move {
                record.lock().unwrap().push(uri.path().to_owned());
                match uri.path() {
                    "/pkg/-/pkg-1.0.0.tgz" => (StatusCode::OK, [(header::CONTENT_TYPE, "application/octet-stream")], "bytes"),
                    "/pkg/-/pkg-3.0.0.tgz" => (StatusCode::OK, [(header::CONTENT_TYPE, "text/html")], "<html>"),
                    "/pkg" => (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], "{}"),
                    _ => (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain")], ""),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (_dir, state) = crate::testing::app_state(true).await;
        crate::testing::insert_repository(&state, "p", "npmjs", "npm", "proxy", &serde_json::json!({})).await;
        let repo = find_named(&state, "npm", "npmjs").await.unwrap().unwrap();
        let mut settings = parse_settings("{}", true).unwrap();
        settings.upstream = reqwest::Url::parse(&origin).unwrap();
        let aged = RepositorySettings { min_release_age: Some(Duration::from_secs(86_400)), ..settings.clone() };

        // (settings, version, status, what the upstream was asked)
        for (settings, version, status, asked) in [
            (&aged, "1.0.0", StatusCode::NOT_FOUND, vec!["/pkg"]),
            (&settings, "1.0.0", StatusCode::OK, vec!["/pkg/-/pkg-1.0.0.tgz"]),
            (&settings, "2.0.0", StatusCode::NOT_FOUND, vec!["/pkg/-/pkg-2.0.0.tgz", "/pkg"]),
            (&settings, "3.0.0", StatusCode::NOT_FOUND, vec!["/pkg/-/pkg-3.0.0.tgz", "/pkg"]),
        ] {
            let answer = serve_tarball(&state, &repo, settings, "pkg", &format!("pkg-{version}.tgz"), &Method::GET, MetadataVariant::Default).await;
            assert_eq!(answer.status(), status, "{version}");
            let body = http_body_util::BodyExt::collect(answer.into_body()).await.unwrap().to_bytes();
            assert!(status != StatusCode::OK || body == "bytes");
            let mut seen = std::mem::take(&mut *seen.lock().unwrap());
            seen.retain(|path| path != "/pkg/1.0.0"); // asked for the checksum, while the tarball downloads
            assert_eq!(seen, asked, "{version}");
            sqlx::query("DELETE FROM npm_package_cache").execute(&state.db).await.unwrap();
        }
    }

    #[tokio::test]
    async fn stale_metadata_is_answered_at_once_and_revalidated_once_in_the_background() {
        use std::sync::atomic::Ordering;
        use tower::ServiceExt;
        // The upstream holds each connection for a while and then fails it.
        let (port, connections) = crate::testing::counting_upstream(Duration::from_millis(400));
        let (_dir, state) = crate::testing::app_state(true).await;
        let upstream = format!("https://127.0.0.1:{port}");
        for (id, name, window, stale_on_error) in [("p", "npmjs", 3600, false), ("strict", "strict", 0, false), ("old", "old", 0, true)] {
            crate::testing::insert_repository(&state, id, name, "npm", "proxy", &serde_json::json!({
                "upstream_url": upstream, "cache": {"stale_on_error": stale_on_error, "stale_while_revalidate_seconds": window}
            })).await;
            sqlx::query("INSERT INTO npm_package_cache(repository_id, package_name, variant, metadata_json, expires_at) VALUES ($1, 'pkg', 'default', $2, strftime('%Y-%m-%dT%H:%M:%fZ','now','-60 seconds'))")
                .bind(id).bind(format!(r#"{{"name":"pkg","versions":{{"1.0.0":{{"dist":{{"tarball":"{upstream}/pkg/-/pkg-1.0.0.tgz"}}}}}}}}"#))
                .execute(&state.db).await.unwrap();
        }
        let app = router().with_state(state.clone());
        let get = |name: &str| Request::builder().uri(format!("/npm/{name}/pkg")).body(Body::empty()).unwrap();

        let started = Instant::now();
        let responses = futures_util::future::join_all((0..20).map(|_| app.clone().oneshot(get("npmjs")))).await;
        assert!(responses.iter().all(|response| response.as_ref().unwrap().status() == StatusCode::OK));
        assert!(started.elapsed() < Duration::from_millis(300), "stale answers waited for the upstream: {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(connections.load(Ordering::SeqCst), 1, "one background revalidation for twenty stale requests");

        // Window 0: the request waits for the (failing) upstream, as before.
        assert_eq!(app.clone().oneshot(get("strict")).await.unwrap().status(), StatusCode::BAD_GATEWAY);

        // Past the window with stale_on_error: a silent upstream is waited for only briefly.
        let started = Instant::now();
        let responses = futures_util::future::join_all((0..5).map(|_| app.clone().oneshot(get("old")))).await;
        assert!(responses.iter().all(|response| response.as_ref().unwrap().status() == StatusCode::OK));
        assert!((STALE_PATIENCE..Duration::from_millis(350)).contains(&started.elapsed()), "{:?}", started.elapsed());
        let started = Instant::now();
        assert_eq!(app.clone().oneshot(get("old")).await.unwrap().status(), StatusCode::OK);
        assert!(started.elapsed() < STALE_PATIENCE, "a silent upstream is not waited for again: {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn group_members_are_hosted_first_and_follow_the_list_order() {
        let (_dir, state) = crate::testing::app_state(false).await;
        for (id, name, kind) in [("p1", "public", "proxy"), ("h1", "internal", "hosted"), ("p2", "mirror", "proxy")] {
            crate::testing::insert_repository(&state, id, name, "npm", kind, &serde_json::json!({})).await;
        }
        crate::testing::insert_repository(
            &state, "g", "group", "npm", "group",
            &serde_json::json!({"members": ["p1", "h1", "missing", "p2", "g"]}),
        ).await;
        let record = find_named(&state, "npm", "group").await.unwrap().unwrap();
        let sources = read_sources(&state, &record, "npm").await.unwrap();
        let ids: Vec<&str> = sources.iter().map(|source| source.id.as_str()).collect();
        assert_eq!(ids, ["h1", "p1", "p2"], "hosted first; missing ids and the group itself are skipped");

        let single = find_named(&state, "npm", "public").await.unwrap().unwrap();
        let sources = read_sources(&state, &single, "npm").await.unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, "p1");
    }
}
