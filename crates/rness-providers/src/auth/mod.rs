//! Anthropic OAuth (PKCE) — the `rness auth` flow.
//!
//! Endpoints, client id, scopes, and header attribution match Claude Code
//! so Pro/Max subscription auth works. Credentials persist through
//! [`store::CredentialStore`] (`~/.rness/credentials.json`).

pub mod declared;
pub mod flow;
pub mod github_copilot;
pub mod openai;
pub mod source;
pub mod store;

/// PKCE helpers (shared with MCP logins).
pub use rness_oauth::pkce;

use rness_oauth::callback::Loopback;
use serde::Deserialize;
use serde_json::json;

use flow::{LoginEvent, LoginFlow, LoginIo, LoginOptions, Prompt};
pub use source::OAuthSource;
pub use store::{CredentialStore, Tokens};

#[derive(Debug, thiserror::Error)]
pub enum TokensError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("credentials file: {0}")]
    Serde(#[from] serde_json::Error),
    #[error(
        "credentials file {} is corrupt ({source}); fix or delete it, then run `rness auth login`",
        path.display()
    )]
    Corrupt {
        path: std::path::PathBuf,
        source: serde_json::Error,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(transparent)]
    Store(#[from] TokensError),
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("oauth: {0}")]
    OAuth(String),
    #[error("no credentials: run `rness auth login` or set ANTHROPIC_API_KEY")]
    NoCredentials,
    /// The token endpoint rejected the refresh token (`invalid_grant`):
    /// revoked, expired, or already spent by another client.
    #[error("refresh token revoked or already used: run `rness auth login` ({0})")]
    InvalidGrant(String),
}

/// Does a token-endpoint error response say the grant itself is bad?
pub(crate) use rness_oauth::is_invalid_grant;

/// How long a refresh waits for another process's refresh to finish.
pub const REFRESH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Cross-process OAuth refresh for the tokens under `key`.
///
/// Holds the store's refresh lease (sidecar file lock) across the grant so
/// only one process spends a rotating refresh token. Under the lease it
/// re-reads the store: tokens another process already refreshed are
/// adopted; otherwise `grant` runs with the freshest stored tokens and the
/// result is saved before the lease is released. If the endpoint still
/// says `invalid_grant` (a client that does not take the lease rotated
/// it), tokens rotated in the store meanwhile are adopted.
pub(crate) async fn refresh_shared<F, Fut>(
    store: &CredentialStore,
    key: &str,
    old: Tokens,
    grant: F,
) -> Result<Tokens, AuthError>
where
    F: FnOnce(Tokens) -> Fut,
    Fut: std::future::Future<Output = Result<Tokens, AuthError>>,
{
    let lease = store.lock_for_refresh(REFRESH_LOCK_WAIT).await?;
    let base = match store.tokens(key)? {
        Some(current)
            if current.access_token != old.access_token
                && !current.access_token.is_empty()
                && !current.is_expired(REFRESH_BUFFER_SECS) =>
        {
            return Ok(current);
        }
        // Someone rotated the refresh token but the access token is stale
        // again: spend the newest refresh token, not ours.
        Some(current) if !current.refresh_token.is_empty() => current,
        _ => old,
    };
    let sent = base.refresh_token.clone();
    match grant(base).await {
        Ok(new) => {
            store.save_tokens_locked(&lease, key, &new)?;
            Ok(new)
        }
        Err(AuthError::InvalidGrant(detail)) => match store.tokens(key)? {
            Some(current)
                if current.refresh_token != sent
                    && !current.access_token.is_empty()
                    && !current.is_expired(REFRESH_BUFFER_SECS) =>
            {
                Ok(current)
            }
            _ => Err(AuthError::InvalidGrant(detail)),
        },
        Err(e) => Err(e),
    }
}

// -- config -----------------------------------------------------------------

pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const AUTHORIZE_URL: &str = "https://claude.com/cai/oauth/authorize";
pub const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
/// Where the manual (no local callback) login sends the browser: the page
/// shows the code to paste back, as `<code>#<state>`.
pub const MANUAL_REDIRECT_URL: &str = "https://platform.claude.com/oauth/code/callback";
pub const SCOPES: &[&str] = &[
    "user:profile",
    "user:inference",
    "user:sessions:claude_code",
    "user:mcp_servers",
    "user:file_upload",
];

/// Refresh when within this many seconds of expiry.
pub const REFRESH_BUFFER_SECS: i64 = 300;

