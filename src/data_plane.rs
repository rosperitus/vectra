use axum::{http::StatusCode, routing::any, Router};
pub fn router() -> Router<crate::state::AppState> {
 Router::new().route("/npm/{*path}", any(not_implemented)).route("/pypi/{*path}", any(not_implemented))
  .route("/go/{*path}", any(not_implemented)).route("/cargo/{*path}", any(not_implemented))
}
async fn not_implemented() -> (StatusCode, &'static str) { (StatusCode::NOT_IMPLEMENTED, "protocol adapter not implemented yet") }
