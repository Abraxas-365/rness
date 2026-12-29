//! "Sign in with ChatGPT" — OpenAI OAuth (PKCE) for using a ChatGPT
//! Plus/Pro subscription through the Codex backend.
//!
//! Endpoints and the public client id match Codex CLI. The account id
//! rides inside the id_token JWT (`https://api.openai.com/auth` claim);
//! we base64-decode the payload without verifying — the server verifies,
//! we only route.

use serde::Deserialize;
use serde_json::Value;

use rness_oauth::callback::Loopback;

use super::flow::{LoginEvent, LoginFlow, LoginIo, LoginOptions, BROWSER_WAIT};
use super::{pkce, AuthError, Tokens};

pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const ISSUER: &str = "https://auth.openai.com";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const SCOPE: &str = "openid profile email offline_access";
/// The redirect is registered for exactly this port and path.
pub const CALLBACK_PORT: u16 = 1455;
pub const CALLBACK_PATH: &str = "/auth/callback";
/// JWT claim namespace where ChatGPT embeds auth metadata.
pub const JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";

/// The provider key these tokens are stored under.
pub const STORE_KEY: &str = "openai-chatgpt";

// -- token endpoint client -------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    #[serde(default)]
    pub id_token: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: i64,
}

impl TokenResponse {
    /// Convert to persisted form, extracting account id + email from JWTs.
    pub fn into_tokens(self) -> Tokens {
        let expires_in = if self.expires_in > 0 {
            self.expires_in
        } else {
            3600
        };
        let mut tokens = Tokens {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at: Some(
                (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(expires_in)).to_string(),
            ),
            ..Default::default()
        };
        if let Some(id) =
            extract_account_id(&self.id_token).or_else(|| extract_account_id(&tokens.access_token))
        {
            tokens.extra.insert("accountId".into(), Value::String(id));
        }
        if let Some(email) =
            jwt_claims(&self.id_token).and_then(|c| c["email"].as_str().map(String::from))
        {
            tokens.extra.insert("email".into(), Value::String(email));
        }
        tokens
    }
}

/// The ChatGPT account id a stored token routes to.
pub fn account_id(tokens: &Tokens) -> Option<&str> {
    tokens.extra.get("accountId").and_then(|v| v.as_str())
}

/// Decode a JWT payload (no verification — routing metadata only).
fn jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn extract_account_id(token: &str) -> Option<String> {
    let claims = jwt_claims(token)?;
    if let Some(id) = claims["chatgpt_account_id"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_string());
    }
    if let Some(id) = claims[JWT_CLAIM_PATH]["chatgpt_account_id"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        return Some(id.to_string());
    }
    // Fallback: first organization id.
    claims["organizations"][0]["id"].as_str().map(String::from)
}

/// OAuth client for auth.openai.com. Token requests are form-encoded
/// (unlike Anthropic's JSON endpoint).
pub struct CodexOAuthClient {
    token_url: String,
    authorize_url: String,
    http: reqwest::Client,
}

impl Default for CodexOAuthClient {
    fn default() -> Self {
        Self {
            token_url: TOKEN_URL.into(),
            authorize_url: AUTHORIZE_URL.into(),
            http: crate::oauth_http_client(crate::OAUTH_REQUEST_TIMEOUT),
        }
    }
}

impl CodexOAuthClient {
    /// Point at a mock server (tests).
    pub fn with_base_url(base: &str) -> Self {
        Self {
            token_url: format!("{base}/oauth/token"),
            authorize_url: format!("{base}/oauth/authorize"),
            http: crate::oauth_http_client(crate::OAUTH_REQUEST_TIMEOUT),
        }
    }

    /// Override the total request timeout (tests).
    #[cfg(test)]
    pub(crate) fn with_request_timeout(mut self, total: std::time::Duration) -> Self {
        self.http = crate::oauth_http_client(total);
        self
    }

    pub fn authorize_url(&self, challenge: &str, state: &str, redirect_uri: &str) -> String {
        let mut url = reqwest::Url::parse(&self.authorize_url).expect("static url");
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", CLIENT_ID)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", SCOPE)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("id_token_add_organizations", "true")
            .append_pair("codex_cli_simplified_flow", "true")
            .append_pair("state", state)
            .append_pair("originator", "rness");
        url.to_string()
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<TokenResponse, AuthError> {
        let response = self.http.post(&self.token_url).form(form).send().await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if super::is_invalid_grant(status, &text) {
            return Err(AuthError::InvalidGrant(format!("http {status}: {text}")));
        }
        if !status.is_success() {
            return Err(AuthError::OAuth(format!(
                "token endpoint http {status}: {text}"
            )));
        }
        serde_json::from_str(&text)
            .map_err(|e| AuthError::OAuth(format!("bad token response: {e}")))
    }

    pub async fn exchange_code(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
    ) -> Result<TokenResponse, AuthError> {
        self.token_request(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", CLIENT_ID),
            ("code_verifier", verifier),
        ])
        .await
    }

    pub async fn refresh(&self, refresh_token: &str) -> Result<TokenResponse, AuthError> {
        self.token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", CLIENT_ID),
        ])
        .await
    }
}

