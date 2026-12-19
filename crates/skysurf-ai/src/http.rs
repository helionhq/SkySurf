//! Shared low-latency HTTP plumbing (pooled client, status mapping, retry/backoff).

use crate::error::AiError;
use std::time::Duration;

/// Maximum number of *retries* (not attempts) for transient failures.
pub(crate) const MAX_RETRIES: u32 = 2;
/// Base delay for exponential backoff.
pub(crate) const BACKOFF_BASE_MS: u64 = 400;
/// Upper bound on any single backoff sleep (also caps server `Retry-After`).
pub(crate) const BACKOFF_CAP_MS: u64 = 8_000;

/// Builds a pooled, keep-alive, gzip-enabled client tuned for many small JSON
/// requests from a low-power laptop CPU.
pub(crate) fn build_client(timeout_secs: u64) -> Result<reqwest::Client, AiError> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    reqwest::Client::builder()
        .user_agent(concat!("skysurf/", env!("CARGO_PKG_VERSION")))
        .gzip(true)
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(4)
        .connect_timeout(Duration::from_secs(10).min(timeout))
        .timeout(timeout)
        .build()
        .map_err(|e| AiError::Network(format!("failed to build HTTP client: {e}")))
}

/// Parses `retry-after-ms` (milliseconds) or `Retry-After` (seconds) headers.
pub(crate) fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
    {
        if ms.is_finite() && ms >= 0.0 {
            return Some(ms as u64);
        }
    }
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(|secs| (secs * 1000.0) as u64)
}

/// Delay before retry number `attempt` (0-based), honouring server hints.
pub(crate) fn backoff_delay(attempt: u32, err: &AiError) -> Duration {
    let exp = BACKOFF_BASE_MS.saturating_mul(1u64 << attempt.min(10));
    let ms = err.retry_after_ms().unwrap_or(exp).min(BACKOFF_CAP_MS);
    Duration::from_millis(ms)
}

/// Sends a JSON POST and returns the raw body text on 2xx, or a mapped error.
pub(crate) async fn post_json(
    client: &reqwest::Client,
    provider: &'static str,
    url: &str,
    bearer: &str,
    body: &serde_json::Value,
) -> Result<String, AiError> {
    let resp = client
        .post(url)
        .bearer_auth(bearer)
        .json(body)
        .send()
        .await
        .map_err(AiError::from_reqwest)?;
    read_response(provider, resp).await
}

/// Converts a response into body text on 2xx, or `AiError::HttpStatus` otherwise.
pub(crate) async fn read_response(
    provider: &'static str,
    resp: reqwest::Response,
) -> Result<String, AiError> {
    let status = resp.status();
    let retry_after = retry_after_ms(resp.headers());
    let text = resp.text().await.map_err(AiError::from_reqwest)?;
    if status.is_success() {
        Ok(text)
    } else {
        Err(AiError::HttpStatus {
            provider,
            status: status.as_u16(),
            body: truncate(&text, 4_000),
            retry_after_ms: retry_after,
        })
    }
}

/// Runs `op` with up to [`MAX_RETRIES`] retries on retryable errors.
pub(crate) async fn with_retry<T, F, Fut>(provider: &'static str, mut op: F) -> Result<T, AiError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, AiError>>,
{
    let mut attempt = 0u32;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(err) if err.is_retryable() && attempt < MAX_RETRIES => {
                let delay = backoff_delay(attempt, &err);
                tracing::warn!(
                    provider,
                    attempt = attempt + 1,
                    delay_ms = delay.as_millis() as u64,
                    error = %err,
                    "transient AI provider error; retrying"
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Truncates on a char boundary, appending an ellipsis when shortened.
pub(crate) fn truncate(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Joins a base URL and a path segment without doubling slashes.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim().trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn parses_retry_after_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(retry_after_ms(&h), None);
        h.insert("retry-after", HeaderValue::from_static("2"));
        assert_eq!(retry_after_ms(&h), Some(2000));
        h.insert("retry-after-ms", HeaderValue::from_static("150"));
        assert_eq!(retry_after_ms(&h), Some(150));
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        let e = AiError::Network("x".into());
        assert_eq!(backoff_delay(0, &e), Duration::from_millis(400));
        assert_eq!(backoff_delay(1, &e), Duration::from_millis(800));
        assert_eq!(backoff_delay(9, &e), Duration::from_millis(BACKOFF_CAP_MS));
        let hinted = AiError::HttpStatus {
            provider: "p",
            status: 429,
            body: String::new(),
            retry_after_ms: Some(25),
        };
        assert_eq!(backoff_delay(1, &hinted), Duration::from_millis(25));
    }

    #[test]
    fn url_join_and_truncate() {
        assert_eq!(join_url("https://a/v1/", "/x"), "https://a/v1/x");
        assert_eq!(join_url("https://a/v1", "x"), "https://a/v1/x");
        assert_eq!(truncate("héllo", 2), "h…");
        assert_eq!(truncate("abc", 10), "abc");
    }
}
