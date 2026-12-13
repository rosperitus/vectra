//! Upstream resilience primitives: retries with jitter, a per-host circuit
//! breaker and a per-host concurrency limit.
//!
//! Every outbound registry request goes through [`UpstreamResilience::execute`].
//! Only transient outcomes are retried: transport errors and the statuses in
//! [`retryable_status`]. A retryable outcome after the final attempt counts as
//! one circuit failure, so a burst of retries cannot open the breaker faster
//! than a burst of requests.

use std::{
    collections::HashMap,
    fmt,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use reqwest::{RequestBuilder, Response, Url};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Tuning knobs, normally filled from `VECTRA_UPSTREAM_*` environment fields.
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub concurrency: usize,
    pub retries: usize,
    pub retry_base_ms: u64,
    pub circuit_threshold: u32,
    pub circuit_cooldown_seconds: u64,
}

impl Policy {
    fn cooldown(&self) -> Duration {
        Duration::from_secs(self.circuit_cooldown_seconds.max(1))
    }

    fn threshold(&self) -> u32 {
        self.circuit_threshold.max(1)
    }

    fn retries(&self) -> usize {
        self.retries.min(10)
    }

    fn concurrency(&self) -> usize {
        self.concurrency.clamp(1, 1024)
    }
}

#[derive(Debug)]
pub enum UpstreamError {
    /// The circuit is open (or a half-open probe is already in flight), so the
    /// request was not attempted.
    CircuitOpen,
    /// Retries were exhausted; holds the last observed error or status.
    Exhausted(String),
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CircuitOpen => write!(formatter, "upstream circuit is open"),
            Self::Exhausted(error) => write!(formatter, "upstream request failed: {error}"),
        }
    }
}

/// Shared resilience registry. Circuits and semaphores are keyed by
/// `host:port`, so two repositories on the same registry share one budget.
pub struct UpstreamResilience {
    policy: Policy,
    circuits: StdMutex<HashMap<String, Arc<Circuit>>>,
    limits: StdMutex<HashMap<String, Arc<Semaphore>>>,
}

impl UpstreamResilience {
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            circuits: StdMutex::new(HashMap::new()),
            limits: StdMutex::new(HashMap::new()),
        }
    }

    /// Sends a request built by `build`, retrying transient failures. The
    /// closure runs once per attempt because `RequestBuilder` is consumed by
    /// `send`. The concurrency permit covers the attempt loop but is released
    /// before the (possibly streamed) body is consumed.
    pub async fn execute<F>(
        &self,
        url: &Url,
        mut build: F,
    ) -> Result<Response, UpstreamError>
    where
        F: FnMut() -> RequestBuilder,
    {
        let key = circuit_key(url);
        let circuit = self.circuit(&key);
        if circuit.fast_open(self.policy.cooldown()) {
            return Err(UpstreamError::CircuitOpen);
        }

        let limit = self.limit(&key);
        let _permit: OwnedSemaphorePermit = limit
            .acquire_owned()
            .await
            .map_err(|_| UpstreamError::CircuitOpen)?;
        if !circuit.allow(self.policy.cooldown()) {
            return Err(UpstreamError::CircuitOpen);
        }

        let mut last_error = String::from("no attempt was made");
        let mut requested_delay: Option<Duration> = None;
        for attempt in 0..=self.policy.retries() {
            if attempt > 0 {
                let delay = requested_delay
                    .take()
                    .unwrap_or_else(|| self.backoff(attempt));
                tokio::time::sleep(delay).await;
            }
            let started = Instant::now();
            let result = build().send().await;
            crate::observability::record_upstream(&key, outcome(&result), started.elapsed());
            match result {
                Ok(response) if retryable_status(response.status()) => {
                    last_error = format!("status {}", response.status());
                    requested_delay = retry_after(&response);
                }
                Ok(response) => {
                    circuit.success();
                    return Ok(response);
                }
                Err(error) => last_error = error.to_string(),
            }
        }

        circuit.failure(self.policy.threshold());
        Err(UpstreamError::Exhausted(last_error))
    }

    fn circuit(&self, key: &str) -> Arc<Circuit> {
        let mut circuits = self.circuits.lock().unwrap_or_else(|e| e.into_inner());
        circuits
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(Circuit::default()))
            .clone()
    }

    fn limit(&self, key: &str) -> Arc<Semaphore> {
        let mut limits = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        limits
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(self.policy.concurrency())))
            .clone()
    }

    /// Exponential backoff with jitter, capped so a lost upstream cannot stall
    /// a request for long.
    fn backoff(&self, attempt: usize) -> Duration {
        let base = self.policy.retry_base_ms.max(1);
        let exponent = u32::try_from(attempt).unwrap_or(10).min(6);
        let cap = base.saturating_mul(1 << exponent).min(5_000);
        Duration::from_millis(cap + jitter(cap / 2 + 1))
    }
}

