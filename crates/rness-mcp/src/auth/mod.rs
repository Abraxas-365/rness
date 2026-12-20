//! OAuth 2.1 for HTTP MCP servers (MCP authorization spec 2025-11-25).
//!
//! - [`login`]: discovery → client registration (pre-registered or RFC
//!   7591 DCR) → authorization code + PKCE S256 with an RFC 8707
//!   `resource` → tokens saved in [`store::McpAuthStore`]. Only ever run
//!   by an explicit user action: connecting never opens a browser.
//! - [`McpAuth`]: the runtime side used by the HTTP transport. It attaches
//!   the stored bearer token, refreshes it shortly before expiry, and after
//!   a 401 refreshes (once, under a cross-process lock) so the request can
//!   be retried once. Anything else surfaces as
//!   [`crate::McpError::AuthRequired`] with the login command.

pub mod challenge;
pub mod discovery;
pub mod store;

use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use serde_json::Value;

pub use challenge::BearerChallenge;
pub use discovery::Discovered;
pub use store::{McpAuthStore, ServerEntry, StoredClient, StoredTokens};

/// Refresh this long before the recorded expiry.
const REFRESH_BUFFER_SECS: u64 = 60;
/// How long a browser login waits for the redirect.
pub const LOGIN_WAIT: Duration = Duration::from_secs(300);
const CALLBACK_PATH: &str = "/callback";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("OAuth discovery: {0}")]
    Discovery(String),
    #[error("OAuth HTTP: {0}")]
    Http(String),
    #[error("MCP credentials: {0}")]
    Store(String),
    #[error(transparent)]
    Callback(#[from] rness_oauth::callback::CallbackError),
    #[error("token endpoint: {0}")]
    Token(String),
    /// The refresh token is revoked, expired or already spent.
    #[error("refresh token rejected ({0})")]
    InvalidGrant(String),
    #[error("client registration: {0}")]
    Registration(String),
    #[error("login cancelled")]
    Cancelled,
}

/// How a server uses OAuth.
#[derive(Clone, Default, PartialEq, Eq)]
pub enum AuthMode {
    /// Use stored tokens when present; a 401 Bearer challenge reports
    /// that a login is needed.
    #[default]
    Auto,
    /// Never attach OAuth tokens (a 401 is a plain error).
    None,
    /// Like `Auto`, with a pre-registered client and/or fixed scopes.
    Client {
        client_id: Option<String>,
        client_secret: Option<String>,
        scopes: Option<String>,
    },
}

impl std::fmt::Debug for AuthMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => f.write_str("Auto"),
            Self::None => f.write_str("None"),
            Self::Client {
                client_id,
                client_secret,
                scopes,
            } => f
                .debug_struct("Client")
                .field("client_id", client_id)
                .field(
                    "client_secret",
                    &client_secret.as_ref().map(|_| "<redacted>"),
                )
                .field("scopes", scopes)
                .finish(),
        }
    }
}

impl AuthMode {
    pub fn client_id(&self) -> Option<&str> {
        match self {
            Self::Client { client_id, .. } => client_id.as_deref(),
            _ => None,
        }
    }
    pub fn client_secret(&self) -> Option<&str> {
        match self {
            Self::Client { client_secret, .. } => client_secret.as_deref(),
            _ => None,
        }
    }
    pub fn scopes(&self) -> Option<&str> {
        match self {
            Self::Client { scopes, .. } => scopes.as_deref(),
            _ => None,
        }
    }
}

/// OAuth settings of one HTTP server.
#[derive(Clone, Debug, Default)]
pub struct AuthConfig {
    pub mode: AuthMode,
    /// Credentials file; `None` = [`McpAuthStore::default_path`].
    pub store: Option<std::path::PathBuf>,
}

impl AuthConfig {
    pub fn store(&self) -> McpAuthStore {
        McpAuthStore::new(
            self.store
                .clone()
                .unwrap_or_else(McpAuthStore::default_path),
        )
    }
}

