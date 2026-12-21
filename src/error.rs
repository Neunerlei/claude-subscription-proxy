//! `ApiError`: the six error bodies of the contract and their status codes.
//!
//! Every error body has the shape
//! `{"type":"error","error":{"type":...,"message":...}}`, and the 429 adds
//! `"request_id"` at the top level. The two detail-carrying messages are cut
//! to 300 characters, as the contract prescribes. The bodies of
//! 01-01-contracts.example.md are the source of every message text.
//!
//! Rust concept: a trait. `IntoResponse` is a trait of axum: any type that
//! implements it can be the error of a handler, and the implementation
//! decides the status, the headers and the body of the HTTP response.

use axum::http::{StatusCode, header::HeaderName, header::HeaderValue};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use uuid::Uuid;

/// The maximum length of a detail message, in characters. The contract cuts
/// the evidence to 300 characters.
const DETAIL_MAX_CHARS: usize = 300;

/// Every error the proxy answers with. Each variant carries exactly the
/// detail the contract needs.
#[derive(Debug, Clone)]
pub enum ApiError {
    /// 401 — the request carries no credential at all.
    MissingCredential,
    /// 401 — the credential has another prefix than `sk-ant-oat`.
    CredentialRejected,
    /// 400 — the body is not JSON.
    InvalidJson,
    /// 400 — `messages` is empty.
    MessagesRequired,
    /// 413 — the body is above `PROXY_MAX_REQUEST_BODY`.
    ///
    /// * `limit` - the limit in bytes, named in the message.
    RequestTooLarge(usize),
    /// 429 — the subscription usage is exhausted.
    ///
    /// * `detail` - the failure detail text of the CLI run.
    /// * `retry_after` - the reset time of the quota record, in whole
    ///   seconds from now. The header exists only when the record knows it.
    RateLimited {
        detail: String,
        retry_after: Option<u64>,
    },
    /// 502 — every other failure of the CLI.
    ///
    /// * `detail` - the failure detail text of the CLI run.
    Upstream(String),
    /// 503 — a flat run cannot start its CLI process. The contract fixes
    /// the header `retry-after: 5`.
    ///
    /// * `cause` - the operating-system error of the failed process start,
    ///   for example `No such file or directory (os error 2)`.
    CliUnavailable(String),
    /// 503 — the proxy shuts down: a live request in progress receives it
    /// (D18). The contract fixes the header `retry-after: 5`; the gateway
    /// repeats the request.
    ShuttingDown,
}

