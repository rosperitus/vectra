use serde::Deserialize;
use serde_json::Value;

pub const DEFAULT_METADATA_TTL_SECONDS: u64 = 300;
pub const MAX_METADATA_TTL_SECONDS: u64 = 86_400;

/// `next` alone publishes a 26 MB abbreviated packument (thousands of canaries).
pub const DEFAULT_METADATA_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const MIN_METADATA_MAX_BYTES: u64 = 1024;
pub const MAX_METADATA_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// How long past its TTL an index document is still answered at once while
/// it is revalidated in the background (HTTP `stale-while-revalidate`).
pub const DEFAULT_STALE_WHILE_REVALIDATE_SECONDS: u64 = 86_400;
pub const MAX_STALE_WHILE_REVALIDATE_SECONDS: u64 = 30 * 86_400;

pub const DEFAULT_CLIENT_MAX_AGE_SECONDS: u64 = 60;
pub const MAX_CLIENT_MAX_AGE_SECONDS: u64 = 31_536_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachePolicy {
    pub metadata_ttl_seconds: u64,
    pub metadata_max_bytes: u64,
    pub client_max_age_seconds: u64,
    pub stale_on_error: bool,
    pub stale_while_revalidate_seconds: u64,
}

/// Defaults set once at startup from the environment (`VECTRA_METADATA_TTL_SECONDS`
/// and friends); a repository's `config.cache` overrides them field by field.
static DEFAULTS: std::sync::OnceLock<CachePolicy> = std::sync::OnceLock::new();

impl CachePolicy {
    /// Makes `policy` the default for every repository. Later calls are ignored.
    pub fn set_defaults(policy: CachePolicy) {
        let _ = DEFAULTS.set(policy);
    }

    fn built_in() -> Self {
        Self {
            metadata_ttl_seconds: DEFAULT_METADATA_TTL_SECONDS,
            metadata_max_bytes: DEFAULT_METADATA_MAX_BYTES,
            client_max_age_seconds: DEFAULT_CLIENT_MAX_AGE_SECONDS,
            stale_on_error: true,
            stale_while_revalidate_seconds: DEFAULT_STALE_WHILE_REVALIDATE_SECONDS,
        }
    }
}

impl Default for CachePolicy {
    fn default() -> Self {
        DEFAULTS.get().copied().unwrap_or_else(Self::built_in)
    }
}

/// Raw `config.cache` section of a repository. Every field is optional and
/// unknown fields are ignored so configuration stays forward compatible.
#[derive(Debug, Default, Deserialize)]
pub struct CacheConfig {
    pub metadata_ttl_seconds: Option<u64>,
    pub metadata_max_bytes: Option<u64>,
    pub client_max_age_seconds: Option<u64>,
    pub stale_on_error: Option<bool>,
    pub stale_while_revalidate_seconds: Option<u64>,
}

impl CachePolicy {
    pub fn from_config(config: &CacheConfig) -> Self {
        Self::with_defaults(config, Self::default())
    }

    /// `config` over `defaults`, each value clamped to its allowed range.
    pub fn with_defaults(config: &CacheConfig, defaults: Self) -> Self {
        Self {
            metadata_ttl_seconds: config
                .metadata_ttl_seconds
                .unwrap_or(defaults.metadata_ttl_seconds)
                .min(MAX_METADATA_TTL_SECONDS),
            metadata_max_bytes: config
                .metadata_max_bytes
                .unwrap_or(defaults.metadata_max_bytes)
                .clamp(MIN_METADATA_MAX_BYTES, MAX_METADATA_MAX_BYTES),
            client_max_age_seconds: config
                .client_max_age_seconds
                .unwrap_or(defaults.client_max_age_seconds)
                .min(MAX_CLIENT_MAX_AGE_SECONDS),
            stale_on_error: config.stale_on_error.unwrap_or(defaults.stale_on_error),
            stale_while_revalidate_seconds: config
                .stale_while_revalidate_seconds
                .unwrap_or(defaults.stale_while_revalidate_seconds)
                .min(MAX_STALE_WHILE_REVALIDATE_SECONDS),
        }
    }

    /// SQLite modifier used for `strftime('%Y-%m-%dT%H:%M:%fZ','now', ?)`.
    pub fn expires_modifier(&self) -> String {
        format!("+{} seconds", self.metadata_ttl_seconds)
    }

    pub fn metadata_max_bytes(&self) -> usize {
        self.metadata_max_bytes as usize
    }
}

