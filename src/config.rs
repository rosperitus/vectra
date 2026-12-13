#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub log_level: String,
    pub storage_path: String,
    pub database_path: String,
    pub allow_private_upstreams: bool,
    pub admin_token: Option<String>,
    pub gc_enabled: bool,
    pub gc_grace_seconds: u64,
    pub gc_interval_seconds: u64,
    pub upstream_concurrency: usize,
    pub upstream_retries: usize,
    pub upstream_retry_base_ms: u64,
    pub upstream_circuit_threshold: u32,
    pub upstream_circuit_cooldown_seconds: u64,
    /// Failed credentials one client may present per minute; 0 disables the limit.
    pub auth_failure_limit: u32,
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            host: env_or("VECTRA_HOST", "0.0.0.0"),
            port: std::env::var("VECTRA_PORT")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(8080),
            log_level: env_or("RUST_LOG", "info"),
            storage_path: env_or("VECTRA_STORAGE_PATH", "./data/blobs"),
            database_path: env_or("VECTRA_DATABASE_PATH", "./data/vectra.db"),
            allow_private_upstreams: env_flag("VECTRA_ALLOW_PRIVATE_UPSTREAMS"),
            admin_token: env_optional("VECTRA_ADMIN_TOKEN"),
            gc_enabled: env_flag_or("VECTRA_GC_ENABLED", true),
            gc_grace_seconds: env_u64("VECTRA_GC_GRACE_SECONDS", 3600),
            gc_interval_seconds: env_u64("VECTRA_GC_INTERVAL_SECONDS", 3600),
            upstream_concurrency: env_u64("VECTRA_UPSTREAM_CONCURRENCY", 32) as usize,
            upstream_retries: env_u64("VECTRA_UPSTREAM_RETRIES", 2) as usize,
            upstream_retry_base_ms: env_u64("VECTRA_UPSTREAM_RETRY_BASE_MS", 100),
            upstream_circuit_threshold: env_u64("VECTRA_UPSTREAM_CIRCUIT_THRESHOLD", 5) as u32,
            upstream_circuit_cooldown_seconds: env_u64("VECTRA_UPSTREAM_CIRCUIT_COOLDOWN_SECONDS", 30),
            auth_failure_limit: env_u64("VECTRA_AUTH_FAILURE_LIMIT", 10).min(u32::MAX.into()) as u32,
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

fn env_optional(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_flag(key: &str) -> bool {
    env_flag_or(key, false)
}

fn env_flag_or(key: &str, default: bool) -> bool {
    std::env::var(key)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(default)
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}
