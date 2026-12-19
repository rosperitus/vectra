use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::AppState;

const REPOSITORY_FORMATS: [&str; 4] = ["npm", "pypi", "go", "cargo"];
const REPOSITORY_KINDS: [&str; 3] = ["proxy", "hosted", "group"];
/// A group fans a read out to its members; more would make one request fan out
/// unboundedly.
const MAX_GROUP_MEMBERS: usize = 32;
/// Every proxied name is matched against each pattern.
const MAX_EXCLUDE_PATTERNS: usize = 256;

#[derive(Serialize)]
pub struct HealthResponse {
    status: &'static str,
    service: &'static str,
    version: &'static str,
}

pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok", service: "vectra", version: env!("CARGO_PKG_VERSION") })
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

pub fn router(state: &AppState) -> Router<AppState> {
    let control_plane = Router::new()
        .route("/repositories", get(list_repositories).post(create_repository))
        .route(
            "/repositories/{id}",
            get(get_repository).patch(update_repository).delete(delete_repository),
        )
        .route("/tokens", get(list_tokens).post(create_token))
        .route("/tokens/{id}", delete(delete_token))
        .route("/tokens/{id}/rotate", post(rotate_token))
        .route("/maintenance/gc", post(run_gc))
        .route("/maintenance/audit", post(run_audit))
        .route("/maintenance/repair", post(run_repair))
        .route("/maintenance/evict", post(run_evict))
        .route("/maintenance/backup", post(run_backup))
        .route("/maintenance/backup/release", post(release_backup))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::require_admin,
        ));
    Router::new().route("/system/health", get(health)).merge(control_plane)
}

/// Control-plane failure: rendered as `{"error": message}` by the JSON API
/// and as a notice by the admin UI.
#[derive(Debug)]
pub(crate) struct ApiError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(serde_json::json!({ "error": self.message }))).into_response()
    }
}

fn api_error(status: StatusCode, message: impl Into<String>) -> ApiError {
    ApiError { status, message: message.into() }
}

fn unprocessable(message: String) -> ApiError {
    api_error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

fn database_error(error: sqlx::Error, context: &'static str) -> ApiError {
    tracing::error!(%error, context, "database operation failed");
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "database operation failed")
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(database) if database.is_unique_violation())
}

#[derive(Deserialize)]
pub(crate) struct CreateRepository {
    pub(crate) name: String,
    pub(crate) format: String,
    pub(crate) kind: String,
    #[serde(default = "empty_config")]
    pub(crate) config: Value,
}

#[derive(Deserialize)]
pub(crate) struct UpdateRepository {
    pub(crate) name: Option<String>,
    pub(crate) format: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) config: Option<Value>,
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
pub(crate) struct RepositoryResponse {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) format: String,
    pub(crate) kind: String,
    pub(crate) config: Value,
    pub(crate) created_at: String,
}

/// `?q=` filters by a case-insensitive substring of the name; `limit` and
/// `offset` page through the matches. Without `limit` every match is returned.
#[derive(Deserialize, Default)]
pub(crate) struct ListQuery {
    #[serde(default)]
    pub(crate) q: String,
    pub(crate) limit: Option<u32>,
    #[serde(default)]
    pub(crate) offset: u32,
}

impl ListQuery {
    /// `LIKE` pattern for the search term, with wildcards in it escaped.
    pub(crate) fn pattern(&self) -> String {
        let term = self.q.trim().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        format!("%{term}%")
    }

    /// SQLite treats a negative `LIMIT` as unbounded.
    pub(crate) fn sql_limit(&self) -> i64 {
        self.limit.map_or(i64::MAX, i64::from)
    }
}

/// One page of a list plus the number of matches across all pages.
#[derive(Serialize)]
pub(crate) struct Page<T> {
    pub(crate) items: Vec<T>,
    pub(crate) total: i64,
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
        "SELECT id, name, format, kind, config, created_at FROM repositories WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await
    .map_err(|error| database_error(error, "failed to load repository"))
}

pub(crate) async fn load_repository(
    state: &AppState,
    id: &str,
) -> Result<Option<RepositoryResponse>, ApiError> {
    Ok(fetch_repository(state, id).await?.map(into_response))
}

