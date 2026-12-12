use axum::{http::StatusCode, response::IntoResponse};
use prometheus::{Encoder, TextEncoder};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};
pub fn init(default_level: &str) {
 let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
 tracing_subscriber::registry().with(filter).with(tracing_subscriber::fmt::layer().json()).init();
}
pub async fn metrics() -> impl IntoResponse {
 let encoder = TextEncoder::new(); let families = prometheus::gather(); let mut buffer = Vec::new();
 match encoder.encode(&families, &mut buffer) {
  Ok(()) => ([(axum::http::header::CONTENT_TYPE, encoder.format_type())], buffer).into_response(),
  Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
 }
}