#[derive(Debug, Clone)]
pub struct OAuthConfig {
    pub client_id: String,
    pub authorize_url: String,
    pub token_url: String,
    pub manual_redirect_url: String,
    pub profile_url: String,
    pub scopes: Vec<String>,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            client_id: CLIENT_ID.into(),
            authorize_url: AUTHORIZE_URL.into(),
            token_url: TOKEN_URL.into(),
            manual_redirect_url: MANUAL_REDIRECT_URL.into(),
            profile_url: PROFILE_URL.into(),
            scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
        }
    }
}

// -- token endpoint client -------------------------------------------------

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: i64,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    account: Option<serde_json::Value>,
}

impl TokenResponse {
    fn into_tokens(self) -> Tokens {
        let mut tokens = Tokens {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at: (self.expires_in > 0).then(|| {
                (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(self.expires_in))
                    .to_string()
            }),
            scopes: self
                .scope
                .split(' ')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
            ..Default::default()
        };
        if let Some(account) = self.account {
            // Stored under the camelCase field name.
            tokens.extra.insert(
                "tokenAccount".into(),
                json!({
                    "uuid": account["uuid"],
                    "emailAddress": account["email_address"],
                    "organizationUuid": account["organization_uuid"],
                }),
            );
        }
        tokens
    }
}

pub struct OAuthClient {
    config: OAuthConfig,
    http: reqwest::Client,
}

impl OAuthClient {
    pub fn new(config: OAuthConfig) -> Self {
        Self {
            config,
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
        self.authorize_url_with(challenge, state, redirect_uri, false)
    }

    /// The authorize URL of the manual login: redirects to
    /// [`OAuthConfig::manual_redirect_url`] and asks the page to show the
    /// code (`code=true`) instead of handing it to a local callback.
    pub fn manual_authorize_url(&self, challenge: &str, state: &str) -> String {
        self.authorize_url_with(challenge, state, &self.config.manual_redirect_url, true)
    }

    fn authorize_url_with(
        &self,
        challenge: &str,
        state: &str,
        redirect_uri: &str,
        show_code: bool,
    ) -> String {
        let mut url = reqwest::Url::parse(&self.config.authorize_url).expect("static url");
        if show_code {
            url.query_pairs_mut().append_pair("code", "true");
        }
        url.query_pairs_mut()
            .append_pair("client_id", &self.config.client_id)
            .append_pair("response_type", "code")
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state)
            .append_pair("scope", &self.config.scopes.join(" "));
        url.to_string()
    }

    async fn token_request(&self, body: serde_json::Value) -> Result<Tokens, AuthError> {
        let response = self
            .http
            .post(&self.config.token_url)
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if is_invalid_grant(status, &text) {
            return Err(AuthError::InvalidGrant(format!("http {status}: {text}")));
        }
        if !status.is_success() {
            return Err(AuthError::OAuth(format!(
                "token endpoint http {status}: {text}"
            )));
        }
        let parsed: TokenResponse = serde_json::from_str(&text)
            .map_err(|e| AuthError::OAuth(format!("bad token response: {e}")))?;
        Ok(parsed.into_tokens())
    }

    pub async fn exchange_code(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
        state: &str,
    ) -> Result<Tokens, AuthError> {
        self.token_request(json!({
            "grant_type": "authorization_code",
            "code": code,
            "code_verifier": verifier,
            "client_id": self.config.client_id,
            "redirect_uri": redirect_uri,
            "state": state,
        }))
        .await
    }

    pub async fn refresh(
        &self,
        refresh_token: &str,
        scopes: &[String],
    ) -> Result<Tokens, AuthError> {
        self.token_request(json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": self.config.client_id,
            "scope": scopes.join(" "),
        }))
        .await
    }

    /// Fetch the user profile (subscription type etc.). Non-fatal helper.
    pub async fn profile(&self, access_token: &str) -> Result<serde_json::Value, AuthError> {
        let response = self
            .http
            .get(&self.config.profile_url)
            .bearer_auth(access_token)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(AuthError::OAuth(format!(
                "profile http {}",
                response.status()
            )));
        }
        Ok(response.json().await?)
    }
}

// -- login flow ------------------------------------------------------------

/// The Claude Pro/Max sign-in.
pub struct AnthropicFlow {
    client: OAuthClient,
}

impl Default for AnthropicFlow {
    fn default() -> Self {
        Self::new(OAuthClient::new(OAuthConfig::default()))
    }
}