pub(crate) async fn load_repositories(
    state: &AppState,
    query: &ListQuery,
) -> Result<Page<RepositoryResponse>, ApiError> {
    let pattern = query.pattern();
    let rows = sqlx::query_as::<_, RepositoryRow>(
        "SELECT id, name, format, kind, config, created_at FROM repositories \
         WHERE lower(name) LIKE lower($1) ESCAPE '\\' ORDER BY name LIMIT $2 OFFSET $3",
    )
    .bind(&pattern)
    .bind(query.sql_limit())
    .bind(i64::from(query.offset))
    .fetch_all(&state.db)
    .await
    .map_err(|error| database_error(error, "failed to list repositories"))?;
    let total = sqlx::query_scalar("SELECT count(*) FROM repositories WHERE lower(name) LIKE lower($1) ESCAPE '\\'")
        .bind(&pattern)
        .fetch_one(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to count repositories"))?;
    Ok(Page { items: rows.into_iter().map(into_response).collect(), total })
}

async fn list_repositories(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Page<RepositoryResponse>>, ApiError> {
    load_repositories(&state, &query).await.map(Json)
}

async fn create_repository(
    State(state): State<AppState>,
    Json(input): Json<CreateRepository>,
) -> Result<(StatusCode, Json<RepositoryResponse>), ApiError> {
    Ok((StatusCode::CREATED, Json(insert_repository(&state, input).await?)))
}

pub(crate) async fn insert_repository(
    state: &AppState,
    input: CreateRepository,
) -> Result<RepositoryResponse, ApiError> {
    let name = input.name.trim();
    validate_name(name)?;
    validate_format(&input.format)?;
    validate_reserved(name, &input.format)?;
    validate_kind(&input.kind)?;
    validate_config(&input.config, &input.format, &input.kind, state.config.allow_private_upstreams).map_err(unprocessable)?;
    validate_group(state, None, &input.format, &input.kind, &input.config).await?;

    let id = uuid::Uuid::new_v4().to_string();
    let config = serde_json::to_string(&input.config)
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "config serialization failed"))?;

    let result = sqlx::query(
        "INSERT INTO repositories (id, name, format, kind, config) VALUES ($1, $2, $3, $4, $5)",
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

    let row = fetch_repository(state, &id)
        .await?
        .ok_or_else(|| api_error(StatusCode::INTERNAL_SERVER_ERROR, "created repository is missing"))?;
    Ok(into_response(row))
}

/// Repositories declared in a JSON file, applied at startup
/// (`VECTRA_REPOSITORIES_FILE`): `{"repositories": [{name, format, kind,
/// config}]}`, with group members listed by name. A missing repository is
/// created and one that differs is updated, through the same validation as
/// the API; repositories absent from the file are left alone. Returns what
/// changed, as `created <name>` / `updated <name>`.
pub(crate) async fn provision_repositories(state: &AppState, path: &str) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RepositoriesFile {
        repositories: Vec<CreateRepository>,
    }
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    let file: RepositoriesFile = serde_json::from_str(&text).map_err(|error| format!("{path}: {error}"))?;
    let mut names = std::collections::HashSet::new();
    if let Some(repeated) = file.repositories.iter().find(|r| !names.insert(r.name.trim())) {
        return Err(format!("{path}: repository {} is listed twice", repeated.name));
    }
    // Groups last, so their members exist when they are resolved.
    let (groups, others): (Vec<_>, Vec<_>) = file.repositories.into_iter().partition(|r| r.kind == "group");
    let mut changes = Vec::new();
    for mut wanted in others.into_iter().chain(groups) {
        let name = wanted.name.trim().to_owned();
        let failed = |message: String| format!("{path}: repository {name}: {message}");
        if wanted.kind == "group" {
            let Some(Value::Array(members)) = wanted.config.get("members") else {
                return Err(failed("groups need config.members: an array of repository names".to_owned()));
            };
            let mut ids = Vec::with_capacity(members.len());
            for member in members {
                let member = member.as_str().ok_or_else(|| failed("config.members must list repository names".to_owned()))?;
                let id: Option<String> = sqlx::query_scalar("SELECT id FROM repositories WHERE name = $1 AND format = $2")
                    .bind(member).bind(&wanted.format)
                    .fetch_optional(&state.db).await
                    .map_err(|error| failed(error.to_string()))?;
                ids.push(Value::String(id.ok_or_else(|| failed(format!("no {} repository named {member}", wanted.format)))?));
            }
            wanted.config["members"] = Value::Array(ids);
        }
        let existing = sqlx::query_as::<_, RepositoryRow>(
            "SELECT id, name, format, kind, config, created_at FROM repositories WHERE name = $1",
        )
        .bind(&name)
        .fetch_optional(&state.db)
        .await
        .map_err(|error| failed(error.to_string()))?;
        match existing {
            None => {
                insert_repository(state, wanted).await.map_err(|error| failed(error.message))?;
                changes.push(format!("created {name}"));
            }
            Some(row) => {
                let current: Value = serde_json::from_str(&row.config).unwrap_or_else(|_| empty_config());
                if row.format == wanted.format && row.kind == wanted.kind && current == wanted.config {
                    continue;
                }
                let update = UpdateRepository {
                    name: None,
                    format: Some(wanted.format),
                    kind: Some(wanted.kind),
                    config: Some(wanted.config),
                };
                apply_update(state, &row.id, update).await.map_err(|error| failed(error.message))?;
                changes.push(format!("updated {name}"));
            }
        }
    }
    Ok(changes)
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

pub(crate) async fn update_repository(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<UpdateRepository>,
) -> Result<Json<RepositoryResponse>, ApiError> {
    apply_update(&state, &id, input).await.map(Json)
}

/// Replaces a group's member list; used by the admin UI member form.
pub(crate) async fn set_group_members(
    state: &AppState,
    id: &str,
    members: Vec<String>,
) -> Result<(), ApiError> {
    let input = UpdateRepository {
        name: None,
        format: None,
        kind: None,
        config: Some(serde_json::json!({ "members": members })),
    };
    apply_update(state, id, input).await.map(|_| ())
}

async fn apply_update(
    state: &AppState,
    id: &str,
    input: UpdateRepository,
) -> Result<RepositoryResponse, ApiError> {
    if input.name.is_none() && input.format.is_none() && input.kind.is_none() && input.config.is_none() {
        return Err(unprocessable("no fields to update".to_owned()));
    }

    let existing = fetch_repository(state, id)
        .await?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "repository not found"))?;

    let name = input.name.unwrap_or(existing.name);
    let format = input.format.unwrap_or(existing.format);
    let kind = input.kind.unwrap_or(existing.kind);
    validate_name(name.trim())?;
    validate_format(&format)?;
    validate_reserved(name.trim(), &format)?;
    validate_kind(&kind)?;
    let config = match input.config {
        Some(value) => value,
        None => serde_json::from_str(&existing.config).unwrap_or_else(|_| empty_config()),
    };
    validate_config(&config, &format, &kind, state.config.allow_private_upstreams).map_err(unprocessable)?;
    validate_group(state, Some(&existing.id), &format, &kind, &config).await?;
    let config = serde_json::to_string(&config)
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "config serialization failed"))?;

    let result = sqlx::query(
        "UPDATE repositories SET name = $1, format = $2, kind = $3, config = $4 WHERE id = $5",
    )
    .bind(name.trim())
    .bind(&format)
    .bind(&kind)
    .bind(&config)
    .bind(id)
    .execute(&state.db)
    .await;

    match result {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error) => {
            return Err(api_error(StatusCode::CONFLICT, "repository name already exists"));
        }
        Err(error) => return Err(database_error(error, "failed to update repository")),
    }

    let row = fetch_repository(state, id)
        .await?
        .ok_or_else(|| api_error(StatusCode::INTERNAL_SERVER_ERROR, "updated repository is missing"))?;
    Ok(into_response(row))
}