/// The text a user (or the model) sees when a server needs a login.
pub fn login_hint(server: &str, url: &str) -> String {
    format!(
        "run `/mcp login {server}` in rness, or `rness mcp login {url}` in a terminal, then reconnect"
    )
}

fn truncate(s: &str) -> String {
    let s = s.trim();
    match s.char_indices().nth(300) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// An OAuth error body reduced to `error` / `error_description` (RFC 6749
/// §5.2): these messages reach notices, logs and the model, and a raw body
/// could echo anything.
fn oauth_error(text: &str) -> String {
    let Ok(body) = serde_json::from_str::<Value>(text) else {
        return "non-JSON error response".into();
    };
    match (body["error"].as_str(), body["error_description"].as_str()) {
        (Some(error), Some(description)) => truncate(&format!("{error}: {description}")),
        (Some(error), None) => truncate(error),
        _ => "error response without an error code".into(),
    }
}

// -- token endpoint ---------------------------------------------------------

struct TokenGrant {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
}

fn client_auth(
    request: reqwest::RequestBuilder,
    form: &mut Vec<(&'static str, String)>,
    client: &StoredClient,
    methods: &[String],
) -> reqwest::RequestBuilder {
    form.push(("client_id", client.client_id.clone()));
    let Some(secret) = &client.client_secret else {
        return request;
    };
    let basic_only = methods.iter().any(|m| m == "client_secret_basic")
        && !methods.iter().any(|m| m == "client_secret_post");
    if basic_only {
        use base64::Engine;
        let enc = |s: &str| url_form_encode(s);
        let pair = format!("{}:{}", enc(&client.client_id), enc(secret));
        request.header(
            "Authorization",
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(pair)
            ),
        )
    } else {
        form.push(("client_secret", secret.clone()));
        request
    }
}

/// `application/x-www-form-urlencoded` component (RFC 6749 §2.3.1).
fn url_form_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn token_request(
    http: &reqwest::Client,
    token_endpoint: &str,
    client: &StoredClient,
    methods: &[String],
    mut form: Vec<(&'static str, String)>,
) -> Result<TokenGrant, AuthError> {
    let request = http
        .post(token_endpoint)
        .header("Accept", "application/json");
    let request = client_auth(request, &mut form, client, methods);
    let response = request
        .form(&form)
        .send()
        .await
        .map_err(|e| AuthError::Http(format!("token endpoint: {}", e.without_url())))?;
    let status = response.status();
    let text = discovery::capped_text(response).await?;
    if rness_oauth::is_invalid_grant(status, &text) {
        return Err(AuthError::InvalidGrant(format!(
            "HTTP {status}: {}",
            oauth_error(&text)
        )));
    }
    if !status.is_success() {
        return Err(AuthError::Token(format!(
            "HTTP {status}: {}",
            oauth_error(&text)
        )));
    }
    let body: Value =
        serde_json::from_str(&text).map_err(|_| AuthError::Token("response is not JSON".into()))?;
    let access_token = body["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError::Token("response has no access_token".into()))?
        .to_string();
    if let Some(kind) = body["token_type"].as_str() {
        if !kind.eq_ignore_ascii_case("bearer") {
            return Err(AuthError::Token(format!(
                "unsupported token_type {kind:?} (only Bearer)"
            )));
        }
    }
    Ok(TokenGrant {
        access_token,
        refresh_token: body["refresh_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
        expires_in: body["expires_in"]
            .as_u64()
            .or_else(|| body["expires_in"].as_str().and_then(|s| s.parse().ok())),
        scope: body["scope"].as_str().map(String::from),
    })
}

impl TokenGrant {
    fn into_stored(
        self,
        previous_refresh: Option<String>,
        requested_scope: Option<&str>,
    ) -> StoredTokens {
        StoredTokens {
            access_token: self.access_token,
            // RFC 6749 §6: no new refresh token means keep the old one.
            refresh_token: self.refresh_token.or(previous_refresh),
            expires_at: self.expires_in.map(|s| store::now_secs().saturating_add(s)),
            scope: self.scope.or_else(|| requested_scope.map(String::from)),
            extra: Default::default(),
        }
    }
}

async fn refresh_grant(
    http: &reqwest::Client,
    entry: &ServerEntry,
    refresh_token: &str,
) -> Result<StoredTokens, AuthError> {
    let form = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh_token.to_string()),
        ("resource", entry.resource.clone()),
    ];
    let methods = entry
        .extra
        .get("token_auth_methods")
        .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
        .unwrap_or_default();
    let grant = token_request(http, &entry.token_endpoint, &entry.client, &methods, form).await?;
    let scope = entry.tokens.as_ref().and_then(|t| t.scope.clone());
    Ok(grant.into_stored(Some(refresh_token.to_string()), scope.as_deref()))
}

// -- registration -----------------------------------------------------------

async fn register(
    http: &reqwest::Client,
    endpoint: &str,
    redirect_uri: &str,
    scope: Option<&str>,
) -> Result<StoredClient, AuthError> {
    let mut body = serde_json::json!({
        "client_name": "rness",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if let Some(scope) = scope {
        body["scope"] = scope.into();
    }
    let response = http
        .post(endpoint)
        .header("Accept", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| AuthError::Http(format!("registration: {}", e.without_url())))?;
    let status = response.status();
    let text = discovery::capped_text(response).await?;
    if !status.is_success() {
        return Err(AuthError::Registration(format!(
            "HTTP {status}: {}",
            oauth_error(&text)
        )));
    }
    let body: Value = serde_json::from_str(&text)
        .map_err(|_| AuthError::Registration("response is not JSON".into()))?;
    let client_id = body["client_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError::Registration("response has no client_id".into()))?;
    Ok(StoredClient {
        client_id: client_id.into(),
        client_secret: body["client_secret"].as_str().map(String::from),
        redirect_uri: redirect_uri.into(),
        source: "dcr".into(),
        extra: Default::default(),
    })
}

fn redirect_port(uri: &str) -> Option<u16> {
    Url::parse(uri).ok()?.port()
}

// -- login --------------------------------------------------------------------

/// What `login` needs besides the server URL.
#[derive(Clone)]
pub struct LoginOptions {
    /// Local name to remember for this server (`rness mcp login <name>`).
    pub name: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// Space-separated scopes overriding discovery.
    pub scope: Option<String>,
    /// Per HTTP request.
    pub timeout: Duration,
    /// How long to wait for the browser redirect / a pasted URL.
    pub wait: Duration,
    pub store: McpAuthStore,
}

impl std::fmt::Debug for LoginOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginOptions")
            .field("name", &self.name)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl LoginOptions {
    pub fn new(store: McpAuthStore) -> Self {
        Self {
            name: None,
            client_id: None,
            client_secret: None,
            scope: None,
            timeout: Duration::from_secs(30),
            wait: LOGIN_WAIT,
            store,
        }
    }
}

/// Receives the authorize URL and the loopback redirect URI.
pub type OnAuthorizeUrl = Box<dyn Fn(&str, &str) + Send + Sync>;

/// How `login` talks to the person.
pub struct LoginIo {
    /// Called once with the authorize URL. The caller opens a browser (or
    /// not, for manual logins) and tells the person what to do.
    pub on_url: OnAuthorizeUrl,
    /// Pasted redirect URLs (manual login over SSH). Raced against the
    /// loopback listener; `None` = browser only.
    pub paste: Option<tokio::sync::mpsc::Receiver<String>>,
    /// Called for a pasted line that is not this login's redirect.
    pub on_invalid_paste: Box<dyn Fn(&str) + Send + Sync>,
}

#[derive(Debug, Clone)]
pub struct LoginOutcome {
    pub url: String,
    pub issuer: String,
    pub scope: Option<String>,
    pub expires_at: Option<u64>,
    pub refreshable: bool,
}

/// Canonical server URL: what the store is keyed by.
pub fn canonical_url(url: &str) -> Result<Url, AuthError> {
    let parsed = Url::parse(url.trim())
        .map_err(|_| AuthError::Discovery(format!("invalid MCP URL {url:?}")))?;
    if !(parsed.scheme() == "https"
        || (parsed.scheme() == "http" && discovery::is_loopback(&parsed)))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AuthError::Discovery(
            "MCP OAuth requires an HTTPS URL (HTTP only on loopback) without credentials or fragment"
                .into(),
        ));
    }
    Ok(parsed)
}

/// Store key for a configured server URL (the URL as configured, so
/// runtime and login agree without re-normalizing).
pub fn store_key(url: &str) -> String {
    url.trim().to_string()
}

/// Interactive login for the MCP server at `url`. Never stores anything
/// unless the whole flow succeeds.
pub async fn login(
    url: &str,
    options: LoginOptions,
    io: LoginIo,
) -> Result<LoginOutcome, AuthError> {
    let server = canonical_url(url)?;
    let key = store_key(url);
    let http = discovery::oauth_client(options.timeout);

    let challenge = discovery::probe(&http, &server).await?;
    let mut found = discovery::discover(&http, &server, challenge.as_ref()).await?;
    if let Some(scope) = options.scope.as_deref().filter(|s| !s.trim().is_empty()) {
        found.scope = Some(scope.trim().to_string());
    }

    let existing = options.store.entry(&key)?;
    // A cached client is only valid for the same authorization server.
    let mut cached = existing
        .as_ref()
        .filter(|e| e.issuer == found.issuer)
        .map(|e| e.client.clone());
    if let Some(id) = &options.client_id {
        // A changed secret replaces the cached pre-registered client.
        if cached
            .as_ref()
            .is_none_or(|c| &c.client_id != id || c.client_secret != options.client_secret)
        {
            cached = None;
        }
    } else if cached.as_ref().is_some_and(|c| c.source != "dcr") {
        // Previously pre-registered, now not passed: register afresh.
        cached = None;
    }

    // Bind the callback: reuse the registered port when possible.
    let preferred = cached
        .as_ref()
        .and_then(|c| redirect_port(&c.redirect_uri))
        .unwrap_or(0);
    let loopback = match rness_oauth::callback::Loopback::bind(preferred, CALLBACK_PATH).await {
        Ok(lb) => lb,
        Err(_) if preferred != 0 => {
            // Busy: a DCR client re-registers on a new port.
            if cached.as_ref().is_some_and(|c| c.source == "dcr") {
                cached = None;
            }
            rness_oauth::callback::Loopback::bind(0, CALLBACK_PATH)
                .await
                .map_err(|e| AuthError::Http(format!("callback listener: {e}")))?
        }
        Err(e) => return Err(AuthError::Http(format!("callback listener: {e}"))),
    };
    let redirect_uri = loopback.redirect_uri();

    let client = match (cached, &options.client_id) {
        (Some(c), _) if c.redirect_uri == redirect_uri => c,
        (_, Some(id)) => StoredClient {
            client_id: id.clone(),
            client_secret: options.client_secret.clone(),
            redirect_uri: redirect_uri.clone(),
            source: "preregistered".into(),
            extra: Default::default(),
        },
        (_, None) => match &found.registration_endpoint {
            Some(endpoint) => register(&http, endpoint, &redirect_uri, found.scope.as_deref()).await?,
            None => {
                return Err(AuthError::Registration(format!(
                    "{} supports neither dynamic client registration nor a client we know; \
                     pass a pre-registered client (`--client-id`, or `auth = {{ client_id = ... }}`)",
                    found.issuer
                )))
            }
        },
    };

    let verifier = rness_oauth::pkce::code_verifier();
    let state = rness_oauth::pkce::state();
    let mut authorize = Url::parse(&found.authorization_endpoint)
        .map_err(|_| AuthError::Discovery("bad authorization_endpoint".into()))?;
    {
        let mut q = authorize.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair(
                "code_challenge",
                &rness_oauth::pkce::code_challenge(&verifier),
            )
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", &found.resource);
        if let Some(scope) = &found.scope {
            q.append_pair("scope", scope);
        }
    }
    (io.on_url)(authorize.as_str(), &redirect_uri);

    let success = "Signed in. You can close this tab and return to rness.";
    let params = {
        let browser = loopback.wait(success, &state, options.wait);
        tokio::pin!(browser);
        match io.paste {
            None => browser.await?,
            Some(mut paste) => loop {
                tokio::select! {
                    result = &mut browser => break result?,
                    line = paste.recv() => match line {
                        None => break (&mut browser).await?,
                        Some(line) => match rness_oauth::callback::parse_pasted_redirect(&line, &redirect_uri) {
                            Ok(Some(params)) => break params,
                            Ok(None) => {}
                            Err(rness_oauth::callback::CallbackError::NotRedirect(why)) => (io.on_invalid_paste)(why),
                            Err(other) => return Err(other.into()),
                        },
                    },
                }
            },
        }
    };
    let code = params.verify(&state, Some(&found.issuer), found.iss_in_response)?;

    let form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code),
        ("redirect_uri", redirect_uri.clone()),
        ("code_verifier", verifier),
        ("resource", found.resource.clone()),
    ];
    let grant = match token_request(
        &http,
        &found.token_endpoint,
        &client,
        &found.token_auth_methods,
        form,
    )
    .await
    {
        Ok(grant) => grant,
        Err(error) => {
            // A rejected DCR client is dropped so the next login registers anew.
            if client.source == "dcr" {
                let client_id = client.client_id.clone();
                let _ = options
                    .store
                    .update_async(&key, move |slot| {
                        if slot
                            .as_ref()
                            .is_some_and(|e| e.client.client_id == client_id)
                        {
                            *slot = None;
                        }
                    })
                    .await;
            }
            return Err(error);
        }
    };
    let tokens = grant.into_stored(None, found.scope.as_deref());
    let outcome = LoginOutcome {
        url: key.clone(),
        issuer: found.issuer.clone(),
        scope: tokens.scope.clone(),
        expires_at: tokens.expires_at,
        refreshable: tokens.refresh_token.is_some(),
    };
    let mut extra = std::collections::BTreeMap::new();
    if !found.token_auth_methods.is_empty() {
        extra.insert(
            "token_auth_methods".to_string(),
            serde_json::json!(found.token_auth_methods),
        );
    }
    let entry = ServerEntry {
        name: options
            .name
            .clone()
            .or_else(|| existing.as_ref().and_then(|e| e.name.clone())),
        resource: found.resource,
        issuer: found.issuer,
        token_endpoint: found.token_endpoint,
        revocation_endpoint: found.revocation_endpoint,
        client,
        tokens: Some(tokens),
        extra,
    };
    options
        .store
        .update_async(&key, move |slot| *slot = Some(entry))
        .await?;
    Ok(outcome)
}

/// Forget the login for `url`. With `revoke`, best-effort RFC 7009
/// revocation of the refresh token first. `Ok(false)` if none was stored.
pub async fn logout(store: &McpAuthStore, url: &str, revoke: bool) -> Result<bool, AuthError> {
    let key = store_key(url);
    let Some(entry) = store.update_async(&key, |slot| slot.take()).await? else {
        return Ok(false);
    };
    if revoke {
        if let (Some(endpoint), Some(tokens)) = (&entry.revocation_endpoint, &entry.tokens) {
            let http = discovery::oauth_client(Duration::from_secs(10));
            let (token, hint) = match &tokens.refresh_token {
                Some(rt) => (rt.clone(), "refresh_token"),
                None => (tokens.access_token.clone(), "access_token"),
            };
            let mut form = vec![("token", token), ("token_type_hint", hint.to_string())];
            let request = client_auth(http.post(endpoint), &mut form, &entry.client, &[]);
            if let Err(error) = request.form(&form).send().await {
                tracing::debug!(error = %error.without_url(), "MCP token revocation failed");
            }
        }
    }
    Ok(true)
}

/// One row of `rness mcp auth-status`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuthStatus {
    pub url: String,
    pub name: Option<String>,
    pub issuer: String,
    pub client: String,
    pub scope: Option<String>,
    pub expires_at: Option<u64>,
    pub expired: bool,
    pub refreshable: bool,
}

