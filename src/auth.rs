//! Authentication: the per-request credential of the contract.
//!
//! The token rides in `Authorization: Bearer <token>` (the prefix match
//! ignores case) or, without a Bearer token, in `x-api-key`. Only a token
//! with the prefix `sk-ant-oat` is accepted — v2 serves subscription tokens
//! only. A Bearer token wins over `x-api-key`, because the gateway forwards
//! the `x-api-key` of the client, and the Bearer token is the credential of
//! the gateway deployment. Neither 401 message contains the token.
//!
//! Rust concept: `Option` and `?`. Every header is an `Option<&str>`, and
//! the lookup walks the `Option` values with `?` and combinators instead of
//! null checks.

use crate::error::ApiError;

/// The accepted token prefix: the long-lived OAuth token of
/// `claude setup-token`. The check is case-sensitive, like today.
pub const OAUTH_TOKEN_PREFIX: &str = "sk-ant-oat";

/// Validate the caller's credential and return the token.
///
/// * `authorization` - the raw value of the `Authorization` header, if any.
/// * `x_api_key` - the raw value of the `x-api-key` header, if any.
///
/// The Bearer prefix match ignores case; a Bearer token wins over
/// `x-api-key` (an empty Bearer value counts as no Bearer token, as today).
/// The error variants carry the fixed 401 messages, which never echo the
/// token.
///
/// Rust concept: the lifetime `'a`. It says the returned token borrows from
/// one of the two inputs, not from a value this function owns — Rust writes
/// the same name on the inputs and on the result, so the compiler can check
/// that the token never outlives the header values it points into.
pub fn authenticate<'a>(
    authorization: Option<&'a str>,
    x_api_key: Option<&'a str>,
) -> Result<&'a str, ApiError> {
    let mut token = authorization.and_then(bearer_token).unwrap_or("");
    if token.is_empty() {
        token = x_api_key.map(str::trim).unwrap_or("");
    }
    if token.is_empty() {
        return Err(ApiError::MissingCredential);
    }
    if !token.starts_with(OAUTH_TOKEN_PREFIX) {
        return Err(ApiError::CredentialRejected);
    }
    Ok(token)
}

/// The token part of a `Bearer` header value: the rest after the prefix,
/// trimmed. `None` when the value has no `Bearer ` prefix; the prefix match
/// ignores case.
///
/// * `value` - the raw header value.
fn bearer_token(value: &str) -> Option<&str> {
    // The comparison runs on the bytes, so a multi-byte character at the
    // cut cannot panic the way a `str` slice at byte 7 would (`"Beare€r x"`
    // cuts through the `€`). `get(7..)` is safe in the same case: it
    // returns `None` for a missing character boundary, and the header then
    // counts as no Bearer value — the same 401 the Python proxy answers.
    if value.len() >= 7 && value.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ") {
        value.get(7..).map(str::trim)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    /// Assert the 401 with the `MissingCredential` variant of the contract.
    fn expect_missing(result: Result<&str, ApiError>) {
        let error = result.expect_err("the credential must be rejected");
        assert!(
            matches!(error, ApiError::MissingCredential),
            "error: {error:?}"
        );
        assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(error.error_type(), "authentication_error");
    }

    /// Assert the 401 with the `CredentialRejected` variant of the contract.
    fn expect_rejected(result: Result<&str, ApiError>) {
        let error = result.expect_err("the credential must be rejected");
        assert!(
            matches!(error, ApiError::CredentialRejected),
            "error: {error:?}"
        );
        assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(error.error_type(), "authentication_error");
    }

    #[test]
    fn no_credential_is_401() {
        expect_missing(authenticate(None, None));
        expect_missing(authenticate(Some(""), None));
        // A "Bearer " value without a token is no Bearer token: the lookup
        // falls through to x-api-key, which is absent here.
        expect_missing(authenticate(Some("Bearer "), None));
        expect_missing(authenticate(None, Some("   ")));
    }

    #[test]
    fn other_prefix_is_401() {
        // The metered API-key prefix is rejected: v2 serves subscription
        // tokens only (Decisions, question 8).
        expect_rejected(authenticate(Some("Bearer sk-ant-api04-realkey"), None));
        expect_rejected(authenticate(None, Some("sk-ant-api04-realkey")));
        // A placeholder value from an un-migrated gateway deployment.
        expect_rejected(authenticate(Some("Bearer sk-placeholder"), None));
    }

    #[test]
    fn multi_byte_character_at_the_boundary_is_401() {
        // "Beare€r x": byte 7 sits inside the three-byte `€`. A `str` slice
        // at that point would panic; the byte comparison sends the value to
        // x-api-key, which is absent — the same 401 the Python proxy
        // answers for this input.
        expect_missing(authenticate(Some("Beare€r x"), None));
    }

    #[test]
    fn bearer_wins_over_x_api_key() {
        // The gateway forwards the client's x-api-key; the Bearer token is
        // the deployment credential and must win.
        let token = authenticate(
            Some("Bearer sk-ant-oat-deployment"),
            Some("sk-ant-oat-client"),
        )
        .expect("the bearer token must win");
        assert_eq!(token, "sk-ant-oat-deployment");
    }

    #[test]
    fn bearer_token_accepted() {
        // The prefix match of the word Bearer ignores case.
        let token = authenticate(Some("BeArEr sk-ant-oat-abc123"), None)
            .expect("a subscription token must be accepted");
        assert_eq!(token, "sk-ant-oat-abc123");
    }

    #[test]
    fn x_api_key_accepted_without_bearer() {
        let token = authenticate(None, Some("  sk-ant-oat-from-header  "))
            .expect("x-api-key carries the credential without a Bearer token");
        assert_eq!(token, "sk-ant-oat-from-header");
    }
}
