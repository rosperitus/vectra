/// Where blob objects live when they are not on the local filesystem.
/// Endpoint, region and credentials come from the standard `AWS_*` variables.
#[derive(Clone, Debug)]
pub struct S3Config {
    pub bucket: String,
    /// Key prefix inside the bucket, without a trailing slash; empty for none.
    pub prefix: String,
    /// Answer downloads with a redirect to a URL signed for this long; `0`
    /// streams the object through Vectra.
    pub redirect_seconds: u64,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub log_level: String,
    pub storage_path: String,
    /// Blob objects in an S3-compatible bucket instead of `storage_path`
    /// (which then only holds temporary files).
    pub s3: Option<S3Config>,
    /// A SQLite file path, or a `postgres://` URL (from `VECTRA_DATABASE_URL`).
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
    /// Cap on proxy cache file bytes (hosted packages excluded); 0 means none.
    pub cache_max_bytes: u64,
    /// Proxy cache files and index documents unused this many days are dropped; 0 keeps them.
    pub cache_max_idle_days: u64,
    /// Repository cache settings used where `config.cache` leaves a field out.
    pub cache_defaults: crate::cache::CachePolicy,
    /// Memory for npm metadata documents kept ready to send.
    pub prepared_cache_bytes: u64,
    /// Peers whose `X-Forwarded-For` names the client.
    pub trusted_proxies: Vec<crate::net::IpRange>,
    /// Origin used in every link Vectra hands out, e.g. `https://vectra.example.com`.
    pub public_url: Option<String>,
    /// Directory for database snapshots taken by the backup endpoint and CLI.
    pub backup_path: String,
    /// How long a snapshot pauses garbage collection; 0 disables the hold.
    pub backup_hold_seconds: u64,
    /// Seconds to wait for in-flight requests after a shutdown signal; 0 means no limit.
    pub shutdown_timeout_seconds: u64,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let trusted_proxies = env_optional("VECTRA_TRUSTED_PROXIES")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(|entry| entry.parse().map_err(|error| format!("VECTRA_TRUSTED_PROXIES: {error}")))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let public_url = env_optional("VECTRA_PUBLIC_URL")
            .map(|value| public_origin(&value).map_err(|error| format!("VECTRA_PUBLIC_URL: {error}")))
            .transpose()?;
        let gc_grace_seconds = env_u64("VECTRA_GC_GRACE_SECONDS", 3600);
        Ok(Self {
            host: env_or("VECTRA_HOST", "0.0.0.0"),
            port: std::env::var("VECTRA_PORT")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(8080),
            log_level: env_or("RUST_LOG", "info"),
            storage_path: env_or("VECTRA_STORAGE_PATH", "./data/blobs"),
            s3: env_optional("VECTRA_S3_BUCKET").map(|bucket| S3Config {
                bucket,
                prefix: env_optional("VECTRA_S3_PREFIX").unwrap_or_default(),
                redirect_seconds: env_u64("VECTRA_S3_REDIRECT_SECONDS", 0),
            }),
            database_path: env_optional("VECTRA_DATABASE_URL")
                .unwrap_or_else(|| env_or("VECTRA_DATABASE_PATH", "./data/vectra.db")),
            allow_private_upstreams: env_flag("VECTRA_ALLOW_PRIVATE_UPSTREAMS"),
            admin_token: env_optional("VECTRA_ADMIN_TOKEN"),
            gc_enabled: env_flag_or("VECTRA_GC_ENABLED", true),
            gc_grace_seconds,
            gc_interval_seconds: env_u64("VECTRA_GC_INTERVAL_SECONDS", 3600),
            upstream_concurrency: env_u64("VECTRA_UPSTREAM_CONCURRENCY", 32) as usize,
            upstream_retries: env_u64("VECTRA_UPSTREAM_RETRIES", 2) as usize,
            upstream_retry_base_ms: env_u64("VECTRA_UPSTREAM_RETRY_BASE_MS", 100),
            upstream_circuit_threshold: env_u64("VECTRA_UPSTREAM_CIRCUIT_THRESHOLD", 5) as u32,
            upstream_circuit_cooldown_seconds: env_u64("VECTRA_UPSTREAM_CIRCUIT_COOLDOWN_SECONDS", 30),
            auth_failure_limit: env_u64("VECTRA_AUTH_FAILURE_LIMIT", 10).min(u32::MAX.into()) as u32,
            cache_max_bytes: env_bytes("VECTRA_CACHE_MAX_BYTES", 0),
            cache_max_idle_days: env_u64("VECTRA_CACHE_MAX_IDLE_DAYS", 0),
            cache_defaults: cache_defaults(),
            prepared_cache_bytes: env_bytes("VECTRA_PREPARED_CACHE_BYTES", 256 * 1024 * 1024),
            trusted_proxies,
            public_url,
            backup_path: env_or("VECTRA_BACKUP_PATH", "./data/backups"),
            backup_hold_seconds: env_u64("VECTRA_BACKUP_HOLD_SECONDS", gc_grace_seconds),
            shutdown_timeout_seconds: env_u64("VECTRA_SHUTDOWN_TIMEOUT_SECONDS", 5),
        })
    }

    pub fn eviction_policy(&self) -> crate::storage::EvictionPolicy {
        crate::storage::EvictionPolicy {
            max_bytes: (self.cache_max_bytes > 0).then_some(self.cache_max_bytes),
            max_idle: (self.cache_max_idle_days > 0)
                .then(|| std::time::Duration::from_secs(self.cache_max_idle_days.saturating_mul(86_400))),
        }
    }
}

