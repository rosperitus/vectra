#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub log_level: String,
    pub storage_path: String,
    pub database_path: String,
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
        }
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}