/// Statuses that are worth retrying: the upstream is overloaded or failed
/// transiently. 404 and other client errors are definitive answers.
fn retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504)
}

/// Honours `Retry-After` in seconds for overload responses, bounded to avoid
/// a hostile upstream parking a request for minutes.
fn retry_after(response: &Response) -> Option<Duration> {
    let seconds = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_secs(seconds.min(10)))
}

/// Status class label for the upstream latency histogram.
fn outcome(result: &Result<Response, reqwest::Error>) -> &'static str {
    match result {
        Ok(response) if response.status().is_success() => "2xx",
        Ok(response) if response.status().is_redirection() => "3xx",
        Ok(response) if response.status().is_client_error() => "4xx",
        Ok(_) => "5xx",
        Err(_) => "error",
    }
}

fn circuit_key(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or_default();
    format!("{host}:{port}")
}

/// Tiny xorshift jitter source; avoids a `rand` dependency.
fn jitter(max_ms: u64) -> u64 {
    static STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    if max_ms == 0 {
        return 0;
    }
    let mut value = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    value % max_ms
}

#[derive(Default)]
struct Circuit {
    state: StdMutex<CircuitState>,
}

#[derive(Default)]
struct CircuitState {
    failures: u32,
    opened_at: Option<Instant>,
    probing: bool,
}