pub fn status(store: &McpAuthStore) -> Result<Vec<AuthStatus>, AuthError> {
    Ok(store
        .entries()?
        .into_iter()
        .map(|(url, e)| {
            let tokens = e.tokens.as_ref();
            AuthStatus {
                url,
                name: e.name.clone(),
                issuer: e.issuer.clone(),
                client: e.client.source.clone(),
                scope: tokens.and_then(|t| t.scope.clone()),
                expires_at: tokens.and_then(|t| t.expires_at),
                expired: tokens.is_none_or(|t| t.expires_within(0)),
                refreshable: tokens.is_some_and(|t| t.refresh_token.is_some()),
            }
        })
        .collect())
}

// -- runtime ------------------------------------------------------------------

/// Why no usable token could be produced.
#[derive(Debug, Clone)]
pub enum TokenError {
    /// Only a new sign-in helps (no tokens, refresh token rejected or
    /// missing): becomes `McpError::AuthRequired`.
    NeedsLogin(String),
    /// The refresh could not be completed right now (network, token
    /// endpoint 5xx, store busy): an ordinary, retryable failure. The
    /// stored refresh token is still good.
    Transient(String),
}

impl TokenError {
    pub fn reason(&self) -> &str {
        match self {
            Self::NeedsLogin(reason) | Self::Transient(reason) => reason,
        }
    }
}