// -- login flow ------------------------------------------------------------

/// The ChatGPT Plus/Pro sign-in: browser PKCE on the registered port.
#[derive(Default)]
pub struct ChatGptFlow {
    client: CodexOAuthClient,
}

impl ChatGptFlow {
    pub fn new(client: CodexOAuthClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl LoginFlow for ChatGptFlow {
    fn id(&self) -> &str {
        STORE_KEY
    }
    fn aliases(&self) -> &[&str] {
        &["chatgpt", "openai"]
    }
    fn label(&self) -> &str {
        "ChatGPT"
    }
    async fn login(&self, io: &dyn LoginIo, _: &LoginOptions) -> Result<Tokens, AuthError> {
        let verifier = pkce::code_verifier();
        let state = pkce::state();
        // The redirect URI is registered for this exact port: no ephemeral
        // port here (unlike the Anthropic flow).
        let loopback = Loopback::bind(CALLBACK_PORT, CALLBACK_PATH)
            .await
            .map_err(|e| {
                AuthError::OAuth(format!(
                    "cannot listen on localhost:{CALLBACK_PORT} (is another login or Codex CLI \
                     running?): {e}"
                ))
            })?;
        let redirect_uri = format!("http://localhost:{CALLBACK_PORT}{CALLBACK_PATH}");
        let url =
            self.client
                .authorize_url(&pkce::code_challenge(&verifier), &state, &redirect_uri);
        io.notify(LoginEvent::OpenUrl { url: &url });
        let code = loopback
            .wait(
                "Signed in with ChatGPT! You can close this tab and return to the terminal.",
                &state,
                BROWSER_WAIT,
            )
            .await
            .map_err(|e| AuthError::OAuth(e.to_string()))?
            .code;
        let response = self
            .client
            .exchange_code(&code, &verifier, &redirect_uri)
            .await?;
        Ok(response.into_tokens())
    }
    async fn refresh(&self, old: &Tokens) -> Result<Tokens, AuthError> {
        Ok(self.client.refresh(&old.refresh_token).await?.into_tokens())
    }
    fn describe(&self, tokens: &Tokens) -> Option<String> {
        Some(tokens.extra.get("email")?.as_str()?.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{CredentialStore, OAuthSource};

    fn fake_jwt(payload: serde_json::Value) -> String {
        use base64::Engine as _;
        let enc = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        format!(
            "{}.{}.{}",
            enc(b"{}"),
            enc(payload.to_string().as_bytes()),
            enc(b"sig")
        )
    }

    #[tokio::test]
    async fn stalled_token_endpoint_times_out_and_releases_the_refresh_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = CredentialStore::new(&path);
        store
            .save_tokens(STORE_KEY, &super::super::tests::expired("at0"))
            .unwrap();
        let base = super::super::tests::stalling_endpoint().await;
        let client = CodexOAuthClient::with_base_url(&base)
            .with_request_timeout(std::time::Duration::from_millis(300));
        let source = OAuthSource::new(
            CredentialStore::new(&path),
            std::sync::Arc::new(ChatGptFlow::new(client)),
        );
        let err = tokio::time::timeout(std::time::Duration::from_secs(10), source.resolve())
            .await
            .expect("refresh must not hang on a stalled endpoint")
            .unwrap_err();
        assert!(
            matches!(&err, AuthError::Transport(e) if e.is_timeout()),
            "{err}"
        );
        store
            .lock_for_refresh(std::time::Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(
            store.tokens(STORE_KEY).unwrap().unwrap().access_token,
            "at0"
        );
    }

    #[test]
    fn account_id_from_nested_claim() {
        let jwt = fake_jwt(serde_json::json!({
            "email": "a@b.c",
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-1" },
        }));
        assert_eq!(extract_account_id(&jwt), Some("acct-1".to_string()));
    }

    #[test]
    fn account_id_falls_back_to_first_org() {
        let jwt = fake_jwt(serde_json::json!({
            "organizations": [{"id": "org-9"}],
        }));
        assert_eq!(extract_account_id(&jwt), Some("org-9".to_string()));
    }

    #[test]
    fn token_response_extracts_account_and_email() {
        let jwt = fake_jwt(serde_json::json!({
            "email": "me@example.com",
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-2" },
        }));
        let tokens = TokenResponse {
            id_token: jwt,
            access_token: "at".into(),
            refresh_token: "rt".into(),
            expires_in: 3600,
        }
        .into_tokens();
        assert_eq!(account_id(&tokens), Some("acct-2"));
        assert_eq!(tokens.extra["email"], "me@example.com");
        assert!(tokens.expires_at.is_some());
    }

    #[test]
    fn authorize_url_has_codex_params() {
        let client = CodexOAuthClient::default();
        let url = client.authorize_url("chal", "st", "http://localhost:1455/auth/callback");
        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?"));
        assert!(url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
        assert!(url.contains("codex_cli_simplified_flow=true"));
        assert!(url.contains("id_token_add_organizations=true"));
        assert!(url.contains("originator=rness"));
        assert!(url.contains("code_challenge_method=S256"));
    }
}
