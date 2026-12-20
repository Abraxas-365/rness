//! OAuth 2.1 client primitives shared by every rness login: provider
//! subscriptions (`rness auth login`) and remote MCP servers
//! (`rness mcp login`). One copy of the security-sensitive pieces:
//!
//! - [`pkce`]: verifier / S256 challenge / state.
//! - [`callback`]: the one-shot loopback redirect listener and the parser
//!   for a pasted redirect URL (manual login over SSH).
//! - [`file`]: sidecar-locked, atomically replaced 0600 credential files.
//! - [`is_invalid_grant`]: classify a token-endpoint error.

pub mod callback;
pub mod file;
pub mod pkce;

/// Does a token-endpoint error response say the grant itself is bad?
/// Standard OAuth `{"error":"invalid_grant"}`, plus the `refresh_token_*`
/// codes some issuers put in `error` or `error.code`.
pub fn is_invalid_grant(status: reqwest::StatusCode, body: &str) -> bool {
    if status != reqwest::StatusCode::BAD_REQUEST && status != reqwest::StatusCode::UNAUTHORIZED {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let code = match &value["error"] {
        serde_json::Value::String(code) => code.as_str(),
        serde_json::Value::Object(error) => error
            .get("code")
            .and_then(|c| c.as_str())
            .unwrap_or_default(),
        _ => "",
    };
    code == "invalid_grant" || code.starts_with("refresh_token_")
}

/// Constant-time string equality (for `state` and similar secrets).
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_grant_classification() {
        let bad = reqwest::StatusCode::BAD_REQUEST;
        assert!(is_invalid_grant(bad, r#"{"error":"invalid_grant"}"#));
        assert!(is_invalid_grant(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":{"code":"refresh_token_reused"}}"#
        ));
        assert!(!is_invalid_grant(bad, r#"{"error":"invalid_request"}"#));
        assert!(!is_invalid_grant(bad, "not json"));
        assert!(!is_invalid_grant(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"invalid_grant"}"#
        ));
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
    }
}
