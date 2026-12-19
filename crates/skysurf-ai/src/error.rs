//! Unified error type for every Skysurf AI provider client.

/// Errors produced by the Experiential Labs, SubQ and AssemblyAI clients.
#[derive(Debug, thiserror::Error)]
pub enum AiError {
    /// The provider's API key is not configured.
    #[error("missing API key for {0}")]
    MissingApiKey(&'static str),

    /// The provider answered with a non-success HTTP status.
    #[error("{provider} returned HTTP {status}: {body}")]
    HttpStatus {
        provider: &'static str,
        status: u16,
        body: String,
        /// Server-requested back-off (from `Retry-After` / `retry-after-ms`), if any.
        retry_after_ms: Option<u64>,
    },

    /// The selected model rejected image input and no fallback could recover.
    #[error("model `{model}` does not support vision input: {detail}")]
    VisionNotSupported { model: String, detail: String },

    /// Transport-level failure (DNS, connect, TLS, timeout, connection reset).
    #[error("network error: {0}")]
    Network(String),

    /// WebSocket handshake or framing failure.
    #[error("websocket error: {0}")]
    WebSocket(String),

    /// Response body could not be decoded / did not match the expected schema.
    #[error("parse error: {0}")]
    Parse(String),

    /// The request could not be built locally (for example, malformed or insecure URL).
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// The operation was cancelled (session closed, receiver dropped).
    #[error("operation cancelled")]
    Cancelled,
}

impl AiError {
    /// Whether retrying the same request may succeed.
    ///
    /// `true` for HTTP 408/429/5xx and transient network failures; `false` for
    /// client errors such as 400/401/403/404/422 and for parse/vision errors.
    pub fn is_retryable(&self) -> bool {
        match self {
            AiError::HttpStatus { status, .. } => {
                matches!(*status, 408 | 429 | 500..=599)
            }
            AiError::Network(_) => true,
            AiError::MissingApiKey(_)
            | AiError::VisionNotSupported { .. }
            | AiError::WebSocket(_)
            | AiError::Parse(_)
            | AiError::InvalidRequest(_)
            | AiError::Cancelled => false,
        }
    }

    /// Server-requested retry delay, when the error carries one.
    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            AiError::HttpStatus { retry_after_ms, .. } => *retry_after_ms,
            _ => None,
        }
    }

    /// HTTP status code, when the error is an HTTP status error.
    pub fn status(&self) -> Option<u16> {
        match self {
            AiError::HttpStatus { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub(crate) fn from_reqwest(err: reqwest::Error) -> Self {
        if err.is_builder() {
            return AiError::InvalidRequest(err.to_string());
        }
        if err.is_redirect() {
            return AiError::InvalidRequest(format!("redirect refused: {err}"));
        }
        if err.is_decode() {
            return AiError::Parse(err.to_string());
        }
        let kind = if err.is_timeout() {
            "timeout"
        } else if err.is_connect() {
            "connect"
        } else {
            "request"
        };
        AiError::Network(format!("{kind}: {err}"))
    }
}

impl From<serde_json::Error> for AiError {
    fn from(err: serde_json::Error) -> Self {
        AiError::Parse(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16) -> AiError {
        AiError::HttpStatus {
            provider: "test",
            status,
            body: String::new(),
            retry_after_ms: None,
        }
    }

    #[test]
    fn retryable_classification() {
        for s in [408, 429, 500, 502, 503, 504, 599] {
            assert!(http(s).is_retryable(), "{s} should be retryable");
        }
        for s in [400, 401, 403, 404, 422] {
            assert!(!http(s).is_retryable(), "{s} must not be retryable");
        }
        assert!(AiError::Network("reset".into()).is_retryable());
        assert!(!AiError::Parse("x".into()).is_retryable());
        assert!(!AiError::InvalidRequest("bad url".into()).is_retryable());
        assert!(!AiError::MissingApiKey("x").is_retryable());
        assert!(!AiError::Cancelled.is_retryable());
        assert!(!AiError::VisionNotSupported {
            model: "m".into(),
            detail: "d".into()
        }
        .is_retryable());
    }

    #[test]
    fn retry_after_accessor() {
        let e = AiError::HttpStatus {
            provider: "p",
            status: 429,
            body: "slow down".into(),
            retry_after_ms: Some(1500),
        };
        assert_eq!(e.retry_after_ms(), Some(1500));
        assert_eq!(e.status(), Some(429));
        assert!(e.to_string().contains("429"));
    }
}