#[async_trait::async_trait]
impl LoginFlow for AnthropicFlow {
    fn id(&self) -> &str {
        "anthropic"
    }
    fn label(&self) -> &str {
        "Claude"
    }
    fn check(&self, options: &LoginOptions) -> Result<(), AuthError> {
        flow::refuse_enterprise(options)
    }
    async fn login(&self, io: &dyn LoginIo, options: &LoginOptions) -> Result<Tokens, AuthError> {
        if options.manual {
            self.manual_login(io).await
        } else {
            self.browser_login(io).await
        }
    }
    async fn refresh(&self, old: &Tokens) -> Result<Tokens, AuthError> {
        self.client.refresh(&old.refresh_token, &old.scopes).await
    }
    fn describe(&self, tokens: &Tokens) -> Option<String> {
        (!tokens.subscription_type.is_empty())
            .then(|| format!("{} subscription", tokens.subscription_type))
    }
}

impl AnthropicFlow {
    pub fn new(client: OAuthClient) -> Self {
        Self { client }
    }

    /// PKCE through the browser and a local callback.
    async fn browser_login(&self, io: &dyn LoginIo) -> Result<Tokens, AuthError> {
        let verifier = pkce::code_verifier();
        let state = pkce::state();
        let loopback = Loopback::bind(0, "/callback")
            .await
            .map_err(|e| AuthError::OAuth(format!("callback listener: {e}")))?;
        let redirect_uri = format!("http://localhost:{}/callback", loopback.port());
        let url =
            self.client
                .authorize_url(&pkce::code_challenge(&verifier), &state, &redirect_uri);
        io.notify(LoginEvent::OpenUrl { url: &url });
        let code = loopback
            .wait(
                "Authentication successful! You can close this tab and return to the terminal.",
                &state,
                flow::BROWSER_WAIT,
            )
            .await
            .map_err(|e| AuthError::OAuth(e.to_string()))?
            .code;
        self.finish(&code, &verifier, &redirect_uri, &state).await
    }

    /// PKCE without a browser or a local callback, for machines where
    /// neither works (containers, SSH): the person opens the URL anywhere,
    /// signs in, and pastes the `<code>#<state>` the page shows.
    async fn manual_login(&self, io: &dyn LoginIo) -> Result<Tokens, AuthError> {
        let verifier = pkce::code_verifier();
        let state = pkce::state();
        let url = self
            .client
            .manual_authorize_url(&pkce::code_challenge(&verifier), &state);
        io.notify(LoginEvent::ShowUrl { url: &url });
        let mut error = None;
        let code = loop {
            let prompt = Prompt {
                message: "Paste the code the page shows here",
                error,
                ..Default::default()
            };
            let Some(line) = io.prompt(prompt).await? else {
                return Err(AuthError::OAuth("no authorization code entered".into()));
            };
            match pasted_code(&line, &state) {
                Ok(Some(code)) => break code,
                Ok(None) => error = None,
                Err(why) => error = Some(why),
            }
        };
        let redirect_uri = &self.client.config.manual_redirect_url;
        self.finish(&code, &verifier, redirect_uri, &state).await
    }

    /// Exchange the code and fetch the profile (best effort).
    async fn finish(
        &self,
        code: &str,
        verifier: &str,
        redirect_uri: &str,
        state: &str,
    ) -> Result<Tokens, AuthError> {
        let mut tokens = self
            .client
            .exchange_code(code, verifier, redirect_uri, state)
            .await?;
        if let Ok(profile) = self.client.profile(&tokens.access_token).await {
            if let Some(st) = profile["subscription_type"].as_str() {
                tokens.subscription_type = st.to_string();
            }
            if let Some(rt) = profile["rate_limit_tier"].as_str() {
                tokens.rate_limit_tier = rt.to_string();
            }
            tokens.extra.insert("profile".into(), profile);
        }
        Ok(tokens)
    }
}

/// The code in a pasted line `<code>#<state>` of the login whose state is
/// `state`: `Ok(None)` for a blank line, `Err` (why, for the person) for
/// anything else that isn't it.
fn pasted_code(line: &str, state: &str) -> Result<Option<String>, &'static str> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let Some((code, got)) = line.split_once('#') else {
        return Err("that isn't the whole code: copy it with the part after #");
    };
    if code.is_empty() || got.is_empty() || code.contains(char::is_whitespace) {
        return Err("that isn't the whole code: copy it with the part after #");
    }
    if got != state {
        return Err("that code is from another sign-in: paste the one this sign-in's page shows");
    }
    Ok(Some(code.to_string()))
}

// -- credential resolution (per-request) -----------------------------------

/// A resolved credential, ready to attach to a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Credential {
    ApiKey(String),
    /// OAuth bearer token (Claude Pro/Max) — requires the Claude Code
    /// spoof headers.
    OAuth(String),
}

