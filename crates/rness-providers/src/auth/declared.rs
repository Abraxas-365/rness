//! Sign-ins described by configuration instead of code: the device
//! authorization grant (RFC 8628) and the browser redirect with PKCE
//! (RFC 7636/8252), for public clients.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use rness_oauth::callback::Loopback;
use serde::Deserialize;
use serde_json::Value;

use super::flow::{
    is_loopback, is_secure_url, poll_device, LoginEvent, LoginFlow, LoginIo, LoginOptions, Poll,
    BROWSER_WAIT,
};
use super::{is_invalid_grant, pkce, AuthError, Tokens};

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const DEFAULT_REDIRECT: &str = "http://127.0.0.1/callback";
/// Authorization parameters the flow sets itself.
const RESERVED_PARAMS: &[&str] = &[
    "response_type",
    "client_id",
    "redirect_uri",
    "scope",
    "state",
    "code_challenge",
    "code_challenge_method",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlowKind {
    Device,
    Pkce,
}

/// An OAuth sign-in as written in `auth = { oauth = { … } }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthDeclaration {
    /// Credential-store entry and sign-in name.
    #[serde(default)]
    pub id: String,
    /// Service name shown to the person; the id when empty.
    #[serde(default)]
    pub label: String,
    pub flow: FlowKind,
    pub client_id: String,
    #[serde(default)]
    pub scope: String,
    pub token_url: String,
    /// `device` only.
    #[serde(default)]
    pub device_url: Option<String>,
    /// `pkce` only.
    #[serde(default)]
    pub authorize_url: Option<String>,
    /// `pkce` only: extra query parameters of the authorization URL.
    #[serde(default)]
    pub authorize_params: BTreeMap<String, String>,
    /// `pkce` only: the registered loopback redirect. Without a port, a
    /// free one is used.
    #[serde(default)]
    pub redirect_uri: Option<String>,
}

impl OAuthDeclaration {
    pub fn validate(&self) -> Result<(), String> {
        let id_ok = !self.id.is_empty()
            && self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !id_ok {
            return Err("oauth.id must use only letters, digits, '-', '_' and '.'".into());
        }
        if self.label.chars().any(char::is_control) {
            return Err("oauth.label must be a single line".into());
        }
        if self.client_id.trim().is_empty() {
            return Err("oauth.client_id must not be empty".into());
        }
        let url = |field: &str, value: Option<&str>| match value {
            None => Err(format!("oauth.{field} is required for this flow")),
            Some(value) if !is_secure_url(value) => Err(format!(
                "oauth.{field} must be an https URL (or http on this machine)"
            )),
            Some(_) => Ok(()),
        };
        url("token_url", Some(&self.token_url))?;
        match self.flow {
            FlowKind::Device => {
                url("device_url", self.device_url.as_deref())?;
                if self.authorize_url.is_some()
                    || self.redirect_uri.is_some()
                    || !self.authorize_params.is_empty()
                {
                    return Err("oauth.authorize_url, authorize_params and redirect_uri \
                                apply only to flow = \"pkce\""
                        .into());
                }
            }
            FlowKind::Pkce => {
                url("authorize_url", self.authorize_url.as_deref())?;
                if self.device_url.is_some() {
                    return Err("oauth.device_url applies only to flow = \"device\"".into());
                }
                if let Some(name) = RESERVED_PARAMS
                    .iter()
                    .find(|name| self.authorize_params.contains_key(**name))
                {
                    return Err(format!("oauth.authorize_params cannot set {name}"));
                }
                self.redirect()?;
            }
        }
        Ok(())
    }

