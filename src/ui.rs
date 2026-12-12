use axum::{extract::State, response::Html};
use crate::state::AppState;
pub async fn dashboard(State(state): State<AppState>) -> Html<String> {
 Html(format!(r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Vectra</title><style>:root{{color-scheme:dark;font:16px system-ui;background:#10151d;color:#e8edf5}}body{{max-width:900px;margin:10vh auto;padding:24px}}main{{background:#192331;border:1px solid #2b3a4d;border-radius:12px;padding:24px}}.muted{{color:#9eafc4}}code{{color:#9bd5c2}}</style></head><body><main><p class="muted">UNIVERSAL ARTIFACT INFRASTRUCTURE</p><h1>Vectra</h1><p>Fast. Reliable. Everywhere.</p><p class="muted">Service scaffold is running.</p><ul><li><a href="/health">Health</a></li><li><a href="/ready">Readiness</a></li><li><a href="/metrics">Metrics</a></li><li>Management API: <code>/api/v1</code></li></ul><p class="muted">Storage: <code>{}</code></p></main></body></html>"#, escape(&state.config.storage_path)))
}
fn escape(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;") }