/// Per-connection OAuth state for the HTTP transport.
pub struct McpAuth {
    key: String,
    name: String,
    store: McpAuthStore,
    http: reqwest::Client,
    /// Cached tokens; the async mutex also serializes in-process refreshes.
    current: tokio::sync::Mutex<Option<StoredTokens>>,
}

impl std::fmt::Debug for McpAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpAuth")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl McpAuth {
    pub fn new(name: &str, url: &str, config: &AuthConfig, timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            key: store_key(url),
            name: name.into(),
            store: config.store(),
            http: discovery::oauth_client(timeout),
            current: tokio::sync::Mutex::new(None),
        })
    }

    pub fn url(&self) -> &str {
        &self.key
    }

    /// The bearer token to send, refreshing it first when it is about to
    /// expire. `Ok(None)`: not logged in (send unauthenticated).
    pub async fn token(&self) -> Result<Option<String>, TokenError> {
        let mut current = self.current.lock().await;
        if current.is_none() {
            *current = self.load().and_then(|e| e.tokens);
            if current.is_some() {
                self.remember_name();
            }
        }
        let Some(tokens) = current.clone() else {
            return Ok(None);
        };
        if tokens.expires_within(REFRESH_BUFFER_SECS) && tokens.refresh_token.is_some() {
            match self
                .refresh_locked(&mut current, &tokens.access_token)
                .await
            {
                Ok(token) => return Ok(Some(token)),
                Err(error) => {
                    tracing::warn!(server = %self.name, reason = error.reason(), "MCP token refresh failed");
                    return Err(error);
                }
            }
        }
        Ok(Some(tokens.access_token))
    }

    /// After a 401 to a request that carried `rejected`: a fresh token to
    /// retry with once, or why a login is needed.
    pub async fn after_unauthorized(&self, rejected: &str) -> Result<String, TokenError> {
        let mut current = self.current.lock().await;
        if let Some(t) = current.as_ref() {
            // Another task already refreshed past the rejected token.
            if t.access_token != rejected && !t.expires_within(REFRESH_BUFFER_SECS) {
                return Ok(t.access_token.clone());
            }
        }
        self.refresh_locked(&mut current, rejected).await
    }

    fn load(&self) -> Option<ServerEntry> {
        match self.store.entry(&self.key) {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(server = %self.name, %error, "cannot read MCP credentials");
                None
            }
        }
    }

    /// Record the local name used for this URL (for `login <name>`). Off
    /// the async runtime: the store lock may be held across another
    /// process's refresh.
    fn remember_name(&self) {
        let (name, key, store) = (self.name.clone(), self.key.clone(), self.store.clone());
        tokio::task::spawn_blocking(move || {
            let _ = store.update(&key, |slot| {
                if let Some(entry) = slot {
                    if entry.name.as_deref() != Some(name.as_str()) {
                        entry.name = Some(name);
                    }
                }
            });
        });
    }

    async fn refresh_locked(
        &self,
        current: &mut Option<StoredTokens>,
        rejected: &str,
    ) -> Result<String, TokenError> {
        let lease = self
            .store
            .lock_for_refresh()
            .await
            .map_err(|e| TokenError::Transient(e.to_string()))?;
        let entry = match self.store.entry(&self.key) {
            Ok(entry) => entry,
            Err(error) => return Err(TokenError::Transient(error.to_string())),
        };
        let Some(entry) = entry else {
            *current = None;
            return Err(TokenError::NeedsLogin("not logged in".into()));
        };
        let Some(stored) = entry.tokens.clone() else {
            *current = None;
            return Err(TokenError::NeedsLogin("not logged in".into()));
        };
        // Another process rotated it meanwhile: adopt.
        if stored.access_token != rejected && !stored.expires_within(REFRESH_BUFFER_SECS) {
            let token = stored.access_token.clone();
            *current = Some(stored);
            return Ok(token);
        }
        let Some(refresh_token) = stored.refresh_token.clone() else {
            *current = None;
            return Err(TokenError::NeedsLogin(
                "the access token expired and there is no refresh token".into(),
            ));
        };
        match refresh_grant(&self.http, &entry, &refresh_token).await {
            Ok(fresh) => {
                let token = fresh.access_token.clone();
                let saved = fresh.clone();
                self.store
                    .update_locked(&lease, &self.key, |slot| {
                        if let Some(e) = slot {
                            e.tokens = Some(saved);
                        }
                    })
                    .map_err(|e| TokenError::Transient(e.to_string()))?;
                *current = Some(fresh);
                tracing::debug!(server = %self.name, "MCP OAuth token refreshed");
                Ok(token)
            }
            Err(AuthError::InvalidGrant(detail)) => {
                // A client outside the lease may have rotated it.
                if let Some(t) = self.load().and_then(|e| e.tokens) {
                    if t.refresh_token.as_deref() != Some(refresh_token.as_str())
                        && !t.expires_within(REFRESH_BUFFER_SECS)
                    {
                        let token = t.access_token.clone();
                        *current = Some(t);
                        return Ok(token);
                    }
                }
                // Spent for good: drop the tokens (keeping the client) so
                // later requests stop retrying it and status shows it.
                let spent = refresh_token.clone();
                let _ = self.store.update_locked(&lease, &self.key, |slot| {
                    if let Some(e) = slot {
                        if e.tokens.as_ref().and_then(|t| t.refresh_token.as_deref())
                            == Some(spent.as_str())
                        {
                            e.tokens = None;
                        }
                    }
                });
                *current = None;
                Err(TokenError::NeedsLogin(format!(
                    "the refresh token was rejected: {detail}"
                )))
            }
            Err(other) => Err(TokenError::Transient(format!(
                "token refresh failed: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_encoding_and_hint() {
        assert_eq!(url_form_encode("a b:c/é"), "a+b%3Ac%2F%C3%A9");
        let hint = login_hint("linear", "https://mcp.linear.app/mcp");
        assert!(
            hint.contains("/mcp login linear")
                && hint.contains("rness mcp login https://mcp.linear.app/mcp")
        );
    }

    #[test]
    fn canonical_url_policy() {
        assert!(canonical_url("https://mcp.linear.app/mcp").is_ok());
        assert!(canonical_url("http://127.0.0.1:9/mcp").is_ok());
        assert!(canonical_url("http://example.com/mcp").is_err());
        assert!(canonical_url("https://u:p@example.com/mcp").is_err());
    }
}