impl Circuit {
    /// True while the open period has not elapsed. Does not consume a
    /// half-open probe, so it is safe as a cheap pre-check.
    fn fast_open(&self, cooldown: Duration) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .opened_at
            .is_some_and(|opened_at| opened_at.elapsed() < cooldown)
    }

    /// Grants one attempt. When the cooldown elapsed exactly one caller gets a
    /// half-open probe; concurrent callers keep failing fast until it settles.
    fn allow(&self, cooldown: Duration) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.opened_at {
            None => true,
            Some(opened_at) if opened_at.elapsed() >= cooldown && !state.probing => {
                state.probing = true;
                true
            }
            Some(_) => false,
        }
    }

    fn success(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.failures = 0;
        state.opened_at = None;
        state.probing = false;
    }

    fn failure(&self, threshold: u32) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.opened_at.is_some() {
            // The half-open probe failed: start a full cooldown again.
            state.opened_at = Some(Instant::now());
            state.probing = false;
            return;
        }
        state.failures += 1;
        if state.failures >= threshold {
            state.opened_at = Some(Instant::now());
            state.probing = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn circuit_opens_after_threshold_and_recovers_after_cooldown() {
        let circuit = Circuit::default();
        let cooldown = Duration::from_millis(30);

        assert!(circuit.allow(cooldown));
        circuit.success();
        circuit.failure(2);
        assert!(!circuit.fast_open(cooldown));
        circuit.failure(2);
        assert!(circuit.fast_open(cooldown));
        assert!(!circuit.allow(cooldown));

        std::thread::sleep(Duration::from_millis(40));
        assert!(!circuit.fast_open(cooldown));
        assert!(circuit.allow(cooldown), "cooldown must grant one probe");
        assert!(!circuit.allow(cooldown), "only one probe at a time");

        circuit.failure(2);
        assert!(circuit.fast_open(cooldown), "failed probe reopens the circuit");

        std::thread::sleep(Duration::from_millis(40));
        assert!(circuit.allow(cooldown));
        circuit.success();
        assert!(!circuit.fast_open(cooldown));
    }

    #[test]
    fn retryable_statuses_cover_overload_only() {
        for status in [408, 429, 500, 502, 503, 504] {
            assert!(retryable_status(StatusCode::from_u16(status).unwrap()), "{status}");
        }
        for status in [200, 301, 304, 400, 401, 404, 422] {
            assert!(!retryable_status(StatusCode::from_u16(status).unwrap()), "{status}");
        }
    }

    #[test]
    fn backoff_grows_and_stays_bounded() {
        let resilience = UpstreamResilience::new(Policy {
            concurrency: 4,
            retries: 3,
            retry_base_ms: 10,
            circuit_threshold: 3,
            circuit_cooldown_seconds: 30,
        });
        let first = resilience.backoff(1);
        let later = resilience.backoff(4);
        assert!(first >= Duration::from_millis(10));
        assert!(later >= first);
        assert!(later <= Duration::from_secs(6), "backoff must be capped");
    }

    #[test]
    fn circuit_keys_include_the_port() {
        let a = Url::parse("https://registry.npmjs.org/pkg").unwrap();
        let b = Url::parse("https://registry.npmjs.org:8443/pkg").unwrap();
        assert_eq!(circuit_key(&a), "registry.npmjs.org:443");
        assert_ne!(circuit_key(&a), circuit_key(&b));
    }

    async fn spawn_upstream(failures: usize) -> (Url, Arc<AtomicUsize>) {
        use axum::{routing::get, Router};

        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/pkg",
            get(move || {
                let counter = counter.clone();
                async move {
                    let hit = counter.fetch_add(1, Ordering::SeqCst);
                    if hit < failures {
                        (StatusCode::SERVICE_UNAVAILABLE, "try later")
                    } else {
                        (StatusCode::OK, "ok")
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = Url::parse(&format!("http://{address}/pkg")).unwrap();
        (url, hits)
    }

    #[tokio::test]
    async fn retries_transient_failures_until_success() {
        let (url, hits) = spawn_upstream(2).await;
        let resilience = UpstreamResilience::new(Policy {
            concurrency: 4,
            retries: 2,
            retry_base_ms: 1,
            circuit_threshold: 10,
            circuit_cooldown_seconds: 30,
        });
        let client = reqwest::Client::new();
        let response = resilience
            .execute(&url, || client.get(url.clone()))
            .await
            .expect("eventually succeeds");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let key = circuit_key(&url);
        assert_eq!(crate::observability::upstream_samples(&key, "5xx"), 2);
        assert_eq!(crate::observability::upstream_samples(&key, "2xx"), 1);
    }

    #[tokio::test]
    async fn opens_the_circuit_after_exhausted_requests() {
        let (url, hits) = spawn_upstream(usize::MAX).await;
        let resilience = UpstreamResilience::new(Policy {
            concurrency: 4,
            retries: 0,
            retry_base_ms: 1,
            circuit_threshold: 2,
            circuit_cooldown_seconds: 60,
        });
        let client = reqwest::Client::new();
        for _ in 0..2 {
            let error = resilience
                .execute(&url, || client.get(url.clone()))
                .await
                .expect_err("upstream keeps failing");
            assert!(matches!(error, UpstreamError::Exhausted(_)), "{error}");
        }
        let error = resilience
            .execute(&url, || client.get(url.clone()))
            .await
            .expect_err("circuit is open");
        assert!(matches!(error, UpstreamError::CircuitOpen), "{error}");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "open circuit must not reach upstream");
    }

    #[tokio::test]
    async fn concurrency_limit_serializes_excess_requests() {
        let (url, _hits) = spawn_upstream(0).await;
        let resilience = Arc::new(UpstreamResilience::new(Policy {
            concurrency: 1,
            retries: 0,
            retry_base_ms: 1,
            circuit_threshold: 10,
            circuit_cooldown_seconds: 30,
        }));
        let client = reqwest::Client::new();
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let resilience = resilience.clone();
            let client = client.clone();
            let url = url.clone();
            tasks.push(tokio::spawn(async move {
                resilience
                    .execute(&url, || client.get(url.clone()))
                    .await
                    .map(|response| response.status())
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap().expect("request"), StatusCode::OK);
        }
    }
}