/// Validates the `config.cache` object supplied through the repository API.
pub fn validate_json(value: &Value) -> Result<(), String> {
    let Value::Object(object) = value else {
        return Err("cache must be a JSON object".to_owned());
    };

    if let Some(raw) = object.get("metadata_ttl_seconds")
        && raw
            .as_u64()
            .filter(|value| *value <= MAX_METADATA_TTL_SECONDS)
            .is_none()
    {
        return Err(format!(
            "cache.metadata_ttl_seconds must be an integer between 0 and {MAX_METADATA_TTL_SECONDS}"
        ));
    }

    if let Some(raw) = object.get("metadata_max_bytes")
        && raw
            .as_u64()
            .filter(|value| (MIN_METADATA_MAX_BYTES..=MAX_METADATA_MAX_BYTES).contains(value))
            .is_none()
    {
        return Err(format!(
            "cache.metadata_max_bytes must be an integer between {MIN_METADATA_MAX_BYTES} and {MAX_METADATA_MAX_BYTES}"
        ));
    }

    if let Some(raw) = object.get("client_max_age_seconds")
        && raw
            .as_u64()
            .filter(|value| *value <= MAX_CLIENT_MAX_AGE_SECONDS)
            .is_none()
    {
        return Err(format!(
            "cache.client_max_age_seconds must be an integer between 0 and {MAX_CLIENT_MAX_AGE_SECONDS}"
        ));
    }

    if let Some(raw) = object.get("stale_on_error")
        && !raw.is_boolean()
    {
        return Err("cache.stale_on_error must be a boolean".to_owned());
    }

    if let Some(raw) = object.get("stale_while_revalidate_seconds")
        && raw
            .as_u64()
            .filter(|value| *value <= MAX_STALE_WHILE_REVALIDATE_SECONDS)
            .is_none()
    {
        return Err(format!(
            "cache.stale_while_revalidate_seconds must be an integer between 0 and {MAX_STALE_WHILE_REVALIDATE_SECONDS}"
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_stable() {
        let policy = CachePolicy::from_config(&CacheConfig::default());
        assert_eq!(policy, CachePolicy::default());
        assert_eq!(policy.metadata_ttl_seconds, 300);
        assert_eq!(policy.metadata_max_bytes, 64 * 1024 * 1024);
        assert_eq!(policy.client_max_age_seconds, 60);
        assert!(policy.stale_on_error);
        assert_eq!(policy.stale_while_revalidate_seconds, 86_400);
        assert_eq!(policy.expires_modifier(), "+300 seconds");
    }

    #[test]
    fn overrides_and_bounds_are_applied() {
        let config: CacheConfig = serde_json::from_value(serde_json::json!({
            "metadata_ttl_seconds": 30,
            "metadata_max_bytes": 2048,
            "client_max_age_seconds": 5,
            "stale_on_error": false,
            "stale_while_revalidate_seconds": 0
        }))
        .expect("cache config");
        let policy = CachePolicy::from_config(&config);
        assert_eq!(policy.stale_while_revalidate_seconds, 0);
        assert_eq!(policy.metadata_ttl_seconds, 30);
        assert_eq!(policy.metadata_max_bytes, 2048);
        assert_eq!(policy.client_max_age_seconds, 5);
        assert!(!policy.stale_on_error);

        let clamped: CacheConfig = serde_json::from_value(serde_json::json!({
            "metadata_ttl_seconds": u64::MAX,
            "metadata_max_bytes": 1
        }))
        .expect("cache config");
        let policy = CachePolicy::from_config(&clamped);
        assert_eq!(policy.metadata_ttl_seconds, MAX_METADATA_TTL_SECONDS);
        assert_eq!(policy.metadata_max_bytes, MIN_METADATA_MAX_BYTES);
    }

    #[test]
    fn validation_rejects_bad_values() {
        for value in [
            serde_json::json!([]),
            serde_json::json!({"metadata_ttl_seconds": -1}),
            serde_json::json!({"metadata_ttl_seconds": 86_401}),
            serde_json::json!({"metadata_max_bytes": 1}),
            serde_json::json!({"metadata_max_bytes": 512 * 1024 * 1024}),
            serde_json::json!({"client_max_age_seconds": 1.5}),
            serde_json::json!({"stale_on_error": "yes"}),
        ] {
            assert!(validate_json(&value).is_err(), "accepted {value}");
        }
        assert!(validate_json(&serde_json::json!({
            "metadata_ttl_seconds": 60,
            "metadata_max_bytes": 4096,
            "client_max_age_seconds": 30,
            "stale_on_error": true
        }))
        .is_ok());
    }
}
