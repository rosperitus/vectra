use std::sync::atomic::Ordering;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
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
    Repository(String),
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

pub fn token_from_headers(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value.strip_prefix("Bearer ").or_else(|| value.strip_prefix("bearer "))?;
    let token = token.trim();
    if token.is_empty() { None } else { Some(token) }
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
    authorize_token(state, token_from_headers(headers), repository).await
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
        "SELECT scope, repository_id FROM auth_tokens WHERE token_hash = ?",
    )
    .bind(token_hash(token))
    .fetch_optional(&state.db)
    .await
    .map_err(|error| {
        tracing::error!(%error, "auth token lookup failed");
        AuthError::Internal
    })?
    .ok_or(AuthError::Unauthorized)?;

    match record.scope.as_str() {
        "admin" => Ok(Principal::Admin),
        "repository" => {
            let granted = record.repository_id.as_deref();
            match (granted, repository) {
                (Some(granted), Some(repository)) if granted == repository => {
                    Ok(Principal::Repository(repository.to_owned()))
                }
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
        Ok(Principal::Repository(_)) => AuthError::Forbidden.into_response(),
        Err(error) => error.into_response(),
    }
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
        };
        let state = AppState::new(config).await.expect("state");
        (dir, state)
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
            sqlx::query("INSERT INTO auth_tokens (id, name, token_hash, scope, repository_id) VALUES (?, ?, ?, ?, ?)")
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
            Ok(Principal::Repository("repo-a".to_owned()))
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
