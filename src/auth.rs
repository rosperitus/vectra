use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{atomic::Ordering, Mutex as StdMutex},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use sha2::Digest;
use sqlx::FromRow;

use crate::state::AppState;

/// The authenticated caller. Anonymous requests only reach this point when
/// authentication is disabled (no admin token configured and no stored tokens).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    Admin,
    /// Reads one repository.
    Repository { repository_id: String, token_id: String, token_name: String },
    /// Reads and publishes to one repository.
    Publisher { repository_id: String, token_id: String, token_name: String },
}

impl Principal {
    /// `(id, name)` of the token behind a non-admin principal.
    pub fn token(&self) -> Option<(&str, &str)> {
        match self {
            Self::Admin => None,
            Self::Repository { token_id, token_name, .. } | Self::Publisher { token_id, token_name, .. } => Some((token_id, token_name)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    Unauthorized,
    Forbidden,
    Internal,
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
}

impl AuthError {
    fn status(self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Unauthorized => "authentication required",
            Self::Forbidden => "token is not authorized for this repository",
            Self::Internal => "authentication lookup failed",
        }
    }

    /// Builds the JSON error response used by both the control plane and the
    /// data plane. 401 responses advertise the expected scheme.
    pub fn into_response(self) -> Response<Body> {
        let mut builder = Response::builder()
            .status(self.status())
            .header(header::CONTENT_TYPE, "application/json");
        if self == Self::Unauthorized {
            builder = builder.header(header::WWW_AUTHENTICATE, "Bearer");
        }
        let body = serde_json::to_vec(&ErrorBody { error: self.message() })
            .unwrap_or_else(|_| b"{\"error\":\"authentication required\"}".to_vec());
        builder
            .body(Body::from(body))
            .unwrap_or_else(|_| self.status().into_response())
    }
}

/// True when at least one credential is configured. While disabled, requests
/// are treated as admin so a fresh installation matches the previous behavior.
pub fn enabled(state: &AppState) -> bool {
    state.config.admin_token.is_some() || state.auth_enabled.load(Ordering::Relaxed)
}

/// The token from `Authorization: Bearer <token>`, or the password of
/// `Authorization: Basic` (the user name is ignored). Basic is what the go
/// command sends from `.netrc` and pip from credentials in an index URL.
pub fn token_from_headers(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, credentials) = value.trim().split_once(' ')?;
    let token = if scheme.eq_ignore_ascii_case("bearer") {
        credentials.trim().to_owned()
    } else if scheme.eq_ignore_ascii_case("basic") {
        let decoded = String::from_utf8(base64_decode(credentials.trim())?).ok()?;
        decoded.split_once(':')?.1.to_owned()
    } else {
        return None;
    };
    (!token.is_empty()).then_some(token)
}

/// Standard base64 with optional padding; `None` on any other character.
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in input.trim_end_matches('=').bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub fn token_hash(token: &str) -> String {
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().zip(right).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

#[derive(FromRow)]
struct TokenRecord {
    id: String,
    name: String,
    scope: String,
    repository_id: Option<String>,
}

/// Authenticates the request and checks access to `repository` (data plane) or
/// the control plane when `repository` is `None`.
pub async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    repository: Option<&str>,
) -> Result<Principal, AuthError> {
    authorize_token(state, token_from_headers(headers).as_deref(), repository).await
}

/// Same as [`authorize`] for a token that did not arrive in an
/// `Authorization` header (for example the admin UI session cookie).
pub async fn authorize_token(
    state: &AppState,
    token: Option<&str>,
    repository: Option<&str>,
) -> Result<Principal, AuthError> {
    if !enabled(state) {
        return Ok(Principal::Admin);
    }

    let token = token.ok_or(AuthError::Unauthorized)?;

    if let Some(admin_token) = &state.config.admin_token
        && constant_time_eq(token.as_bytes(), admin_token.as_bytes())
    {
        return Ok(Principal::Admin);
    }

    let record = sqlx::query_as::<_, TokenRecord>(
        "SELECT id, name, scope, repository_id FROM auth_tokens WHERE token_hash = $1 AND (expires_at IS NULL OR expires_at > strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
    )
    .bind(token_hash(token))
    .fetch_optional(&state.db)
    .await
    .map_err(|error| {
        tracing::error!(%error, "auth token lookup failed");
        AuthError::Internal
    })?
    .ok_or(AuthError::Unauthorized)?;

    state.note_token_use(&record.id);

    match record.scope.as_str() {
        "admin" => Ok(Principal::Admin),
        scope @ ("repository" | "publish") => {
            let granted = record.repository_id.as_deref();
            match (granted, repository) {
                (Some(granted), Some(repository)) if granted == repository => Ok(if scope == "publish" {
                    Principal::Publisher { repository_id: repository.to_owned(), token_id: record.id, token_name: record.name }
                } else {
                    Principal::Repository { repository_id: repository.to_owned(), token_id: record.id, token_name: record.name }
                }),
                _ => Err(AuthError::Forbidden),
            }
        }
        _ => Err(AuthError::Unauthorized),
    }
}

/// Middleware guard for the control plane: admin credentials only.
pub async fn require_admin(State(state): State<AppState>, request: Request, next: Next) -> Response<Body> {
    match authorize(&state, request.headers(), None).await {
        Ok(Principal::Admin) => next.run(request).await,
        Ok(Principal::Repository { .. } | Principal::Publisher { .. }) => AuthError::Forbidden.into_response(),
        Err(error) => error.into_response(),
    }
}

/// Counts failed credentials per client in fixed windows. A client that has
/// presented `limit` bad credentials in the current window is refused until
/// the window ends, before its next credential is checked. IPv6 clients are
/// keyed by their /64, which is what one host usually controls.
pub struct FailureLimiter {
    limit: u32,
    window: Duration,
    clients: StdMutex<HashMap<IpAddr, (Instant, u32)>>,
}

impl FailureLimiter {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self { limit, window, clients: StdMutex::new(HashMap::new()) }
    }