/// Resolves credentials per request: env var > stored API key > stored
/// OAuth tokens (refreshing when near expiry).
pub struct CredentialSource {
    oauth: OAuthSource,
    oauth_only: bool,
}

impl CredentialSource {
    pub fn new(store: CredentialStore) -> Self {
        Self {
            oauth: OAuthSource::new(store, std::sync::Arc::new(AnthropicFlow::default())),
            oauth_only: false,
        }
    }

    /// Override the OAuth client (tests: point the token endpoint at a mock).
    pub fn with_oauth_client(mut self, client: OAuthClient) -> Self {
        self.oauth = self
            .oauth
            .with_flow(std::sync::Arc::new(AnthropicFlow::new(client)));
        self
    }

    pub fn store(&self) -> &CredentialStore {
        self.oauth.store()
    }

    /// Use only the OAuth tokens of the store entry `credential`.
    pub fn oauth_only(mut self, credential: String) -> Self {
        self.oauth = self.oauth.with_key(credential);
        self.oauth_only = true;
        self
    }

    pub async fn resolve(&self) -> Result<Credential, AuthError> {
        if !self.oauth_only {
            if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
                if !key.is_empty() {
                    return Ok(Credential::ApiKey(key));
                }
            }
            if let Some(key) = self.store().api_key("anthropic")? {
                return Ok(Credential::ApiKey(key));
            }
        }
        let tokens = self.oauth.resolve().await?;
        Ok(Credential::OAuth(tokens.access_token))
    }

    /// Force-refresh after a 401. Returns the new credential, or the
    /// original error if refresh is impossible.
    pub async fn handle_unauthorized(&self) -> Result<Credential, AuthError> {
        let tokens = self.oauth.handle_unauthorized().await?;
        Ok(Credential::OAuth(tokens.access_token))
    }
}

#[cfg(test)]
mod tests {
    use super::flow::{sign_in, tests::FakeIo};
    use super::*;

    fn manual() -> LoginOptions {
        LoginOptions {
            manual: true,
            ..Default::default()
        }
    }

    /// The `state` of the first address shown.
    fn shown_state(io: &FakeIo) -> String {
        let url = reqwest::Url::parse(&io.shown.lock().unwrap()[0]).unwrap();
        let state = url.query_pairs().find(|(k, _)| k == "state").unwrap().1;
        state.into_owned()
    }