    fn redirect(&self) -> Result<reqwest::Url, String> {
        let uri = self.redirect_uri.as_deref().unwrap_or(DEFAULT_REDIRECT);
        // URL parsing drops a scheme's default port, so `:80` would be
        // taken for "any free port".
        if uri.split('/').nth(2).is_some_and(|a| a.ends_with(":80")) {
            return Err("oauth.redirect_uri cannot use port 80".into());
        }
        reqwest::Url::parse(uri)
            .ok()
            .filter(|url| {
                url.scheme() == "http"
                    && is_loopback(url)
                    && url.host_str() != Some("[::1]")
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
            .ok_or_else(|| {
                "oauth.redirect_uri must be http://127.0.0.1[:port]/path or \
                 http://localhost[:port]/path"
                    .into()
            })
    }
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    #[serde(default)]
    interval: u64,
    #[serde(default)]
    expires_in: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

impl TokenResponse {
    fn into_tokens(self) -> Tokens {
        Tokens {
            access_token: self.access_token,
            refresh_token: self.refresh_token.unwrap_or_default(),
            expires_at: self.expires_in.filter(|secs| *secs > 0).map(|secs| {
                (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(secs)).to_string()
            }),
            scopes: self
                .scope
                .unwrap_or_default()
                .split_whitespace()
                .map(String::from)
                .collect(),
            ..Default::default()
        }
    }
}

/// What an OAuth endpoint answered. Bodies can hold secrets, so errors
/// carry only the standard `error` and `error_description` fields.
struct Answer {
    status: reqwest::StatusCode,
    body: Value,
}

impl Answer {
    fn error(&self) -> Option<&str> {
        self.body["error"].as_str()
    }
    fn failure(&self, what: &str) -> AuthError {
        let detail = [self.error(), self.body["error_description"].as_str()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(": ");
        let message = format!("{what} (http {}) {detail}", self.status.as_u16());
        let message = message.trim_end().to_string();
        if is_invalid_grant(self.status, &self.body.to_string()) {
            AuthError::InvalidGrant(message)
        } else {
            AuthError::OAuth(message)
        }
    }
    fn tokens(self) -> Result<Tokens, AuthError> {
        serde_json::from_value::<TokenResponse>(self.body)
            .ok()
            .filter(|t| !t.access_token.is_empty())
            .map(TokenResponse::into_tokens)
            .ok_or_else(|| AuthError::OAuth("the token response has no access token".into()))
    }
}

pub struct DeclaredFlow {
    spec: OAuthDeclaration,
    http: reqwest::Client,
}

impl DeclaredFlow {
    pub(crate) fn new(spec: OAuthDeclaration) -> Self {
        Self {
            spec,
            http: crate::oauth_http_client(crate::OAUTH_REQUEST_TIMEOUT),
        }
    }

    pub(crate) fn spec(&self) -> &OAuthDeclaration {
        &self.spec
    }

    async fn post(&self, url: &str, form: &[(&str, &str)]) -> Result<Answer, AuthError> {
        let response = self
            .http
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, crate::copilot::USER_AGENT)
            .form(form)
            .send()
            .await?;
        let status = response.status();
        let body = response.bytes().await?;
        Ok(Answer {
            status,
            body: serde_json::from_slice(&body).unwrap_or_default(),
        })
    }

    async fn device_login(&self, io: &dyn LoginIo) -> Result<Tokens, AuthError> {
        let spec = &self.spec;
        let mut form = vec![("client_id", spec.client_id.as_str())];
        if !spec.scope.is_empty() {
            form.push(("scope", &spec.scope));
        }
        let url = spec.device_url.as_deref().unwrap_or_default();
        let answer = self.post(url, &form).await?;
        if !answer.status.is_success() {
            return Err(answer.failure("device authorization refused"));
        }
        let device: DeviceCode = serde_json::from_value(answer.body)
            .map_err(|_| AuthError::OAuth("bad device authorization response".into()))?;
        let shown = device
            .verification_uri_complete
            .as_deref()
            .unwrap_or(&device.verification_uri);
        if !is_secure_url(shown) {
            return Err(AuthError::OAuth(
                "the server sent a verification address that is not https".into(),
            ));
        }
        io.notify(LoginEvent::DeviceCode {
            url: shown,
            code: &device.user_code,
        });
        // RFC 8628 §3.2: 5 seconds when the server names no interval.
        let interval = match device.interval {
            0 => 5,
            secs => secs,
        };
        poll_device(interval, device.expires_in, Duration::ZERO, || async {
            let answer = self
                .post(
                    &spec.token_url,
                    &[
                        ("grant_type", DEVICE_GRANT),
                        ("device_code", &device.device_code),
                        ("client_id", &spec.client_id),
                    ],
                )
                .await?;
            match answer.error() {
                Some("authorization_pending") => Ok(Poll::Pending),
                Some("slow_down") => Ok(Poll::SlowDown(answer.body["interval"].as_u64())),
                None if answer.status.is_success() => answer.tokens().map(Poll::Ready),
                _ => Err(answer.failure("device authorization failed")),
            }
        })
        .await
    }

    async fn browser_login(&self, io: &dyn LoginIo) -> Result<Tokens, AuthError> {
        let spec = &self.spec;
        let mut redirect = spec.redirect().map_err(AuthError::OAuth)?;
        let port = redirect.port().unwrap_or(0);
        let loopback = Loopback::bind(port, redirect.path())
            .await
            .map_err(|e| AuthError::OAuth(format!("cannot listen on localhost:{port}: {e}")))?;
        let _ = redirect.set_port(Some(loopback.port()));

        let verifier = pkce::code_verifier();
        let state = pkce::state();
        let mut url = reqwest::Url::parse(spec.authorize_url.as_deref().unwrap_or_default())
            .map_err(|_| AuthError::OAuth("invalid oauth.authorize_url".into()))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &spec.client_id)
                .append_pair("redirect_uri", redirect.as_str())
                .append_pair("state", &state)
                .append_pair("code_challenge", &pkce::code_challenge(&verifier))
                .append_pair("code_challenge_method", "S256");
            if !spec.scope.is_empty() {
                query.append_pair("scope", &spec.scope);
            }
            query.extend_pairs(&spec.authorize_params);
        }
        io.notify(LoginEvent::OpenUrl { url: url.as_str() });
        let code = loopback
            .wait(
                "Signed in! You can close this tab and return to rness.",
                &state,
                BROWSER_WAIT,
            )
            .await
            .map_err(|e| AuthError::OAuth(e.to_string()))?
            .code;
        let answer = self
            .post(
                &spec.token_url,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", redirect.as_str()),
                    ("client_id", &spec.client_id),
                    ("code_verifier", &verifier),
                ],
            )
            .await?;
        if !answer.status.is_success() {
            return Err(answer.failure("the sign-in code was refused"));
        }
        answer.tokens()
    }
}