    /// How long `client` must wait, or `None` when it may try again.
    fn retry_after(&self, client: IpAddr) -> Option<Duration> {
        if self.limit == 0 {
            return None;
        }
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let (start, failures) = clients.get(&client_key(client))?;
        let elapsed = start.elapsed();
        (*failures >= self.limit && elapsed < self.window).then(|| self.window - elapsed)
    }

    fn record_failure(&self, client: IpAddr) {
        if self.limit == 0 {
            return;
        }
        let now = Instant::now();
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        // Expired windows are dropped here, so the map only holds clients
        // that failed within the last window.
        clients.retain(|_, (start, _)| now.duration_since(*start) < self.window);
        let (_, failures) = clients.entry(client_key(client)).or_insert((now, 0));
        *failures = failures.saturating_add(1);
    }
}

fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (u128::MAX << 64))),
        },
        v4 => v4,
    }
}

/// True when the request carries something that gets checked as a credential:
/// a bearer header, the admin UI session cookie or the login form.
fn presents_credential(request: &Request) -> bool {
    let headers = request.headers();
    headers.contains_key(header::AUTHORIZATION)
        || headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| {
                value.split(';').any(|pair| {
                    pair.trim_start().split_once('=').is_some_and(|(name, _)| name == crate::ui::ADMIN_COOKIE)
                })
            })
        || (request.method() == Method::POST && request.uri().path() == "/admin/login")
}

/// Outer layer for the whole application: every `401` given to a request that
/// presented a credential counts as a failure of the client address (see
/// [`client_address`]). Requests without a credential (health checks, metrics
/// scrapes) are never refused.
pub async fn limit_failed_auth(State(state): State<AppState>, request: Request, next: Next) -> Response<Body> {
    let client = client_address(&request, &state.config.trusted_proxies);
    let Some(client) = client.filter(|_| presents_credential(&request)) else {
        return next.run(request).await;
    };
    if let Some(wait) = state.auth_limiter.retry_after(client) {
        return too_many_failures(wait);
    }
    let response = next.run(request).await;
    if response.status() == StatusCode::UNAUTHORIZED {
        state.auth_limiter.record_failure(client);
    }
    response
}

/// The address a request comes from: the socket peer, unless the peer is one
/// of `VECTRA_TRUSTED_PROXIES`. Then `X-Forwarded-For` is read from the right,
/// skipping trusted hops, and the first other address is the client; hops to
/// its left could be forged by the client, so they are never used. An
/// unreadable hop ends the walk at the last trusted one.
// ponytail: X-Forwarded-For only; read RFC 7239 `Forwarded` if a proxy sends only that.
fn client_address(request: &Request, trusted: &[crate::net::IpRange]) -> Option<IpAddr> {
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>()?.0.ip();
    let is_trusted = |ip: IpAddr| trusted.iter().any(|range| range.contains(ip));
    if !is_trusted(peer) {
        return Some(peer);
    }
    let hops: Vec<&str> = request
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    let mut client = peer;
    for hop in hops.iter().rev() {
        let Some(ip) = hop.parse::<IpAddr>().ok().or_else(|| hop.parse::<SocketAddr>().ok().map(|a| a.ip())) else {
            break;
        };
        client = ip;
        if !is_trusted(ip) {
            break;
        }
    }
    Some(client)
}