impl ApiError {
    /// The HTTP status of the error.
    pub fn status(&self) -> StatusCode {
        match self {
            ApiError::MissingCredential | ApiError::CredentialRejected => StatusCode::UNAUTHORIZED,
            ApiError::InvalidJson | ApiError::MessagesRequired => StatusCode::BAD_REQUEST,
            ApiError::RequestTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            ApiError::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            ApiError::Upstream(_) => StatusCode::BAD_GATEWAY,
            ApiError::CliUnavailable(_) | ApiError::ShuttingDown => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    /// The `error.type` of the body.
    pub fn error_type(&self) -> &'static str {
        match self {
            ApiError::MissingCredential | ApiError::CredentialRejected => "authentication_error",
            ApiError::InvalidJson | ApiError::MessagesRequired => "invalid_request_error",
            ApiError::RequestTooLarge(_) => "request_too_large",
            ApiError::RateLimited { .. } => "rate_limit_error",
            ApiError::Upstream(_) => "upstream_error",
            ApiError::CliUnavailable(_) | ApiError::ShuttingDown => "api_error",
        }
    }

    /// The message of the body, cut to 300 characters where the contract
    /// says so (the detail texts of the 429 and the 502).
    pub fn message(&self) -> String {
        match self {
            ApiError::MissingCredential => "missing credential: send the subscription token as 'Authorization: Bearer <token>' (or 'x-api-key') - an sk-ant-oat* OAuth token (claude setup-token)".to_string(),
            ApiError::CredentialRejected => "credential rejected: expected an Anthropic OAuth token (sk-ant-oat*). A placeholder value here usually means the LiteLLM deployment for this proxy still carries a dummy api_key instead of the real token".to_string(),
            ApiError::InvalidJson => "invalid JSON body".to_string(),
            ApiError::MessagesRequired => "messages array required".to_string(),
            ApiError::RequestTooLarge(limit) => {
                format!("request body exceeds {limit} bytes")
            }
            ApiError::RateLimited { detail, .. } | ApiError::Upstream(detail) => {
                cut_detail(detail)
            }
            // The status and the retry-after header are the contract here;
            // the message carries the operating-system error of the failed
            // process start, so the operator sees the cause.
            ApiError::CliUnavailable(cause) => {
                format!("claude could not start: {cause}")
            }
            // The message of D18: the proxy shuts down and the request is
            // answered, so the gateway can repeat it.
            ApiError::ShuttingDown => "the proxy shuts down".to_string(),
        }
    }

    /// The complete body of the error, in the shape of the contract. The 429
    /// adds `request_id` at the top level, after `error`.
    pub fn body(&self) -> Value {
        let mut body = json!({
            "type": "error",
            "error": {
                "type": self.error_type(),
                "message": self.message(),
            }
        });
        if let ApiError::RateLimited { .. } = self {
            // 24 hex characters after `req_`, as the contract fixes.
            let request_id = Uuid::new_v4().simple().to_string()[..24].to_string();
            body["request_id"] = json!(format!("req_{request_id}"));
        }
        body
    }

    /// The response headers of the error, as `(name, value)` pairs.
    /// `x-should-retry` rides only on the 429; `retry-after` on the 429 when
    /// the quota record knows the reset time, and on the 503 always (value
    /// 5, the contract value).
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        match self {
            ApiError::RateLimited { retry_after, .. } => {
                let mut headers = vec![("x-should-retry", "true".to_string())];
                if let Some(secs) = retry_after {
                    headers.push(("retry-after", secs.to_string()));
                }
                headers
            }
            ApiError::CliUnavailable(_) | ApiError::ShuttingDown => {
                vec![("retry-after", "5".to_string())]
            }
            _ => Vec::new(),
        }
    }
}

/// Cut a detail text to 300 characters. Characters, not bytes: the message
/// stays readable JSON for every client. The one cut of the contract for
/// every detail-carrying message: the bodies of this module use it, and the
/// evidence cuts of the CLI engine (`cli::cut_evidence`,
/// `cli::cut_evidence_or_empty`) end in it.
///
/// * `detail` - the text to cut.
pub fn cut_detail(detail: &str) -> String {
    detail.chars().take(DETAIL_MAX_CHARS).collect()
}