#[async_trait]
impl LoginFlow for DeclaredFlow {
    fn id(&self) -> &str {
        &self.spec.id
    }
    fn label(&self) -> &str {
        if self.spec.label.is_empty() {
            &self.spec.id
        } else {
            &self.spec.label
        }
    }
    async fn login(&self, io: &dyn LoginIo, _: &LoginOptions) -> Result<Tokens, AuthError> {
        match self.spec.flow {
            FlowKind::Device => self.device_login(io).await,
            FlowKind::Pkce => self.browser_login(io).await,
        }
    }
    async fn refresh(&self, old: &Tokens) -> Result<Tokens, AuthError> {
        let answer = self
            .post(
                &self.spec.token_url,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &old.refresh_token),
                    ("client_id", &self.spec.client_id),
                ],
            )
            .await?;
        if !answer.status.is_success() {
            return Err(answer.failure("token refresh refused"));
        }
        answer.tokens()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::flow::LoginFlows;
    use serde_json::json;

    fn declare(value: Value) -> Result<LoginFlows, String> {
        let spec: OAuthDeclaration = serde_json::from_value(value).map_err(|e| e.to_string())?;
        let mut flows = LoginFlows::default();
        flows.declare(spec).map(|()| flows)
    }

    fn device() -> Value {
        json!({"id": "acme", "flow": "device", "client_id": "c",
               "device_url": "https://a.b/device", "token_url": "https://a.b/token"})
    }

    fn pkce() -> Value {
        json!({"id": "acme", "flow": "pkce", "client_id": "c",
               "authorize_url": "https://a.b/authorize", "token_url": "https://a.b/token"})
    }

    fn with(mut base: Value, key: &str, value: Value) -> Value {
        base[key] = value;
        base
    }

    #[test]
    fn valid_declarations_become_sign_ins() {
        let flows = declare(device()).unwrap();
        assert_eq!(flows.get("acme").unwrap().label(), "acme");
        assert!(flows.declared("anthropic").is_none());
        assert!(flows.names().ends_with(", acme"));
        for uri in ["http://localhost:1455/auth/callback", "http://127.0.0.1/cb"] {
            declare(with(pkce(), "redirect_uri", json!(uri))).unwrap();
        }
    }

    #[test]
    fn unsafe_or_ambiguous_declarations_are_refused() {
        for (value, why) in [
            (with(device(), "id", json!("a/b")), "oauth.id"),
            (with(device(), "id", json!("chatgpt")), "built-in"),
            (with(device(), "id", json!("anthropic")), "built-in"),
            (with(device(), "client_id", json!(" ")), "client_id"),
            (
                with(device(), "token_url", json!("http://a.b/t")),
                "token_url",
            ),
            (
                with(device(), "device_url", json!("http://a.b/t")),
                "device_url",
            ),
            (
                with(device(), "device_url", Value::Null),
                "device_url is required",
            ),
            (
                with(device(), "redirect_uri", json!("http://127.0.0.1/")),
                "only to flow",
            ),
            (with(device(), "client_secret", json!("s")), "unknown field"),
            (with(device(), "flow", json!("implicit")), "unknown variant"),
            (
                with(pkce(), "device_url", json!("https://a.b/d")),
                "only to flow",
            ),
            (
                with(pkce(), "authorize_url", Value::Null),
                "authorize_url is required",
            ),
            (
                with(pkce(), "authorize_params", json!({"state": "x"})),
                "cannot set state",
            ),
            (
                with(pkce(), "redirect_uri", json!("https://a.b/cb")),
                "redirect_uri",
            ),
            (
                with(pkce(), "redirect_uri", json!("http://a.b/cb")),
                "redirect_uri",
            ),
            (
                with(pkce(), "redirect_uri", json!("http://127.0.0.1:80/cb")),
                "port 80",
            ),
        ] {
            let error = declare(value.clone()).err().unwrap_or_default();
            assert!(error.contains(why), "{value}: {error:?}");
        }
    }

    #[test]
    fn one_id_is_one_sign_in() {
        let spec = |v: Value| serde_json::from_value::<OAuthDeclaration>(v).unwrap();
        let mut flows = declare(device()).unwrap();
        flows.declare(spec(device())).unwrap();
        assert_eq!(flows.iter().filter(|f| f.id() == "acme").count(), 1);
        let error = flows.declare(spec(pkce())).unwrap_err();
        assert!(error.contains("declared twice"), "{error}");
    }

    #[test]
    fn failures_never_carry_the_response_body() {
        let answer = Answer {
            status: reqwest::StatusCode::BAD_REQUEST,
            body: json!({"error": "invalid_grant", "error_description": "gone",
                         "refresh_token": "secret"}),
        };
        let error = answer.failure("refused");
        assert!(matches!(error, AuthError::InvalidGrant(_)));
        let text = error.to_string();
        assert!(
            text.contains("invalid_grant: gone") && !text.contains("secret"),
            "{text}"
        );
    }
}
