use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::AppState;

const REPOSITORY_FORMATS: [&str; 4] = ["npm", "pypi", "go", "cargo"];
const REPOSITORY_KINDS: [&str; 3] = ["proxy", "hosted", "group"];

#[derive(Serialize)]
pub struct HealthResponse {
    status: &'static str,
    service: &'static str,
}

pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok", service: "vectra" })
}

pub async fn ready(State(state): State<AppState>) -> StatusCode {
    match sqlx::query_scalar::<_, i64>("SELECT 1").fetch_one(&state.db).await {
        Ok(_) => StatusCode::OK,
        Err(error) => {
            tracing::error!(%error, "readiness database check failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/system/health", get(health))
        .route("/repositories", get(list_repositories).post(create_repository))
        .route(
            "/repositories/{id}",
            get(get_repository).patch(update_repository).delete(delete_repository),
        )
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

type ApiError = (StatusCode, Json<ErrorResponse>);

fn api_error(status: StatusCode, message: impl Into<String>) -> ApiError {
    (status, Json(ErrorResponse { error: message.into() }))
}

fn unprocessable(message: String) -> ApiError {
    api_error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

fn database_error(error: sqlx::Error, context: &'static str) -> ApiError {
    tracing::error!(%error, context, "database operation failed");
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed")
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(database) => {
            if matches!(database.code().as_deref(), Some("1555") | Some("2067")) {
                return true;
            }
            database.message().contains("UNIQUE constraint failed")
        }
        _ => false,
    }
}

#[derive(Deserialize)]
struct CreateRepository {
    name: String,
    format: String,
    kind: String,
    #[serde(default = "empty_config")]
    config: Value,
}

#[derive(Deserialize)]
struct UpdateRepository {
    name: Option<String>,
    format: Option<String>,
    kind: Option<String>,
    config: Option<Value>,
}

fn empty_config() -> Value {
    Value::Object(Default::default())
}

#[derive(Serialize, sqlx::FromRow)]
struct RepositoryRow {
    id: String,
    name: String,
    format: String,
    kind: String,
    config: String,
    created_at: String,
}

#[derive(Serialize)]
struct RepositoryResponse {
    id: String,
    name: String,
    format: String,
    kind: String,
    config: Value,
    created_at: String,
}

#[derive(Serialize)]
struct RepositoryList {
    items: Vec<RepositoryResponse>,
    total: usize,
}

fn into_response(row: RepositoryRow) -> RepositoryResponse {
    let config = serde_json::from_str(&row.config).unwrap_or_else(|error| {
        tracing::warn!(%error, repository_id = %row.id, "stored repository config is not valid JSON");
        empty_config()
    });
    RepositoryResponse {
        id: row.id,
        name: row.name,
        format: row.format,
        kind: row.kind,
        config,
        created_at: row.created_at,
    }
}

async fn fetch_repository(
    state: &AppState,
    id: &str,
) -> Result<Option<RepositoryRow>, ApiError> {
    sqlx::query_as::<_, RepositoryRow>(
        "SELECT id, name, format, kind, config, created_at FROM repositories WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await
    .map_err(|error| database_error(error, "failed to load repository"))
}

async fn list_repositories(
    State(state): State<AppState>,
) -> Result<Json<RepositoryList>, ApiError> {
    let rows = sqlx::query_as::<_, RepositoryRow>(
        "SELECT id, name, format, kind, config, created_at FROM repositories ORDER BY name",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|error| database_error(error, "failed to list repositories"))?;

    let items: Vec<_> = rows.into_iter().map(into_response).collect();
    let total = items.len();
    Ok(Json(RepositoryList { items, total }))
}

async fn create_repository(
    State(state): State<AppState>,
    Json(input): Json<CreateRepository>,
) -> Result<(StatusCode, Json<RepositoryResponse>), ApiError> {
    let name = input.name.trim();
    validate_name(name)?;
    validate_format(&input.format)?;
    validate_kind(&input.kind)?;
    validate_config(&input.config, state.config.allow_private_upstreams).map_err(unprocessable)?;

    let id = uuid::Uuid::new_v4().to_string();
    let config = serde_json::to_string(&input.config)
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "config serialization failed"))?;

    let result = sqlx::query(
        "INSERT INTO repositories (id, name, format, kind, config) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(name)
    .bind(&input.format)
    .bind(&input.kind)
    .bind(&config)
    .execute(&state.db)
    .await;

    match result {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error) => {
            return Err(api_error(StatusCode::CONFLICT, "repository name already exists"));
        }
        Err(error) => return Err(database_error(error, "failed to create repository")),
    }

    let row = fetch_repository(&state, &id)
        .await?
        .ok_or_else(|| api_error(StatusCode::INTERNAL_SERVER_ERROR, "created repository is missing"))?;
    Ok((StatusCode::CREATED, Json(into_response(row))))
}

async fn get_repository(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<RepositoryResponse>, ApiError> {
    let row = fetch_repository(&state, &id)
        .await?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "repository not found"))?;
    Ok(Json(into_response(row)))
}

async fn update_repository(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<UpdateRepository>,
) -> Result<Json<RepositoryResponse>, ApiError> {
    if input.name.is_none() && input.format.is_none() && input.kind.is_none() && input.config.is_none() {
        return Err(unprocessable("no fields to update".to_owned()));
    }

    let existing = fetch_repository(&state, &id)
        .await?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "repository not found"))?;

    let name = input.name.unwrap_or(existing.name);
    let format = input.format.unwrap_or(existing.format);
    let kind = input.kind.unwrap_or(existing.kind);
    validate_name(name.trim())?;
    validate_format(&format)?;
    validate_kind(&kind)?;
    let config = match input.config {
        Some(value) => {
            validate_config(&value, state.config.allow_private_upstreams).map_err(unprocessable)?;
            serde_json::to_string(&value).map_err(|_| {
                api_error(StatusCode::INTERNAL_SERVER_ERROR, "config serialization failed")
            })?
        }
        None => existing.config,
    };

    let result = sqlx::query(
        "UPDATE repositories SET name = ?, format = ?, kind = ?, config = ? WHERE id = ?",
    )
    .bind(name.trim())
    .bind(&format)
    .bind(&kind)
    .bind(&config)
    .bind(&id)
    .execute(&state.db)
    .await;

    match result {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error) => {
            return Err(api_error(StatusCode::CONFLICT, "repository name already exists"));
        }
        Err(error) => return Err(database_error(error, "failed to update repository")),
    }

    let row = fetch_repository(&state, &id)
        .await?
        .ok_or_else(|| api_error(StatusCode::INTERNAL_SERVER_ERROR, "updated repository is missing"))?;
    Ok(Json(into_response(row)))
}

