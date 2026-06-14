use bytes::Bytes;
use http::{HeaderValue, Response, StatusCode};
use http_body_util::Full;
use thiserror::Error;

pub type ProxyBody = Full<Bytes>;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("no rule for service '{0}'")]
    NoRoute(String),
    #[error("upstream timed out after {timeout_ms}ms ({target})")]
    Timeout { target: String, timeout_ms: u64 },
    #[error("upstream connect failed: {reason} ({target})")]
    Connect { target: String, reason: String },
    #[error("upstream TLS verify failed: {reason} ({target}). Set insecure_skip_verify=true to bypass.")]
    Tls { target: String, reason: String },
    #[error("websocket upgrade not supported")]
    UpgradeNotSupported,
    #[error("internal proxy error: {0}")]
    Internal(String),
}

impl ProxyError {
    pub fn status(&self) -> StatusCode {
        match self {
            ProxyError::NoRoute(_) => StatusCode::NOT_FOUND,
            ProxyError::Timeout { .. } => StatusCode::GATEWAY_TIMEOUT,
            ProxyError::Connect { .. } | ProxyError::Tls { .. } => StatusCode::BAD_GATEWAY,
            ProxyError::UpgradeNotSupported => StatusCode::NOT_IMPLEMENTED,
            ProxyError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn into_response(self) -> Response<ProxyBody> {
        let status = self.status();
        let body_text = self.to_string();
        let mut resp = Response::builder()
            .status(status)
            .header("content-type", "text/plain; charset=utf-8")
            .body(Full::new(Bytes::from(body_text.clone())))
            .expect("static response");
        if let Ok(v) = HeaderValue::from_str(&body_text) {
            resp.headers_mut().insert("x-localhost-error", v);
        }
        resp
    }

    /// Classify a `reqwest::Error` into the right proxy error variant.
    pub fn from_reqwest(target: &str, timeout_ms: u64, e: reqwest::Error) -> Self {
        if e.is_timeout() {
            return ProxyError::Timeout { target: target.into(), timeout_ms };
        }
        // reqwest hides TLS errors in the source chain; check the chain for known tags.
        use std::error::Error as StdError;
        let mut src: Option<&dyn StdError> = e.source();
        while let Some(s) = src {
            let msg: String = s.to_string();
            let lower = msg.to_lowercase();
            if lower.contains("certificate") || lower.contains("tls") || lower.contains("invalid certificate") {
                return ProxyError::Tls { target: target.into(), reason: msg };
            }
            src = s.source();
        }
        ProxyError::Connect { target: target.into(), reason: e.to_string() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_codes_match_spec() {
        assert_eq!(ProxyError::NoRoute("x".into()).status(), StatusCode::NOT_FOUND);
        assert_eq!(
            ProxyError::Timeout { target: "x".into(), timeout_ms: 1 }.status(),
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            ProxyError::Connect { target: "x".into(), reason: "r".into() }.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            ProxyError::Tls { target: "x".into(), reason: "r".into() }.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(ProxyError::UpgradeNotSupported.status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[test]
    fn response_includes_x_localhost_error_header() {
        let resp = ProxyError::NoRoute("foo".into()).into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let header = resp.headers().get("x-localhost-error").unwrap();
        assert!(header.to_str().unwrap().contains("foo"));
    }
}