    #[test]
    fn authorize_url_contains_pkce_params() {
        let client = OAuthClient::new(OAuthConfig::default());
        let url = client.authorize_url("chal", "st", "http://localhost:1234/callback");
        assert!(url.starts_with("https://claude.com/cai/oauth/authorize?"));
        assert!(url.contains("code_challenge=chal"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e"));
        assert!(url.contains("scope=user%3Aprofile+user%3Ainference"));
    }

    #[test]
    fn invalid_grant_detection() {
        use reqwest::StatusCode as S;
        let bad = S::BAD_REQUEST;
        assert!(is_invalid_grant(bad, r#"{"error":"invalid_grant"}"#));
        assert!(is_invalid_grant(
            S::UNAUTHORIZED,
            r#"{"error":{"code":"refresh_token_reused"}}"#
        ));
        assert!(is_invalid_grant(
            bad,
            r#"{"error":"refresh_token_expired"}"#
        ));
        assert!(!is_invalid_grant(bad, r#"{"error":"invalid_request"}"#));
        assert!(!is_invalid_grant(bad, "not json"));
        assert!(!is_invalid_grant(
            S::INTERNAL_SERVER_ERROR,
            r#"{"error":"invalid_grant"}"#
        ));
    }

    /// A token endpoint that accepts the request and never answers.
    pub(crate) async fn stalling_endpoint() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        url
    }

    pub(crate) fn expired(access: &str) -> Tokens {
        Tokens {
            access_token: access.into(),
            refresh_token: "rt0".into(),
            expires_at: Some(
                (jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60)).to_string(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn oauth_requests_have_a_total_timeout_within_the_lease_wait() {
        assert_eq!(crate::OAUTH_REQUEST_TIMEOUT.as_secs(), 30);
        assert!(crate::OAUTH_REQUEST_TIMEOUT <= REFRESH_LOCK_WAIT);
    }

    #[tokio::test]
    async fn stalled_token_endpoint_times_out_and_releases_the_refresh_lease() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let store = CredentialStore::new(&path);
        store.save_tokens("anthropic", &expired("at0")).unwrap();
        let client = OAuthClient::new(OAuthConfig {
            token_url: format!("{}/token", stalling_endpoint().await),
            ..Default::default()
        })
        .with_request_timeout(std::time::Duration::from_millis(300));
        let source = CredentialSource::new(CredentialStore::new(&path))
            .with_oauth_client(client)
            .oauth_only("anthropic".into());
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(std::time::Duration::from_secs(10), source.resolve())
            .await
            .expect("refresh must not hang on a stalled endpoint")
            .unwrap_err();
        assert!(
            matches!(&err, AuthError::Transport(e) if e.is_timeout()),
            "{err}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        // The lease is free again and the stored tokens are untouched.
        store
            .lock_for_refresh(std::time::Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(
            store.tokens("anthropic").unwrap().unwrap().access_token,
            "at0"
        );
    }

    #[test]
    fn manual_authorize_url_shows_the_code_on_anthropics_page() {
        let client = OAuthClient::new(OAuthConfig::default());
        let url = client.manual_authorize_url("chal", "st");
        let parsed = reqwest::Url::parse(&url).unwrap();
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert!(url.starts_with("https://claude.com/cai/oauth/authorize?code=true&"));
        assert_eq!(q["redirect_uri"], MANUAL_REDIRECT_URL);
        assert_eq!(q["code_challenge"], "chal");
        assert_eq!(q["state"], "st");
        assert_eq!(q["response_type"], "code");
        // The callback login never asks for the code to be shown.
        assert!(!client
            .authorize_url("chal", "st", "http://localhost:1/callback")
            .contains("code=true"));
    }

    #[test]
    fn pasted_code_needs_this_logins_state() {
        assert_eq!(pasted_code("  abc#st \n", "st"), Ok(Some("abc".into())));
        assert_eq!(pasted_code("   ", "st"), Ok(None));
        assert!(pasted_code("abc", "st").is_err());
        assert!(pasted_code("#st", "st").is_err());
        assert!(pasted_code("abc#", "st").is_err());
        assert!(pasted_code("a bc#st", "st").is_err());
        assert!(pasted_code("abc#other", "st")
            .unwrap_err()
            .contains("another sign-in"));
    }

    /// A token endpoint that answers one exchange with `answer` and hands
    /// the request body it got to the test.
    async fn token_endpoint(
        answer: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<serde_json::Value>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let body = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        break body[..len].to_string();
                    }
                }
                if n == 0 {
                    break String::new();
                }
            };
            let _ = tx.send(serde_json::from_str(&body).unwrap_or_default());
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                answer.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        });
        (url, rx)
    }

    #[tokio::test]
    async fn manual_login_exchanges_the_pasted_code_and_saves_the_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path().join("credentials.json"));
        let (endpoint, body) = token_endpoint(
            r#"{"access_token":"at1","refresh_token":"rt1","expires_in":3600,"scope":"user:inference user:profile"}"#,
        )
        .await;
        let config = OAuthConfig {
            token_url: format!("{endpoint}/token"),
            // No profile server (a closed port): the fetch fails and is skipped.
            profile_url: {
                let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                format!("http://{}/profile", l.local_addr().unwrap())
            },
            ..Default::default()
        };
        // The person pastes after seeing the URL, with a wrong line first.
        let pasted = std::sync::Mutex::new(Vec::new());
        let io = FakeIo {
            answer: Some(Box::new(move |io| {
                let mut pasted = pasted.lock().unwrap();
                pasted.push(());
                if pasted.len() == 1 {
                    return Some("abc".into());
                }
                Some(format!("the-code#{}", shown_state(io)))
            })),
            ..Default::default()
        };
        let tokens = sign_in(
            &AnthropicFlow::new(OAuthClient::new(config)),
            &io,
            &manual(),
            &store,
            None,
        )
        .await
        .unwrap();
        let state = shown_state(&io);
        assert_eq!(tokens.access_token, "at1");
        let saved = store.tokens("anthropic").unwrap().unwrap();
        assert_eq!(saved.access_token, "at1");
        assert_eq!(saved.refresh_token, "rt1");
        assert_eq!(io.errors.lock().unwrap().len(), 1);
        let body = body.await.unwrap();
        assert_eq!(body["grant_type"], "authorization_code");
        assert_eq!(body["code"], "the-code");
        assert_eq!(body["state"], state.as_str());
        assert_eq!(body["redirect_uri"], MANUAL_REDIRECT_URL);
        assert!(!body["code_verifier"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn manual_login_without_a_code_fails_and_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path().join("credentials.json"));
        let err = sign_in(
            &AnthropicFlow::default(),
            &FakeIo::default(),
            &manual(),
            &store,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no authorization code"), "{err}");
        assert!(store.tokens("anthropic").unwrap().is_none());
    }
}