fn cache_defaults() -> crate::cache::CachePolicy {
    let optional_u64 = |key| env_optional(key).and_then(|value| value.parse().ok());
    let config = crate::cache::CacheConfig {
        metadata_ttl_seconds: optional_u64("VECTRA_METADATA_TTL_SECONDS"),
        metadata_max_bytes: env_optional("VECTRA_METADATA_MAX_BYTES").and_then(|value| parse_bytes(&value)),
        client_max_age_seconds: optional_u64("VECTRA_CLIENT_MAX_AGE_SECONDS"),
        stale_on_error: env_optional("VECTRA_STALE_ON_ERROR").map(|_| env_flag("VECTRA_STALE_ON_ERROR")),
        stale_while_revalidate_seconds: optional_u64("VECTRA_STALE_WHILE_REVALIDATE_SECONDS"),
    };
    crate::cache::CachePolicy::with_defaults(&config, crate::cache::CachePolicy::default())
}

/// `https://host[:port]` with nothing after it: Vectra serves from the root, so
/// a path prefix would produce links it cannot answer.
fn public_origin(value: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(value).map_err(|error| format!("`{value}` is not a URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!("`{value}` must be an http or https URL with a host"));
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(format!("`{value}` must not carry credentials, a query or a fragment"));
    }
    if url.path() != "/" {
        return Err(format!("`{value}` has a path; Vectra must be served from the root of its host"));
    }
    Ok(url.origin().ascii_serialization())
}

fn env_bytes(key: &str, default: u64) -> u64 {
    env_optional(key).and_then(|value| parse_bytes(&value)).unwrap_or(default)
}

/// A byte count: plain bytes or a number with `K`, `M`, `G` or `T`, optionally
/// followed by `B` or `iB` (all binary: `10G` and `10GiB` are 10 × 2³⁰).
fn parse_bytes(value: &str) -> Option<u64> {
    let value = value.trim();
    let digits = value.find(|c: char| !c.is_ascii_digit()).unwrap_or(value.len());
    let (number, unit) = value.split_at(digits);
    let shift = match unit.trim().to_ascii_uppercase().trim_end_matches("IB").trim_end_matches('B') {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return None,
    };
    number.parse::<u64>().ok()?.checked_mul(1 << shift)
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

#[cfg(test)]
mod tests {
    use super::{parse_bytes, public_origin};

    #[test]
    fn public_url_is_an_origin() {
        assert_eq!(public_origin("https://vectra.example.com").unwrap(), "https://vectra.example.com");
        assert_eq!(public_origin("https://Vectra.Example.com:443/").unwrap(), "https://vectra.example.com");
        assert_eq!(public_origin("http://10.0.0.5:8080/").unwrap(), "http://10.0.0.5:8080");
        for bad in ["vectra.example.com", "ftp://vectra.example.com", "https://vectra.example.com/registry",
                    "https://user:pw@vectra.example.com", "https://vectra.example.com/?a=1"] {
            assert!(public_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_byte_sizes() {
        assert_eq!(parse_bytes("1048576"), Some(1 << 20));
        assert_eq!(parse_bytes("50G"), Some(50 << 30));
        assert_eq!(parse_bytes("50GiB"), Some(50 << 30));
        assert_eq!(parse_bytes("512 MB"), Some(512 << 20));
        assert_eq!(parse_bytes("2t"), Some(2 << 40));
        for bad in ["", "G", "1.5G", "10X", "-1", "99999999999T"] {
            assert_eq!(parse_bytes(bad), None, "{bad}");
        }
    }
}