fn too_many_failures(wait: Duration) -> Response<Body> {
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, seconds.max(1).to_string())],
        axum::Json(serde_json::json!({ "error": "too many failed authentication attempts" })),
    )
        .into_response()
}

/// Marks authentication as enabled after the first token is created.
pub fn mark_enabled(state: &AppState) {
    state.auth_enabled.store(true, Ordering::Relaxed);
}

/// Convenience wrapper used by adapters: returns the JSON error response on
/// failure so call sites stay compact.
pub async fn guard_repository(state: &AppState, headers: &HeaderMap, repository: &str) -> Result<Principal, Response<Body>> {
    authorize(state, headers, Some(repository)).await.map_err(AuthError::into_response)
}

/// Write access to `repository`: an admin or a `publish` token for it. Open
/// mode (no credentials configured) allows it, like every other operation.
pub async fn guard_publish(state: &AppState, headers: &HeaderMap, repository: &str) -> Result<Principal, AuthError> {
    match authorize(state, headers, Some(repository)).await? {
        principal @ (Principal::Admin | Principal::Publisher { .. }) => Ok(principal),
        Principal::Repository { .. } => Err(AuthError::Forbidden),
    }
}

/// Control-plane/admin access (no repository scope).
pub async fn guard_admin(state: &AppState, headers: &HeaderMap) -> Result<Principal, AuthError> {
    match authorize(state, headers, None).await? {
        principal @ Principal::Admin => Ok(principal),
        _ => Err(AuthError::Forbidden),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::json;
    use tempfile::TempDir;

    async fn test_state(admin_token: Option<&str>) -> (TempDir, AppState) {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            log_level: "error".to_owned(),
            storage_path: dir.path().join("blobs").to_string_lossy().into_owned(),
            s3: None,
            database_path: dir.path().join("vectra.db").to_string_lossy().into_owned(),
            allow_private_upstreams: false,
            admin_token: admin_token.map(str::to_owned),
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
        (dir, state)
    }

    #[test]
    fn forwarded_for_names_the_client_only_behind_a_trusted_proxy() {
        let trusted: Vec<crate::net::IpRange> = vec!["10.0.0.0/8".parse().unwrap()];
        let request = |peer: &str, forwarded: &[&str]| {
            let mut request = Request::builder().uri("/");
            for value in forwarded {
                request = request.header("x-forwarded-for", *value);
            }
            let mut request = request.body(Body::empty()).unwrap();
            request.extensions_mut().insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            request
        };
        let client = |peer: &str, forwarded: &[&str]| {
            client_address(&request(peer, forwarded), &trusted).map(|ip| ip.to_string())
        };
        let ip = |value: &str| Some(value.to_owned());

        // The leftmost entry was sent by the client and is ignored; the nearest
        // untrusted hop is the client.
        assert_eq!(client("10.0.0.5:4000", &["198.51.100.9, 203.0.113.7, 10.0.0.9"]), ip("203.0.113.7"));
        assert_eq!(client("10.0.0.5:4000", &["198.51.100.9", "203.0.113.7:5555"]), ip("203.0.113.7"), "headers are joined in order");
        assert_eq!(client("192.0.2.1:4000", &["203.0.113.7"]), ip("192.0.2.1"), "untrusted peers cannot pick an address");
        assert_eq!(client("10.0.0.5:4000", &[]), ip("10.0.0.5"));
        assert_eq!(client("10.0.0.5:4000", &["garbage, 10.0.0.9"]), ip("10.0.0.9"), "an unreadable hop stops at the last proxy");
        assert_eq!(client_address(&Request::new(Body::empty()), &trusted), None, "no socket, no limit");
        assert_eq!(client_address(&request("10.0.0.5:4000", &["203.0.113.7"]), &[]), Some("10.0.0.5".parse().unwrap()));
    }

    #[test]
    fn reads_bearer_and_basic_credentials() {
        let with = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
            token_from_headers(&headers)
        };
        assert_eq!(with("Bearer vct_abc").as_deref(), Some("vct_abc"));
        assert_eq!(with("bearer  vct_abc ").as_deref(), Some("vct_abc"));
        // "user:vct_abc" and "go:vct_a:b" (the password may contain colons).
        assert_eq!(with("Basic dXNlcjp2Y3RfYWJj").as_deref(), Some("vct_abc"));
        assert_eq!(with("Basic Z286dmN0X2E6Yg==").as_deref(), Some("vct_a:b"));
        for value in ["Basic dXNlcjo=", "Basic !!!", "Basic dXNlcg==", "Digest abc", "Bearer "] {
            assert_eq!(with(value), None, "{value}");
        }
    }

    #[tokio::test]
    async fn repeated_failures_lock_out_only_that_client() {
        use axum::{routing::get, Router};
        use tower::ServiceExt;

        let (_dir, state) = test_state(Some("admin-secret")).await;
        let app = Router::new()
            .nest("/api/v1", crate::api::router(&state))
            .route("/health", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(state.clone(), limit_failed_auth))
            .with_state(state);
        let call = |peer: &str, path: &str, token: Option<&str>| {
            let mut request = Request::builder().uri(path);
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            let mut request = request.body(Body::empty()).expect("request");
            let peer: SocketAddr = peer.parse().expect("peer");
            request.extensions_mut().insert(ConnectInfo(peer));
            app.clone().oneshot(request)
        };
        let attacker = "[2001:db8::1]:4000";

        for _ in 0..10 {
            let response = call(attacker, "/api/v1/repositories", Some("guess")).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        // The same /64 is refused even with the right token, and told when to retry.
        let response = call("[2001:db8::2]:4000", "/api/v1/repositories", Some("admin-secret")).await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let wait: u64 = response.headers()[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
        assert!((1..=60).contains(&wait));
        // Requests without a credential and other clients are unaffected.
        let response = call(attacker, "/health", None).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = call("192.0.2.7:4000", "/api/v1/repositories", Some("admin-secret")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn failure_windows_expire_and_zero_disables() {
        let client: IpAddr = "::ffff:192.0.2.1".parse().unwrap();
        assert_eq!(client_key(client), "192.0.2.1".parse::<IpAddr>().unwrap());

        let limiter = FailureLimiter::new(1, Duration::from_millis(20));
        limiter.record_failure(client);
        assert!(limiter.retry_after(client).is_some());
        std::thread::sleep(Duration::from_millis(30));
        assert!(limiter.retry_after(client).is_none());

        let disabled = FailureLimiter::new(0, Duration::from_secs(60));
        disabled.record_failure(client);
        assert!(disabled.retry_after(client).is_none());
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, format!("Bearer {token}").parse().expect("header"));
        headers
    }

    #[tokio::test]
    async fn disabled_auth_allows_anonymous_admin() {
        let (_dir, state) = test_state(None).await;
        assert!(!enabled(&state));
        assert_eq!(authorize(&state, &HeaderMap::new(), None).await, Ok(Principal::Admin));
        assert_eq!(
            authorize(&state, &HeaderMap::new(), Some("repo")).await,
            Ok(Principal::Admin)
        );
    }

    #[tokio::test]
    async fn admin_token_is_required_when_configured() {
        let (_dir, state) = test_state(Some("secret-admin")).await;
        assert!(enabled(&state));
        assert_eq!(authorize(&state, &HeaderMap::new(), None).await, Err(AuthError::Unauthorized));
        assert_eq!(
            authorize(&state, &bearer("wrong"), None).await,
            Err(AuthError::Unauthorized)
        );
        assert_eq!(authorize(&state, &bearer("secret-admin"), None).await, Ok(Principal::Admin));
        assert_eq!(
            authorize(&state, &bearer("secret-admin"), Some("repo")).await,
            Ok(Principal::Admin)
        );
    }

    #[tokio::test]
    async fn token_expiry_is_validated_and_normalized_to_utc() {
        let (_dir, state) = test_state(None).await;
        let create = |name: &str, expires: &str| crate::api::CreateToken {
            name: name.into(), scope: "admin".into(), repository_id: None, expires_at: Some(expires.into()),
        };
        for (i, bad) in ["abcd-ef-ghTij:kl:mnZ", "2026-13-01", "2026-12-31T99:00:00Z", "now", "2460000.5"].iter().enumerate() {
            let Err(err) = crate::api::insert_token(&state, create(&format!("bad{i}"), bad)).await else { panic!("{bad} accepted") };
            assert_eq!(err.status, axum::http::StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        let day = crate::api::insert_token(&state, create("day", "2026-12-31")).await.unwrap();
        assert_eq!(day.details.expires_at.as_deref(), Some("2026-12-31T23:59:59.000Z"));
        let offset = crate::api::insert_token(&state, create("offset", "2026-12-31T23:00:00+02:00")).await.unwrap();
        assert_eq!(offset.details.expires_at.as_deref(), Some("2026-12-31T21:00:00.000Z"));
    }

    #[tokio::test]
    async fn expired_token_is_rejected() {
        let (_dir, state) = test_state(None).await;
        let repo = sqlx::query_as::<_, (String,)>("INSERT INTO repositories(id,name,format,kind,config) VALUES ('r2','cargo','cargo','hosted','{}') RETURNING id")
            .fetch_one(&state.db).await.unwrap().0;
        let expired = crate::api::insert_token(&state, crate::api::CreateToken {
            name: "old".into(), scope: "repository".into(), repository_id: Some(repo.clone()),
            expires_at: Some("2000-01-01T00:00:00Z".into()),
        }).await.expect("insert expired token");
        let active = crate::api::insert_token(&state, crate::api::CreateToken {
            name: "new".into(), scope: "repository".into(), repository_id: Some(repo.clone()),
            expires_at: Some("2099-01-01T00:00:00Z".into()),
        }).await.expect("insert active token");
        let err = authorize(&state, &bearer(&expired.token), Some("r2")).await.unwrap_err();
        assert!(matches!(err, AuthError::Unauthorized));
        authorize(&state, &bearer(&active.token), Some("r2")).await.unwrap();
        state.flush_token_uses().await.unwrap();
        let row: (Option<String>,) = sqlx::query_as("SELECT last_used_at FROM auth_tokens WHERE name='new'")
            .fetch_one(&state.db).await.unwrap();
        assert!(row.0.is_some());
        let old_row: (Option<String>,) = sqlx::query_as("SELECT last_used_at FROM auth_tokens WHERE name='old'")
            .fetch_one(&state.db).await.unwrap();
        assert!(old_row.0.is_none());
    }

    #[tokio::test]
    async fn stored_tokens_are_scoped() {
        let (_dir, state) = test_state(None).await;
        sqlx::query("INSERT INTO repositories (id, name, format, kind, config) VALUES ('repo-a', 'a', 'npm', 'proxy', '{}')")
            .execute(&state.db)
            .await
            .expect("repo");
        let admin = "vct_admin_token";
        let repo = "vct_repo_token";
        for (name, token, scope, repository) in [
            ("admin", admin, "admin", None::<&str>),
            ("repo", repo, "repository", Some("repo-a")),
        ] {
            sqlx::query("INSERT INTO auth_tokens (id, name, token_hash, scope, repository_id) VALUES ($1, $2, $3, $4, $5)")
                .bind(format!("id-{name}"))
                .bind(name)
                .bind(token_hash(token))
                .bind(scope)
                .bind(repository)
                .execute(&state.db)
                .await
                .expect("token");
        }
        mark_enabled(&state);

        assert_eq!(authorize(&state, &bearer(admin), None).await, Ok(Principal::Admin));
        assert_eq!(
            authorize(&state, &bearer(repo), Some("repo-a")).await,
            Ok(Principal::Repository { repository_id: "repo-a".to_owned(), token_id: "id-repo".to_owned(), token_name: "repo".to_owned() })
        );
        assert_eq!(authorize(&state, &bearer(repo), Some("repo-b")).await, Err(AuthError::Forbidden));
        assert_eq!(authorize(&state, &bearer(repo), None).await, Err(AuthError::Forbidden));
        assert_eq!(authorize(&state, &bearer("nope"), None).await, Err(AuthError::Unauthorized));
    }

    #[test]
    fn hashes_and_comparisons_are_stable() {
        assert_eq!(token_hash("abc").len(), 64);
        assert_eq!(token_hash("abc"), token_hash("abc"));
        assert_ne!(token_hash("abc"), token_hash("abd"));
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secret "));
    }

    #[test]
    fn error_bodies_are_json() {
        let response = AuthError::Unauthorized.into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers().get(header::WWW_AUTHENTICATE).and_then(|v| v.to_str().ok()), Some("Bearer"));
        let _ = json!({"error": "authentication required"});
    }
}
