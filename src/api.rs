use axum::{extract::State, http::StatusCode, routing::get, Json, Router};
use serde::Serialize;

use crate::state::AppState;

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
    Router::new().route("/system/health", get(health)).route("/repositories", get(list_repositories))
}

#[derive(Serialize)]
struct RepositoryList {
    items: Vec<RepositorySummary>,
    total: usize,
}

#[derive(Serialize, sqlx::FromRow)]
struct RepositorySummary {
    id: String,
    name: String,
    format: String,
    kind: String,
}

async fn list_repositories(
    State(state): State<AppState>,
) -> Result<Json<RepositoryList>, (StatusCode, &'static str)> {
    let items = sqlx::query_as::<_, RepositorySummary>(
        "SELECT id, name, format, kind FROM repositories ORDER BY name",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|error| {
        tracing::error!(%error, "failed to list repositories");
        (StatusCode::INTERNAL_SERVER_ERROR, "database query failed")
    })?;

    let total = items.len();
    Ok(Json(RepositoryList { items, total }))
}