async fn delete_repository(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let result = sqlx::query("DELETE FROM repositories WHERE id = ?")
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to delete repository"))?;
    if result.rows_affected() == 0 {
        return Err(api_error(StatusCode::NOT_FOUND, "repository not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

fn validate_name(name: &str) -> Result<(), ApiError> {
    if name.is_empty() {
        return Err(unprocessable("name must not be empty".to_owned()));
    }
    if name.len() > 128 {
        return Err(unprocessable("name must be at most 128 characters".to_owned()));
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(unprocessable(
            "name may only contain ASCII letters, digits, '-', '_' and '.'".to_owned(),
        ));
    }
    Ok(())
}

fn validate_format(format: &str) -> Result<(), ApiError> {
    if REPOSITORY_FORMATS.contains(&format) {
        return Ok(());
    }
    Err(unprocessable(format!(
        "unsupported format '{format}'; expected one of: {}",
        REPOSITORY_FORMATS.join(", ")
    )))
}

fn validate_kind(kind: &str) -> Result<(), ApiError> {
    if REPOSITORY_KINDS.contains(&kind) {
        return Ok(());
    }
    Err(unprocessable(format!(
        "unsupported kind '{kind}'; expected one of: {}",
        REPOSITORY_KINDS.join(", ")
    )))
}

fn validate_config(config: &Value, allow_private_upstreams: bool) -> Result<(), String> {
    let Value::Object(object) = config else {
        return Err("config must be a JSON object".to_owned());
    };
    if let Some(upstream) = object.get("upstream") {
        let Value::Object(upstream) = upstream else {
            return Err("upstream must be a JSON object".to_owned());
        };
        match upstream.get("url") {
            Some(Value::String(url)) => validate_upstream_url(url, allow_private_upstreams)?,
            Some(_) => return Err("upstream.url must be a string".to_owned()),
            None => return Err("upstream.url is required".to_owned()),
        }
    }
    if let Some(value) = object.get("upstream_url") {
        let Value::String(url) = value else {
            return Err("upstream_url must be a string".to_owned());
        };
        validate_upstream_url(url, allow_private_upstreams)?;
    }
    if let Some(cache) = object.get("cache") {
        crate::cache::validate_json(cache)?;
    }
    Ok(())
}

fn validate_upstream_url(raw: &str, allow_private_upstreams: bool) -> Result<(), String> {
    let url = reqwest::Url::parse(raw).map_err(|error| format!("invalid upstream URL: {error}"))?;
    if url.scheme() != "https" {
        return Err("upstream URL must use https".to_owned());
    }
    let host = url.host_str().ok_or_else(|| "upstream URL must include a host".to_owned())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("upstream URL must not contain credentials".to_owned());
    }
    crate::net::ensure_allowed_host(host, allow_private_upstreams)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Method, Request};
    use http_body_util::BodyExt;
    use serde_json::json;
    use tempfile::TempDir;
    use tower::ServiceExt;

    async fn test_app() -> (TempDir, Router) {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = crate::config::Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            log_level: "error".to_owned(),
            storage_path: dir.path().join("blobs").to_string_lossy().into_owned(),
            database_path: dir.path().join("vectra.db").to_string_lossy().into_owned(),
            allow_private_upstreams: false,
        };
        let state = AppState::new(config).await.expect("state");
        (dir, router().with_state(state))
    }

    async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        let payload = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                value.to_string()
            }
            None => String::new(),
        };
        let request = builder.body(Body::from(payload)).expect("request");
        let response = app.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = response.into_body().collect().await.expect("body").to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json response")
        };
        (status, value)
    }

    #[tokio::test]
    async fn repository_crud_roundtrip() {
        let (_dir, app) = test_app().await;

        let (status, created) = send(
            &app,
            Method::POST,
            "/repositories",
            Some(json!({
                "name": "npmjs",
                "format": "npm",
                "kind": "proxy",
                "config": {"upstream": {"url": "https://registry.npmjs.org"}}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["id"].as_str().expect("id").to_owned();
        assert_eq!(created["name"], "npmjs");
        assert_eq!(created["config"]["upstream"]["url"], "https://registry.npmjs.org");

        let (status, listed) = send(&app, Method::GET, "/repositories", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["items"][0]["id"], id);

        let (status, fetched) = send(&app, Method::GET, &format!("/repositories/{id}"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fetched["name"], "npmjs");

        let (status, updated) = send(
            &app,
            Method::PATCH,
            &format!("/repositories/{id}"),
            Some(json!({
                "name": "npm-main",
                "config": {"upstream_url": "https://registry.example.com"}
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(updated["name"], "npm-main");
        assert_eq!(updated["config"]["upstream_url"], "https://registry.example.com");

        let (status, _) = send(&app, Method::DELETE, &format!("/repositories/{id}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send(&app, Method::GET, &format!("/repositories/{id}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(&app, Method::DELETE, &format!("/repositories/{id}"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn rejects_invalid_repositories() {
        let (_dir, app) = test_app().await;

        let cases = [
            (json!({"name": "x", "format": "maven", "kind": "proxy"}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "npm", "kind": "mirror"}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "bad name", "format": "npm", "kind": "proxy"}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "npm", "kind": "proxy", "config": []}), StatusCode::UNPROCESSABLE_ENTITY),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy",
                       "config": {"upstream": {"url": "http://registry.npmjs.org"}}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy",
                       "config": {"upstream_url": "https://user:pass@registry.npmjs.org"}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy",
                       "config": {"upstream": {"url": "https://10.0.0.5"}}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy",
                       "config": {"upstream": {"url": "https://169.254.169.254"}}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy", "config": {"cache": []}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy",
                       "config": {"cache": {"metadata_ttl_seconds": 86_401}}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy",
                       "config": {"cache": {"metadata_max_bytes": 512}}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                json!({"name": "x", "format": "npm", "kind": "proxy",
                       "config": {"cache": {"stale_on_error": "yes"}}}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ];

        for (payload, expected) in cases {
            let (status, body) = send(&app, Method::POST, "/repositories", Some(payload.clone())).await;
            assert_eq!(status, expected, "payload: {payload}, body: {body}");
        }

        let valid = json!({"name": "npmjs", "format": "npm", "kind": "proxy"});
        let (status, _) = send(&app, Method::POST, "/repositories", Some(valid.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = send(&app, Method::POST, "/repositories", Some(valid)).await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    }

    #[tokio::test]
    async fn update_requires_fields_and_repository() {
        let (_dir, app) = test_app().await;

        let (status, _) = send(
            &app,
            Method::PATCH,
            "/repositories/missing",
            Some(json!({"name": "renamed"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (_, created) =
            send(&app, Method::POST, "/repositories", Some(json!({"name": "a", "format": "npm", "kind": "proxy"}))).await;
        let id = created["id"].as_str().expect("id");

        let (status, _) = send(&app, Method::PATCH, &format!("/repositories/{id}"), Some(json!({}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, _) = send(
            &app,
            Method::PATCH,
            &format!("/repositories/{id}"),
            Some(json!({"format": "maven"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, _) = send(
            &app,
            Method::PATCH,
            &format!("/repositories/{id}"),
            Some(json!({"kind": "hosted"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
}