async fn delete_repository(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    remove_repository(&state, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn remove_repository(state: &AppState, id: &str) -> Result<(), ApiError> {
    let result = sqlx::query("DELETE FROM repositories WHERE id = $1")
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to delete repository"))?;
    if result.rows_affected() == 0 {
        return Err(api_error(StatusCode::NOT_FOUND, "repository not found"));
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct CreateToken {
    pub(crate) name: String,
    #[serde(default = "default_token_scope")]
    pub(crate) scope: String,
    pub(crate) repository_id: Option<String>,
    #[serde(default)]
    pub(crate) expires_at: Option<String>,
}

fn default_token_scope() -> String {
    "admin".to_owned()
}

#[derive(Serialize, sqlx::FromRow)]
pub(crate) struct TokenRow {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) scope: String,
    pub(crate) repository_id: Option<String>,
    pub(crate) created_at: String,
    pub(crate) expires_at: Option<String>,
    pub(crate) last_used_at: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct CreatedToken {
    #[serde(flatten)]
    pub(crate) details: TokenRow,
    /// Plaintext token, returned only once at creation time.
    pub(crate) token: String,
}


const TOKEN_SCOPES: [&str; 3] = ["admin", "repository", "publish"];

fn generate_token() -> String {
    format!(
        "vct_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Accepts `YYYY-MM-DD` (end of that day, UTC) or an RFC 3339 timestamp with
/// `Z` or an offset; SQLite validates and normalizes it to UTC so stored
/// values compare correctly as text against `strftime(..., 'now')`.
async fn normalize_expires_at(state: &AppState, value: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let invalid = || unprocessable("expires_at must be YYYY-MM-DD or an RFC 3339 timestamp (e.g. 2026-12-31T23:59:59Z)".to_owned());
    // Require a calendar date prefix: SQLite also takes `now` and Julian day numbers.
    let b = value.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' || !b[..4].iter().chain(&b[5..7]).chain(&b[8..10]).all(u8::is_ascii_digit) {
        return Err(invalid());
    }
    let value = if b.len() == 10 { format!("{value}T23:59:59Z") } else { value.to_owned() };
    let normalized: Option<String> = sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', $1)")
        .bind(&value)
        .fetch_one(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to validate expires_at"))?;
    normalized.map(Some).ok_or_else(invalid)
}

pub(crate) async fn load_tokens(state: &AppState, query: &ListQuery) -> Result<Page<TokenRow>, ApiError> {
    let pattern = query.pattern();
    let items = sqlx::query_as::<_, TokenRow>(
        "SELECT id, name, scope, repository_id, created_at, expires_at, last_used_at FROM auth_tokens \
         WHERE lower(name) LIKE lower($1) ESCAPE '\\' ORDER BY name LIMIT $2 OFFSET $3",
    )
    .bind(&pattern)
    .bind(query.sql_limit())
    .bind(i64::from(query.offset))
    .fetch_all(&state.db)
    .await
    .map_err(|error| database_error(error, "failed to list tokens"))?;
    let total = sqlx::query_scalar("SELECT count(*) FROM auth_tokens WHERE lower(name) LIKE lower($1) ESCAPE '\\'")
        .bind(&pattern)
        .fetch_one(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to count tokens"))?;
    Ok(Page { items, total })
}

async fn list_tokens(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Page<TokenRow>>, ApiError> {
    load_tokens(&state, &query).await.map(Json)
}

async fn create_token(
    State(state): State<AppState>,
    Json(input): Json<CreateToken>,
) -> Result<(StatusCode, Json<CreatedToken>), ApiError> {
    Ok((StatusCode::CREATED, Json(insert_token(&state, input).await?)))
}

pub(crate) async fn insert_token(state: &AppState, input: CreateToken) -> Result<CreatedToken, ApiError> {
    let name = input.name.trim();
    validate_name(name)?;
    if !TOKEN_SCOPES.contains(&input.scope.as_str()) {
        return Err(unprocessable(format!(
            "unsupported token scope '{}'; expected one of: {}",
            input.scope,
            TOKEN_SCOPES.join(", ")
        )));
    }

    let repository_id = match input.scope.as_str() {
        scope @ ("repository" | "publish") => {
            let repository_id = input
                .repository_id
                .ok_or_else(|| unprocessable(format!("{scope} scope requires repository_id")))?;
            let exists: i64 =
                sqlx::query_scalar("SELECT count(*) FROM repositories WHERE id = $1")
                    .bind(&repository_id)
                    .fetch_one(&state.db)
                    .await
                    .map_err(|error| database_error(error, "failed to load repository"))?;
            if exists == 0 {
                return Err(unprocessable("repository_id does not exist".to_owned()));
            }
            Some(repository_id)
        }
        _ => {
            if input.repository_id.is_some() {
                return Err(unprocessable(
                    "admin scope must not include repository_id".to_owned(),
                ));
            }
            None
        }
    };

    let expires_at = normalize_expires_at(state, input.expires_at.as_deref()).await?;

    let id = uuid::Uuid::new_v4().to_string();
    let secret = generate_token();
    let result = sqlx::query(
        "INSERT INTO auth_tokens (id, name, token_hash, scope, repository_id, expires_at) VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&id)
    .bind(name)
    .bind(crate::auth::token_hash(&secret))
    .bind(&input.scope)
    .bind(&repository_id)
    .bind(&expires_at)
    .execute(&state.db)
    .await;

    match result {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error) => {
            return Err(api_error(StatusCode::CONFLICT, "token name already exists"));
        }
        Err(error) => return Err(database_error(error, "failed to create token")),
    }
    crate::auth::mark_enabled(state);

    let row = sqlx::query_as::<_, TokenRow>(
        "SELECT id, name, scope, repository_id, created_at, expires_at, last_used_at FROM auth_tokens WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .map_err(|error| database_error(error, "failed to load created token"))?;
    Ok(CreatedToken { details: row, token: secret })
}

async fn delete_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    remove_token(&state, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn remove_token(state: &AppState, id: &str) -> Result<(), ApiError> {
    let result = sqlx::query("DELETE FROM auth_tokens WHERE id = $1")
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to delete token"))?;
    if result.rows_affected() == 0 {
        return Err(api_error(StatusCode::NOT_FOUND, "token not found"));
    }
    Ok(())
}

async fn rotate_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CreatedToken>, ApiError> {
    Ok(Json(rotate_token_inner(&state, &id).await?))
}

pub(crate) async fn rotate_token_inner(state: &AppState, id: &str) -> Result<CreatedToken, ApiError> {
    let exists: Option<String> = sqlx::query_scalar("SELECT id FROM auth_tokens WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to load token"))?;
    if exists.is_none() {
        return Err(api_error(StatusCode::NOT_FOUND, "token not found"));
    }
    let secret = generate_token();
    sqlx::query("UPDATE auth_tokens SET token_hash = $1, last_used_at = NULL WHERE id = $2")
        .bind(crate::auth::token_hash(&secret))
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(|error| database_error(error, "failed to rotate token"))?;
    let row = sqlx::query_as::<_, TokenRow>(
        "SELECT id, name, scope, repository_id, created_at, expires_at, last_used_at FROM auth_tokens WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await
    .map_err(|error| database_error(error, "failed to load rotated token"))?;
    Ok(CreatedToken { details: row, token: secret })
}

async fn run_gc(
    State(state): State<AppState>,
) -> Result<Json<crate::storage::StorageGcReport>, ApiError> {
    crate::maintenance::run_once(&state)
        .await
        .map(Json)
        .map_err(|error| maintenance_error(error, "garbage collection failed"))
}

async fn run_audit(
    State(state): State<AppState>,
) -> Result<Json<crate::storage::StorageAuditReport>, ApiError> {
    crate::maintenance::audit_once(&state)
        .await
        .map(Json)
        .map_err(|error| maintenance_error(error, "storage audit failed"))
}

async fn run_repair(
    State(state): State<AppState>,
) -> Result<Json<crate::storage::StorageRepairReport>, ApiError> {
    crate::maintenance::repair_once(&state)
        .await
        .map(Json)
        .map_err(|error| maintenance_error(error, "storage repair failed"))
}

async fn run_evict(State(state): State<AppState>) -> Result<Json<crate::maintenance::EvictionPass>, ApiError> {
    crate::maintenance::evict_and_collect(&state)
        .await
        .map(Json)
        .map_err(|error| maintenance_error(error, "cache eviction failed"))
}

/// `?hold_seconds=` overrides `VECTRA_BACKUP_HOLD_SECONDS` for this snapshot.
#[derive(Deserialize, Default)]
struct BackupParams {
    hold_seconds: Option<u64>,
}

async fn run_backup(
    State(state): State<AppState>,
    Query(params): Query<BackupParams>,
) -> Result<Json<crate::backup::BackupReport>, ApiError> {
    crate::backup::snapshot(&state, None, params.hold_seconds)
        .await
        .map(Json)
        .map_err(|error| match error {
            crate::backup::BackupError::Unsupported => api_error(StatusCode::NOT_IMPLEMENTED, error.to_string()),
            error => {
                tracing::error!(%error, "database backup failed");
                api_error(StatusCode::INTERNAL_SERVER_ERROR, "database backup failed")
            }
        })
}

#[derive(Serialize)]
struct CollectionState {
    collection_paused: bool,
    collection_paused_seconds: Option<u64>,
}

fn collection_state(state: &AppState) -> CollectionState {
    CollectionState {
        collection_paused: state.backup.collection_paused(),
        collection_paused_seconds: state.backup.remaining().map(|left| left.as_secs()),
    }
}

async fn release_backup(State(state): State<AppState>) -> Json<CollectionState> {
    state.backup.release();
    crate::observability::record_collection_paused(false);
    Json(collection_state(&state))
}

fn maintenance_error(error: crate::storage::StorageError, context: &'static str) -> ApiError {
    tracing::error!(%error, context, "maintenance operation failed");
    api_error(StatusCode::INTERNAL_SERVER_ERROR, context)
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

/// `/cargo/index/`, `/cargo/api/`, `/pypi/simple/` and `/pypi/files/` address
/// the single proxy of their format, so a repository by those names could never
/// be reached at `/<format>/<name>/`.
fn validate_reserved(name: &str, format: &str) -> Result<(), ApiError> {
    if format == "cargo" && matches!(name, "index" | "api")
        || format == "pypi" && matches!(name, "simple" | "files")
        || format == "go" && name == "sumdb"
    {
        return Err(unprocessable(format!("'{name}' is reserved for {format} repositories")));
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

fn validate_config(config: &Value, format: &str, kind: &str, allow_private_upstreams: bool) -> Result<(), String> {
    let Value::Object(object) = config else {
        return Err("config must be a JSON object".to_owned());
    };
    if let Some(days) = object.get("min_release_age_days") {
        if format != "npm" || kind != "proxy" {
            return Err("min_release_age_days is only valid for npm proxy repositories".to_owned());
        }
        if !days.as_u64().is_some_and(|days| (1..=365).contains(&days)) {
            return Err("min_release_age_days must be an integer from 1 to 365".to_owned());
        }
    }
    if let Some(allow) = object.get("min_release_age_allow") {
        if !object.contains_key("min_release_age_days") {
            return Err("min_release_age_allow needs min_release_age_days".to_owned());
        }
        let valid = allow.as_array().is_some_and(|entries| {
            entries.len() <= MAX_EXCLUDE_PATTERNS
                && entries.iter().all(|entry| {
                    entry.as_str().is_some_and(|entry| {
                        let (name, version) = crate::data_plane::split_allow_entry(entry);
                        (1..=256).contains(&entry.len()) && !name.is_empty() && version != Some("")
                    })
                })
        });
        if !valid {
            return Err(format!(
                "min_release_age_allow must be an array of at most {MAX_EXCLUDE_PATTERNS} entries: name or name@version patterns"
            ));
        }
    }
    if let Some(exclude) = object.get("exclude") {
        if kind != "proxy" {
            return Err("exclude is only valid for proxy repositories".to_owned());
        }
        let Value::Array(patterns) = exclude else {
            return Err("exclude must be an array of name patterns".to_owned());
        };
        if patterns.len() > MAX_EXCLUDE_PATTERNS {
            return Err(format!("exclude may list at most {MAX_EXCLUDE_PATTERNS} patterns"));
        }
        if !patterns.iter().all(|p| p.as_str().is_some_and(|p| (1..=256).contains(&p.len()))) {
            return Err("exclude entries must be name patterns of 1 to 256 characters".to_owned());
        }
    }
    if let Some(upstream) = object.get("upstream") {
        let Value::Object(upstream) = upstream else {
            return Err("upstream must be a JSON object".to_owned());
        };
        match upstream.get("url") {
            Some(Value::String(url)) => validate_upstream_url(url, allow_private_upstreams)?,
            Some(_) => return Err("upstream.url must be a string".to_owned()),
            None => return Err("upstream.url is required".to_owned()),
        }
        if let Some(download) = upstream.get("download_url") {
            let Value::String(download) = download else {
                return Err("upstream.download_url must be a string".to_owned());
            };
            // Markers such as `{crate}` only appear after the origin.
            validate_upstream_url(download.split('{').next().unwrap_or_default(), allow_private_upstreams)?;
        }
        if let Some(auth) = upstream.get("auth") {
            let auth: crate::data_plane::UpstreamAuth = serde_json::from_value(auth.clone())
                .map_err(|_| "upstream.auth must be {\"type\": \"bearer\" or \"basic\", \"env\": \"VECTRA_UPSTREAM_...\"}".to_owned())?;
            // Also checks that the variable is set, so a typo fails here and not on the first request.
            auth.header()?;
        }
        if let Some(hosts) = upstream.get("file_hosts") {
            let Value::Array(hosts) = hosts else {
                return Err("upstream.file_hosts must be an array of host names".to_owned());
            };
            for host in hosts {
                let Some(host) = host.as_str().filter(|host| {
                    !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                }) else {
                    return Err("upstream.file_hosts entries must be bare host names".to_owned());
                };
                crate::net::ensure_allowed_host(host, allow_private_upstreams)?;
            }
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
    if let Some(value) = object.get("max_publish_bytes") {
        let Some(n) = value.as_u64() else {
            return Err("max_publish_bytes must be an integer".to_owned());
        };
        if n == 0 || n > crate::npm_hosted::MAX_PUBLISH_BYTES_CEILING as u64 {
            return Err(format!(
                "max_publish_bytes must be between 1 and {}",
                crate::npm_hosted::MAX_PUBLISH_BYTES_CEILING
            ));
        }
    }
    if let Some(value) = object.get("max_upload_bytes") {
        let Some(n) = value.as_u64() else {
            return Err("max_upload_bytes must be an integer".to_owned());
        };
        if n == 0 || n > crate::pypi_hosted::MAX_UPLOAD_BYTES_CEILING as u64 {
            return Err(format!(
                "max_upload_bytes must be between 1 and {}",
                crate::pypi_hosted::MAX_UPLOAD_BYTES_CEILING
            ));
        }
    }
    Ok(())
}

/// Groups read from an ordered list of repositories of their own format. The
/// members are checked here rather than in [`validate_config`] because they
/// need the database: existence, format, nesting and duplicates.
async fn validate_group(
    state: &AppState,
    id: Option<&str>,
    format: &str,
    kind: &str,
    config: &Value,
) -> Result<(), ApiError> {
    let members = config.get("members");
    if kind != "group" {
        if members.is_some() {
            return Err(unprocessable("config.members is only valid for group repositories".to_owned()));
        }
        return Ok(());
    }
    if config.get("upstream").is_some() || config.get("upstream_url").is_some() {
        return Err(unprocessable("a group reads from its members; remove upstream".to_owned()));
    }
    let Some(Value::Array(items)) = members else {
        return Err(unprocessable(
            "groups need config.members: an ordered array of repository ids".to_owned(),
        ));
    };
    if items.is_empty() {
        return Err(unprocessable("config.members must not be empty".to_owned()));
    }
    if items.len() > MAX_GROUP_MEMBERS {
        return Err(unprocessable(format!(
            "config.members may list at most {MAX_GROUP_MEMBERS} repositories"
        )));
    }
    let mut ids: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(member) = item else {
            return Err(unprocessable("config.members must contain repository ids as strings".to_owned()));
        };
        if member.is_empty() {
            return Err(unprocessable("config.members must not contain empty ids".to_owned()));
        }
        if Some(member.as_str()) == id {
            return Err(unprocessable("a group cannot contain itself".to_owned()));
        }
        if ids.contains(&member.as_str()) {
            return Err(unprocessable(format!("config.members lists '{member}' twice")));
        }
        ids.push(member);
    }
    for member in ids {
        let row = sqlx::query_as::<_, (String, String)>("SELECT format, kind FROM repositories WHERE id = $1")
            .bind(member)
            .fetch_optional(&state.db)
            .await
            .map_err(|error| database_error(error, "failed to validate group member"))?;
        let Some((member_format, member_kind)) = row else {
            return Err(unprocessable(format!("member '{member}' does not exist")));
        };
        if member_format != format {
            return Err(unprocessable(format!(
                "member '{member}' is a {member_format} repository, not {format}"
            )));
        }
        if member_kind == "group" {
            return Err(unprocessable(format!("member '{member}' is a group; groups cannot be nested")));
        }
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

    async fn test_app_with(
        admin_token: Option<&str>,
        allow_private_upstreams: bool,
    ) -> (TempDir, AppState, Router) {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = crate::config::Config {
            host: "127.0.0.1".to_owned(),
            port: 0,
            log_level: "error".to_owned(),
            storage_path: dir.path().join("blobs").to_string_lossy().into_owned(),
            s3: None,
            database_path: dir.path().join("vectra.db").to_string_lossy().into_owned(),
            allow_private_upstreams,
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
        let app = router(&state).with_state(state.clone());
        (dir, state, app)
    }

    async fn test_app() -> (TempDir, AppState, Router) {
        test_app_with(None, false).await
    }

    async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        send_auth(app, method, uri, body, None).await
    }

    async fn send_auth(
        app: &Router,
        method: Method,
        uri: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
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
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, value)
    }

    #[tokio::test]
    async fn repository_list_searches_and_pages() {
        let (_dir, _state, app) = test_app().await;
        for name in ["b_1", "bx1", "c1"] {
            let payload = json!({"name": name, "format": "npm", "kind": "hosted"});
            let (status, _) = send(&app, Method::POST, "/repositories", Some(payload)).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let names = |body: &Value| -> Vec<String> {
            body["items"].as_array().unwrap().iter().map(|item| item["name"].as_str().unwrap().to_owned()).collect()
        };

        let (_, all) = send(&app, Method::GET, "/repositories", None).await;
        assert_eq!((names(&all).len(), all["total"].clone()), (3, json!(3)));

        // `_` is a literal, not a LIKE wildcard; matching ignores ASCII case.
        let (_, found) = send(&app, Method::GET, "/repositories?q=B_", None).await;
        assert_eq!((names(&found), found["total"].clone()), (vec!["b_1".to_owned()], json!(1)));

        let (_, page) = send(&app, Method::GET, "/repositories?limit=1&offset=1", None).await;
        assert_eq!((names(&page), page["total"].clone()), (vec!["bx1".to_owned()], json!(3)));
    }

    #[tokio::test]
    async fn cargo_route_names_are_reserved_and_publish_tokens_need_a_repository() {
        let (_dir, _state, app) = test_app().await;
        for (name, format) in [("index", "cargo"), ("api", "cargo"), ("simple", "pypi"), ("files", "pypi"), ("sumdb", "go")] {
            let payload = json!({"name": name, "format": format, "kind": "hosted"});
            let (status, _) = send(&app, Method::POST, "/repositories", Some(payload)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        }
        let payload = json!({"name": "index", "format": "npm", "kind": "hosted"});
        assert_eq!(send(&app, Method::POST, "/repositories", Some(payload)).await.0, StatusCode::CREATED);

        let (status, body) = send(&app, Method::POST, "/tokens", Some(json!({"name": "p", "scope": "publish"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body["error"].as_str().unwrap().contains("publish scope requires repository_id"));
    }

    #[tokio::test]
    async fn repository_crud_roundtrip() {
        let (_dir, _state, app) = test_app().await;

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
    async fn repositories_file_creates_updates_and_resolves_group_members_by_name() {
        let (dir, state, app) = test_app().await;
        let path = dir.path().join("repositories.json");
        let write = |value: Value| std::fs::write(&path, value.to_string()).unwrap();
        let path = path.to_str().unwrap().to_owned();
        let declared = json!({"repositories": [
            {"name": "npm", "format": "npm", "kind": "group", "config": {"members": ["internal", "npmjs"]}},
            {"name": "npmjs", "format": "npm", "kind": "proxy", "config": {"exclude": ["@acme/*"]}},
            {"name": "internal", "format": "npm", "kind": "hosted"}
        ]});
        write(declared.clone());
        let changes = provision_repositories(&state, &path).await.unwrap();
        assert_eq!(changes, ["created npmjs", "created internal", "created npm"]);
        let (_, listed) = send(&app, Method::GET, "/repositories", None).await;
        let id = |name: &str| listed["items"].as_array().unwrap().iter().find(|r| r["name"] == name).unwrap()["id"].clone();
        let group = listed["items"].as_array().unwrap().iter().find(|r| r["name"] == "npm").unwrap();
        assert_eq!(group["config"]["members"], json!([id("internal"), id("npmjs")]));

        assert!(provision_repositories(&state, &path).await.unwrap().is_empty(), "an unchanged file changes nothing");
        let mut changed = declared.clone();
        changed["repositories"][1]["config"] = json!({"min_release_age_days": 3});
        write(changed);
        assert_eq!(provision_repositories(&state, &path).await.unwrap(), ["updated npmjs"]);

        for (bad, expected) in [
            (json!({"repositories": [{"name": "g", "format": "npm", "kind": "group", "config": {"members": ["missing"]}}]}), "no npm repository named missing"),
            (json!({"repositories": [{"name": "x", "format": "npm", "kind": "proxy", "config": {"exclude": "nope"}}]}), "repository x: exclude"),
            (json!({"repositories": [{"name": "x", "format": "npm", "kind": "proxy"}, {"name": "x", "format": "npm", "kind": "hosted"}]}), "listed twice"),
            (json!({"repos": []}), "unknown field"),
        ] {
            write(bad);
            let error = provision_repositories(&state, &path).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn rejects_invalid_repositories() {
        let (_dir, _state, app) = test_app().await;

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
            (json!({"name": "x", "format": "npm", "kind": "proxy", "config": {"exclude": "@acme/*"}}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "npm", "kind": "proxy", "config": {"exclude": [""]}}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "npm", "kind": "hosted", "config": {"exclude": ["@acme/*"]}}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "npm", "kind": "proxy", "config": {"min_release_age_days": 0}}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "pypi", "kind": "proxy", "config": {"min_release_age_days": 3}}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "npm", "kind": "proxy", "config": {"min_release_age_allow": ["demo"]}}), StatusCode::UNPROCESSABLE_ENTITY),
            (json!({"name": "x", "format": "npm", "kind": "proxy", "config": {"min_release_age_days": 3, "min_release_age_allow": ["demo@"]}}), StatusCode::UNPROCESSABLE_ENTITY),
        ];

        for (payload, expected) in cases {
            let (status, body) = send(&app, Method::POST, "/repositories", Some(payload.clone())).await;
            assert_eq!(status, expected, "payload: {payload}, body: {body}");
        }

        let valid = json!({"name": "npmjs", "format": "npm", "kind": "proxy", "config": {"exclude": ["@acme/*"], "min_release_age_days": 3, "min_release_age_allow": ["@acme/*", "esbuild@0.25.*"]}});
        let (status, _) = send(&app, Method::POST, "/repositories", Some(valid.clone())).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = send(&app, Method::POST, "/repositories", Some(valid)).await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    }

    #[tokio::test]
    async fn update_requires_fields_and_repository() {
        let (_dir, _state, app) = test_app().await;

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

    #[tokio::test]
    async fn tokens_require_admin_and_roundtrip() {
        let admin = "bootstrap-admin";
        let (_dir, _state, app) = test_app_with(Some(admin), false).await;

        let (status, _) = send(&app, Method::GET, "/repositories", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send_auth(&app, Method::GET, "/repositories", None, Some("wrong")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send_auth(&app, Method::GET, "/repositories", None, Some(admin)).await;
        assert_eq!(status, StatusCode::OK);

        let (status, created) = send_auth(
            &app,
            Method::POST,
            "/tokens",
            Some(json!({"name": "ci-admin", "scope": "admin"})),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {created}");
        let id = created["id"].as_str().expect("id").to_owned();
        let token = created["token"].as_str().expect("token").to_owned();
        assert!(token.starts_with("vct_"), "unexpected token format: {token}");
        assert_eq!(created["scope"], "admin");
        assert!(created["repository_id"].is_null());

        let (status, listed) = send_auth(&app, Method::GET, "/tokens", None, Some(admin)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["total"], 1);
        assert_eq!(listed["items"][0]["name"], "ci-admin");
        assert!(listed["items"][0].get("token").is_none());

        let (status, _) = send_auth(&app, Method::GET, "/repositories", None, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send_auth(
            &app,
            Method::POST,
            "/tokens",
            Some(json!({"name": "ci-admin", "scope": "admin"})),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _) = send_auth(&app, Method::DELETE, &format!("/tokens/{id}"), None, Some(admin)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = send_auth(&app, Method::GET, "/repositories", None, Some(&token)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send_auth(&app, Method::DELETE, &format!("/tokens/{id}"), None, Some(admin)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn repository_tokens_are_limited_to_their_repository() {
        let admin = "bootstrap-admin";
        let (_dir, state, app) = test_app_with(Some(admin), true).await;

        let (status, npm_repo) = send_auth(
            &app,
            Method::POST,
            "/repositories",
            Some(json!({
                "name": "npm",
                "format": "npm",
                "kind": "proxy",
                "config": {"upstream": {"url": "https://127.0.0.1:1"}}
            })),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {npm_repo}");
        let npm_id = npm_repo["id"].as_str().expect("npm id").to_owned();

        let (status, other_repo) = send_auth(
            &app,
            Method::POST,
            "/repositories",
            Some(json!({"name": "pypi", "format": "pypi", "kind": "proxy"})),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let other_id = other_repo["id"].as_str().expect("pypi id").to_owned();

        let (status, npm_token) = send_auth(
            &app,
            Method::POST,
            "/tokens",
            Some(json!({"name": "npm-reader", "scope": "repository", "repository_id": npm_id})),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {npm_token}");
        let npm_token = npm_token["token"].as_str().expect("npm token").to_owned();

        let (status, other_token) = send_auth(
            &app,
            Method::POST,
            "/tokens",
            Some(json!({"name": "pypi-reader", "scope": "repository", "repository_id": other_id})),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let other_token = other_token["token"].as_str().expect("pypi token").to_owned();

        // A repository token must not reach the control plane.
        let (status, _) = send_auth(&app, Method::GET, "/repositories", None, Some(&npm_token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let app = Router::new()
            .nest("/api/v1", router(&state))
            .merge(crate::data_plane::router())
            .with_state(state);

        let (status, _) = send(&app, Method::GET, "/npm/left-pad", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) =
            send_auth(&app, Method::GET, "/npm/left-pad", None, Some(&other_token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // The proxy reaches the (unreachable) upstream only after authorization.
        let (status, _) = send_auth(&app, Method::GET, "/npm/left-pad", None, Some(&npm_token)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn rejects_invalid_tokens() {
        let admin = "bootstrap-admin";
        let (_dir, _state, app) = test_app_with(Some(admin), false).await;

        let (status, repo) = send_auth(
            &app,
            Method::POST,
            "/repositories",
            Some(json!({"name": "npm", "format": "npm", "kind": "proxy"})),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let repo_id = repo["id"].as_str().expect("id").to_owned();

        let cases = [
            json!({"name": "", "scope": "admin"}),
            json!({"name": "x", "scope": "root"}),
            json!({"name": "x", "scope": "repository"}),
            json!({"name": "x", "scope": "repository", "repository_id": "missing"}),
            json!({"name": "x", "scope": "admin", "repository_id": repo_id}),
        ];
        for payload in cases {
            let (status, body) =
                send_auth(&app, Method::POST, "/tokens", Some(payload.clone()), Some(admin)).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "payload: {payload}, body: {body}"
            );
        }
    }

    #[tokio::test]
    async fn garbage_collection_endpoint_requires_admin_and_collects() {
        let admin = "bootstrap-admin";
        let (_dir, state, app) = test_app_with(Some(admin), false).await;
        let blob = state.storage.put(&b"unreferenced object"[..], None).await.expect("blob");

        let (status, _) = send(&app, Method::POST, "/maintenance/gc", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, report) =
            send_auth(&app, Method::POST, "/maintenance/gc", None, Some(admin)).await;
        assert_eq!(status, StatusCode::OK, "body: {report}");
        assert_eq!(report["deleted_blobs"], 1);
        assert!(!state.storage.exists(&blob.digest).await.expect("exists"));
    }

    #[tokio::test]
    async fn audit_and_repair_endpoints_require_admin_and_reconcile() {
        let admin = "bootstrap-admin";
        let (_dir, state, app) = test_app_with(Some(admin), false).await;
        if state.config.s3.is_some() {
            return; // removes a file from disk; storage::tests covers S3
        }

        let (status, _) = send(&app, Method::POST, "/maintenance/audit", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let blob = state.storage.put(&b"broken object"[..], None).await.expect("blob");
        let key = format!(
            "sha256/{}/{}/{}",
            &blob.digest[0..2],
            &blob.digest[2..4],
            blob.digest
        );
        let path = std::path::Path::new(&state.config.storage_path).join(key);
        tokio::fs::remove_file(&path).await.expect("remove object");

        let (status, audit) =
            send_auth(&app, Method::POST, "/maintenance/audit", None, Some(admin)).await;
        assert_eq!(status, StatusCode::OK, "body: {audit}");
        assert_eq!(audit["catalog_entries"], 1);
        assert_eq!(audit["missing_objects"][0], blob.digest);

        let (status, repair) =
            send_auth(&app, Method::POST, "/maintenance/repair", None, Some(admin)).await;
        assert_eq!(status, StatusCode::OK, "body: {repair}");
        assert_eq!(repair["pruned_catalog_rows"], 1);
        assert!(!state.storage.exists(&blob.digest).await.expect("exists"));
    }

    #[tokio::test]
    async fn backup_snapshot_is_consistent_during_writes_and_holds_collection() {
        if std::env::var_os("VECTRA_TEST_POSTGRES_URL").is_some() {
            return; // snapshots are SQLite-only
        }
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let admin = "bootstrap-admin";
        let (_dir, state, app) = test_app_with(Some(admin), false).await;
        sqlx::query("CREATE TABLE IF NOT EXISTS backup_probe (id INTEGER PRIMARY KEY, note TEXT)")
            .execute(&state.db)
            .await
            .expect("probe table");

        let running = Arc::new(AtomicBool::new(true));
        let writer_running = running.clone();
        let writer_db = state.db.clone();
        let writer = tokio::spawn(async move {
            let mut id = 0_u64;
            while writer_running.load(Ordering::Relaxed) {
                id += 1;
                if sqlx::query("INSERT INTO backup_probe (note) VALUES ($1)")
                    .bind(format!("row {id}"))
                    .execute(&writer_db)
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });

        let (status, _) = send(&app, Method::POST, "/maintenance/backup", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, report) =
            send_auth(&app, Method::POST, "/maintenance/backup", None, Some(admin)).await;
        running.store(false, Ordering::Relaxed);
        writer.await.expect("writer task");

        assert_eq!(status, StatusCode::OK, "body: {report}");
        assert_eq!(report["integrity"], "ok");
        assert_eq!(report["collection_paused_seconds"], 60);
        assert!(report["collection_paused_until"].is_string());
        assert!(state.backup.collection_paused());

        let path = report["database"].as_str().expect("snapshot path");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(false),
            )
            .await
            .expect("open snapshot");
        let integrity = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
            .fetch_all(&pool)
            .await
            .expect("integrity check");
        assert_eq!(integrity, vec!["ok".to_owned()]);
        let schema: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'repositories'",
        )
        .fetch_one(&pool)
        .await
        .expect("snapshot schema");
        assert_eq!(schema, 1);
        pool.close().await;

        let (status, released) = send_auth(
            &app,
            Method::POST,
            "/maintenance/backup/release",
            None,
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {released}");
        assert_eq!(released["collection_paused"], false);
        assert!(!state.backup.collection_paused());
    }

    #[tokio::test]
    async fn groups_validate_members() {
        let (_dir, _state, app) = test_app().await;
        let create = |payload: serde_json::Value| async {
            send(&app, Method::POST, "/repositories", Some(payload)).await
        };
        let (_, proxy) = create(json!({"name": "npmjs", "format": "npm", "kind": "proxy"})).await;
        let proxy_id = proxy["id"].as_str().unwrap().to_owned();
        let (_, hosted) = create(json!({"name": "internal", "format": "npm", "kind": "hosted"})).await;
        let hosted_id = hosted["id"].as_str().unwrap().to_owned();
        let (_, pypi) = create(json!({"name": "pypi-index", "format": "pypi", "kind": "proxy"})).await;
        let pypi_id = pypi["id"].as_str().unwrap().to_owned();

        let (status, group) = create(json!({
            "name": "all", "format": "npm", "kind": "group",
            "config": {"members": [hosted_id, proxy_id]}
        }))
        .await;
        assert_eq!(status, StatusCode::CREATED, "body: {group}");
        assert_eq!(group["kind"], "group");
        assert_eq!(group["config"]["members"], json!([hosted_id, proxy_id]));
        let group_id = group["id"].as_str().unwrap().to_owned();

        let cases = [
            json!({"name": "empty", "format": "npm", "kind": "group", "config": {"members": []}}),
            json!({"name": "missing", "format": "npm", "kind": "group", "config": {"members": ["nope"]}}),
            json!({"name": "other-format", "format": "npm", "kind": "group", "config": {"members": [pypi_id]}}),
            json!({"name": "nested", "format": "npm", "kind": "group", "config": {"members": [group_id]}}),
            json!({"name": "dupe", "format": "npm", "kind": "group", "config": {"members": [proxy_id, proxy_id]}}),
            json!({"name": "upstream", "format": "npm", "kind": "group",
                   "config": {"members": [proxy_id], "upstream": {"url": "https://registry.npmjs.org"}}}),
            json!({"name": "not-a-group", "format": "npm", "kind": "proxy", "config": {"members": [proxy_id]}}),
            json!({"name": "wrong-type", "format": "npm", "kind": "group", "config": {"members": [1]}}),
            json!({"name": "no-members", "format": "npm", "kind": "group", "config": {}}),
        ];
        for payload in cases {
            let (status, body) = create(payload.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "payload: {payload}, body: {body}");
        }

        let (status, _) = send(
            &app, Method::PATCH, &format!("/repositories/{group_id}"),
            Some(json!({"config": {"members": [group_id]}})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "a group cannot contain itself");

        let (status, _) = send(
            &app, Method::PATCH, &format!("/repositories/{group_id}"), Some(json!({"kind": "hosted"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "members are only valid on groups");

        let (status, updated) = send(
            &app, Method::PATCH, &format!("/repositories/{group_id}"),
            Some(json!({"config": {"members": [proxy_id]}})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {updated}");
        assert_eq!(updated["config"]["members"], json!([proxy_id]));
    }
}