/// Turn the error into the axum response: the status, the JSON body and the
/// headers of the contract.
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (self.status(), axum::Json(self.body())).into_response();
        let headers = response.headers_mut();
        for (name, value) in self.headers() {
            // The values are numbers or the fixed word "true"; a parse
            // failure cannot happen, and is skipped instead of panicked.
            if let (Ok(name), Ok(value)) =
                (HeaderName::try_from(name), HeaderValue::try_from(value))
            {
                headers.insert(name, value);
            }
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    /// Read the body of a response back as text.
    async fn body_text(response: Response) -> String {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the test body must collect");
        String::from_utf8(bytes.to_vec()).expect("the body is UTF-8")
    }

    #[tokio::test]
    async fn unauthorized_body() {
        for error in [ApiError::MissingCredential, ApiError::CredentialRejected] {
            let response = error.into_response();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(response.headers().get("x-should-retry").is_none());
            let text = body_text(response).await;
            let body: Value = serde_json::from_str(&text).expect("valid JSON");
            assert_eq!(body["type"], "error");
            assert_eq!(body["error"]["type"], "authentication_error");
        }
        // The two messages of the example file, verbatim; neither names a
        // token value.
        assert_eq!(
            ApiError::MissingCredential.message(),
            "missing credential: send the subscription token as 'Authorization: Bearer <token>' (or 'x-api-key') - an sk-ant-oat* OAuth token (claude setup-token)"
        );
        assert_eq!(
            ApiError::CredentialRejected.message(),
            "credential rejected: expected an Anthropic OAuth token (sk-ant-oat*). A placeholder value here usually means the LiteLLM deployment for this proxy still carries a dummy api_key instead of the real token"
        );
    }

    #[tokio::test]
    async fn invalid_request_body() {
        for error in [ApiError::InvalidJson, ApiError::MessagesRequired] {
            let response = error.into_response();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let text = body_text(response).await;
            let body: Value = serde_json::from_str(&text).expect("valid JSON");
            assert_eq!(body["error"]["type"], "invalid_request_error");
            assert!(body.get("request_id").is_none());
        }
        assert_eq!(ApiError::InvalidJson.message(), "invalid JSON body");
        assert_eq!(
            ApiError::MessagesRequired.message(),
            "messages array required"
        );
    }

    #[tokio::test]
    async fn request_too_large_body() {
        let error = ApiError::RequestTooLarge(33554432);
        let response = error.clone().into_response();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let text = body_text(response).await;
        let body: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(body["error"]["type"], "request_too_large");
        assert_eq!(
            body["error"]["message"],
            "request body exceeds 33554432 bytes"
        );
    }

    #[tokio::test]
    async fn rate_limit_body_and_headers() {
        let long_detail = "x".repeat(400);
        let error = ApiError::RateLimited {
            detail: long_detail,
            retry_after: Some(3599),
        };
        let response = error.clone().into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get("x-should-retry").unwrap(), "true");
        assert_eq!(response.headers().get("retry-after").unwrap(), "3599");

        let text = body_text(response).await;
        let body: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(body["error"]["type"], "rate_limit_error");
        // The detail is cut to 300 characters.
        assert_eq!(body["error"]["message"].as_str().map(str::len), Some(300));
        // The request id rides at the top level: `req_` plus 24 hex
        // characters.
        let request_id = body["request_id"].as_str().expect("request_id present");
        assert!(request_id.starts_with("req_"), "request_id: {request_id}");
        assert_eq!(request_id.len(), 4 + 24);
        assert!(
            request_id[4..].chars().all(|c| c.is_ascii_hexdigit()),
            "request_id is hex: {request_id}"
        );

        // Without a known reset time the retry-after header is absent.
        let unknown = ApiError::RateLimited {
            detail: "claude exit 1 in 0.52s: {}".to_string(),
            retry_after: None,
        };
        let response = unknown.into_response();
        assert!(response.headers().get("retry-after").is_none());
    }

    #[tokio::test]
    async fn upstream_body() {
        let error = ApiError::Upstream("claude exit 1 in 0.52s: <no output>".to_string());
        let response = error.clone().into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.headers().get("retry-after").is_none());
        let text = body_text(response).await;
        let body: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(body["error"]["type"], "upstream_error");
        assert_eq!(
            body["error"]["message"],
            "claude exit 1 in 0.52s: <no output>"
        );
        // The detail of an upstream error is cut to 300 characters too.
        let long = ApiError::Upstream("y".repeat(400));
        assert_eq!(long.message().len(), 300);
    }

    #[tokio::test]
    async fn api_error_body_and_headers() {
        // The cause of the failed process start rides in the message, as
        // the review of the batch requires.
        let error = ApiError::CliUnavailable("No such file or directory (os error 2)".to_string());
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        // The contract fixes the value 5.
        assert_eq!(response.headers().get("retry-after").unwrap(), "5");
        assert!(response.headers().get("x-should-retry").is_none());
        let text = body_text(response).await;
        let body: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(body["error"]["type"], "api_error");
        assert_eq!(
            body["error"]["message"],
            "claude could not start: No such file or directory (os error 2)"
        );
        assert!(body.get("request_id").is_none());
    }

    #[tokio::test]
    async fn shutting_down_body_and_headers() {
        // The shutdown of the proxy (D18): the same 503 shape as a CLI that
        // could not start, with its own message of the contract.
        let response = ApiError::ShuttingDown.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get("retry-after").unwrap(), "5");
        assert!(response.headers().get("x-should-retry").is_none());
        let text = body_text(response).await;
        let body: Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "api_error");
        assert_eq!(body["error"]["message"], "the proxy shuts down");
        assert!(body.get("request_id").is_none());
    }
}
