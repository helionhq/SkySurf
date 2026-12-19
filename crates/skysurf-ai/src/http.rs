//! Shared low-latency HTTP plumbing (pooled client, status mapping, retry/backoff).

use crate::error::AiError;
use reqwest::Url;
use std::net::IpAddr;
use std::time::Duration;

/// Maximum number of *retries* (not attempts) for transient failures.
pub(crate) const MAX_RETRIES: u32 = 2;
/// Base delay for exponential backoff.
pub(crate) const BACKOFF_BASE_MS: u64 = 400;
/// Upper bound on any single backoff sleep (also caps server `Retry-After`).
pub(crate) const BACKOFF_CAP_MS: u64 = 8_000;
/// Maximum bytes read from a non-2xx diagnostic error body.
const MAX_ERROR_BODY_BYTES: usize = 4_000;

fn is_loopback_host(url: &Url) -> bool {
    match url.host_str() {
        Some(h) if h.eq_ignore_ascii_case("localhost") => true,
        Some(h) => {
            let trimmed = h.trim_start_matches('[').trim_end_matches(']');
            trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        }
        None => false,
    }
}

/// Validates that a provider base URL uses HTTPS for any non-loopback host, and has no fragment.
/// Plaintext HTTP is permitted ONLY for loopback addresses (e.g. local Ollama or test servers).
/// Never interpolates the raw URL string into diagnostics so query credentials cannot leak into logs.
pub(crate) fn validate_provider_url(base: &str) -> Result<Url, AiError> {
    let url = Url::parse(base.trim())
        .map_err(|e| AiError::InvalidRequest(format!("invalid provider base_url: {e}")))?;
    if url.fragment().is_some() {
        return Err(AiError::InvalidRequest(
            "provider base_url must not contain a fragment".to_string(),
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_host(&url) => {}
        "http" => {
            return Err(AiError::InvalidRequest(
                "provider base_url must use https:// for non-loopback hosts".to_string(),
            ));
        }
        other => {
            return Err(AiError::InvalidRequest(format!(
                "unsupported provider base_url scheme `{other}`"
            )));
        }
    }
    if url.host_str().is_none() {
        return Err(AiError::InvalidRequest(
            "provider base_url is missing a host".to_string(),
        ));
    }
    Ok(url)
}

fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        let target = attempt.url();
        // Never allow redirects to downgrade to plaintext HTTP on non-loopback hosts.
        if target.scheme() != "https" && !(target.scheme() == "http" && is_loopback_host(target)) {
            return attempt.error("refused redirect to insecure URL");
        }
        // Never follow cross-origin redirects that could replay JSON request bodies.
        if let Some(prev) = attempt.previous().last() {
            if prev.origin() != target.origin() {
                return attempt.error("refused cross-origin redirect");
            }
        }
        attempt.follow()
    })
}

fn build_client_with_redirect(
    timeout_secs: u64,
    redirect: reqwest::redirect::Policy,
) -> Result<reqwest::Client, AiError> {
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
        .redirect(redirect)
        .build()
        .map_err(|e| AiError::Network(format!("failed to build HTTP client: {e}")))
}

/// Builds a pooled, keep-alive, gzip-enabled client tuned for many small JSON
/// requests from a low-power laptop CPU. Blocks HTTP downgrades and cross-origin redirects.
pub(crate) fn build_client(timeout_secs: u64) -> Result<reqwest::Client, AiError> {
    build_client_with_redirect(timeout_secs, safe_redirect_policy())
}

/// Builds a client that never follows automatic redirects (used for SubQ decision calls
/// carrying screenshots so 307/308 redirects cannot replay data to another origin).
pub(crate) fn build_client_no_redirects(timeout_secs: u64) -> Result<reqwest::Client, AiError> {
    build_client_with_redirect(timeout_secs, reqwest::redirect::Policy::none())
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
/// For non-2xx responses, reads at most [`MAX_ERROR_BODY_BYTES`] bytes on a best-effort
/// basis so body-read errors never mask retryable status codes or `Retry-After` headers.
pub(crate) async fn read_response(
    provider: &'static str,
    mut resp: reqwest::Response,
) -> Result<String, AiError> {
    let status = resp.status();
    let retry_after = retry_after_ms(resp.headers());
    if status.is_success() {
        return resp.text().await.map_err(AiError::from_reqwest);
    }

    let mut buf = Vec::new();
    let mut truncated = false;
    while buf.len() < MAX_ERROR_BODY_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_ERROR_BODY_BYTES - buf.len();
                if chunk.len() > remaining {
                    buf.extend_from_slice(&chunk[..remaining]);
                    truncated = true;
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                if buf.is_empty() {
                    buf.extend_from_slice(format!("<unreadable error body: {err}>").as_bytes());
                }
                break;
            }
        }
    }
    let mut body = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        body.push('…');
    }
    Err(AiError::HttpStatus {
        provider,
        status: status.as_u16(),
        body: truncate(&body, MAX_ERROR_BODY_BYTES),
        retry_after_ms: retry_after,
    })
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

/// Joins a validated base URL and route path segment(s), preserving any query string
/// separately instead of appending the path into the query.
pub(crate) fn join_url(base: &str, path: &str) -> Result<String, AiError> {
    let mut url = validate_provider_url(base)?;
    {
        let mut segments = url.path_segments_mut().map_err(|_| {
            AiError::InvalidRequest("provider base_url cannot be a base".to_string())
        })?;
        segments.pop_if_empty();
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            segments.push(seg);
        }
    }
    Ok(url.into())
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
        assert_eq!(
            join_url("https://a.example/v1/", "/x").unwrap(),
            "https://a.example/v1/x"
        );
        assert_eq!(
            join_url("https://a.example/v1", "x").unwrap(),
            "https://a.example/v1/x"
        );
        assert_eq!(
            join_url("https://a.example/v1?api-version=2025", "chat/completions").unwrap(),
            "https://a.example/v1/chat/completions?api-version=2025"
        );
        assert!(join_url("http://127.0.0.1:11434/v1", "chat/completions").is_ok());
        assert!(join_url("http://remote.example/v1", "chat/completions").is_err());
        let frag_err = join_url("https://a.example/v1?key=topsecret#frag", "x").unwrap_err();
        assert!(
            !frag_err.to_string().contains("topsecret"),
            "validation error must not leak query credentials: {frag_err}"
        );
        assert_eq!(truncate("héllo", 2), "h…");
        assert_eq!(truncate("abc", 10), "abc");
    }

    #[tokio::test]
    async fn refused_redirect_is_non_retryable() {
        use crate::test_support::{MockHttp, MockResponse};
        let srv = MockHttp::start(|_, _| MockResponse {
            status: 307,
            body: String::new(),
            headers: vec![("Location".into(), "https://other-origin.example/v1".into())],
        })
        .await;
        let client = build_client(5).unwrap();
        let url = format!("{}/v1/chat/completions", srv.base_url());
        let err = with_retry("test", || async {
            let resp = client
                .post(&url)
                .body("{}")
                .send()
                .await
                .map_err(AiError::from_reqwest)?;
            read_response("test", resp).await
        })
        .await
        .unwrap_err();
        assert!(
            !err.is_retryable(),
            "refused redirect must not be retryable: {err}"
        );
        assert_eq!(
            srv.requests().len(),
            1,
            "refused redirect must not be retried"
        );
    }
}
