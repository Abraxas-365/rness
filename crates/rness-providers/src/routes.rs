//! Provider routes: name → how to build a [`Provider`].
//!
//! A route is plain data (kind + endpoint + credential key), so a new
//! OpenAI-compatible gateway is configuration, not code. The composition
//! root supplies explicitly configured routes; none are registered here.

use std::collections::HashMap;
use std::sync::Arc;

use rness_engine::turn::provider::Provider;

use crate::anthropic::AnthropicProvider;
use crate::auth::flow::{is_secure_url, LoginFlow, LoginFlows};
use crate::auth::{CredentialSource, CredentialStore, OAuthSource};
use crate::openai::OpenAiProvider;
use crate::responses::ResponsesProvider;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Anthropic,
    OpenAiCompatible,
    /// `POST {base_url}/responses`.
    OpenAiResponses,
    /// ChatGPT-backend Responses API (subscription OAuth, no API key).
    ChatGptResponses,
    /// GitHub Copilot (device-flow OAuth): Messages, Responses or Chat
    /// Completions per model, chosen from Copilot's model list.
    GitHubCopilot,
}

impl Kind {
    /// The `protocol` of a provider declaration.
    pub fn parse(protocol: &str) -> Option<Self> {
        Some(match protocol {
            "openai-chat" => Self::OpenAiCompatible,
            "openai-responses" => Self::OpenAiResponses,
            "anthropic" => Self::Anthropic,
            "chatgpt-responses" => Self::ChatGptResponses,
            "github-copilot" => Self::GitHubCopilot,
            _ => return None,
        })
    }

    /// The built-in sign-in this transport is made for. Its requests carry
    /// that service's own headers, so no other sign-in fits.
    fn builtin_flow(self) -> Option<&'static str> {
        match self {
            Self::Anthropic => Some("anthropic"),
            Self::ChatGptResponses => Some(crate::auth::openai::STORE_KEY),
            Self::GitHubCopilot => Some(crate::auth::github_copilot::STORE_KEY),
            Self::OpenAiCompatible | Self::OpenAiResponses => None,
        }
    }
}

/// Check the OAuth strategy of a route and find the sign-in that owns the
/// store entry `credential`. Transports tied to one service accept any
/// entry name (it only selects tokens); the generic ones send a declared
/// sign-in's token, and only over a protected connection.
pub fn oauth_flow(
    route: &Route,
    flows: &LoginFlows,
    credential: &str,
) -> Result<Arc<dyn LoginFlow>, String> {
    let id = credential.split('/').next().unwrap_or(credential);
    if let Some(builtin) = route.kind.builtin_flow() {
        if flows.declared(id).is_some() {
            return Err(format!(
                "oauth sign-in '{id}' works with protocols openai-chat and openai-responses only"
            ));
        }
        return flows.get(builtin).ok_or("unknown sign-in".into());
    }
    let flow = flows.declared(id).ok_or_else(|| {
        format!(
            "no oauth sign-in '{id}': declare it with auth = {{ oauth = {{ id = \"{id}\", … }} }}"
        )
    })?;
    if !route.base_url.as_deref().is_some_and(is_secure_url) {
        return Err("base_url must be https (or http on this machine) to send OAuth tokens".into());
    }
    Ok(flow)
}

/// Cache TTL preference for Anthropic prompt caching.
/// `Auto` resolves at first use: OAuth → 1h (free on subscription), API key → 5m.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheTtl {
    /// Resolve automatically based on auth type.
    Auto,
    /// 5-minute TTL (default cache_control ephemeral, no extra cost).
    FiveMinutes,
    /// 1-hour TTL (extended-cache-ttl beta; costs 2× base input for writes).
    OneHour,
}

/// Request-body compression for Anthropic routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestCompression {
    /// gzip large bodies sent to `https://api.anthropic.com` when no HTTPS
    /// proxy is configured; plain JSON everywhere else.
    #[default]
    Auto,
    /// gzip large bodies to any endpoint (gateways known to decode gzip).
    Gzip,
    /// Never compress.
    Off,
}

impl RequestCompression {
    /// Parse the `rness.providers.set_request_compression` value.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "gzip" => Some(Self::Gzip),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Route {
    pub kind: Kind,
    /// Endpoint override; `None` uses the kind's default. For
    /// OpenAI-compatible routes this includes the version prefix (`…/v1`).
    pub base_url: Option<String>,
    /// Credential key: names the store record and (uppercased) the
    /// `<KEY>_API_KEY` env var. `None` = unauthenticated (local servers).
    pub credential: Option<String>,
    pub headers: crate::headers::ProviderHeaders,
    pub stream_idle_timeout: Option<std::time::Duration>,
    /// Enable prompt caching for this route (Anthropic only currently).
    pub prompt_caching: bool,
    /// Cache TTL preference (Anthropic only). Ignored when `prompt_caching` is false.
    pub cache_ttl: CacheTtl,
    /// Request-body compression (Anthropic only; other kinds send plain JSON).
    pub request_compression: RequestCompression,
}

#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    #[error("unknown provider '{0}' (known: {1})")]
    Unknown(String, String),
    #[error(
        "bad route spec '{0}': expected <name>=<url>[,<credential>|,none] \
         (e.g. openrouter=https://openrouter.ai/api/v1)"
    )]
    BadSpec(String),
    #[error(
        "no model selected: pass -m <provider>/<model> \
         (e.g. -m anthropic/claude-sonnet-4-5). Known providers: {0}"
    )]
    NoSelection(String),
    #[error(
        "'{0}' names a provider but no model: pass -m {0}/<model> \
         (e.g. -m anthropic/claude-sonnet-4-5)"
    )]
    NoModel(String),
    #[error(
        "no credentials for '{route}': set {env} or run `rness auth set-key --provider {credential}`"
    )]
    NoCredentials {
        route: String,
        env: String,
        credential: String,
    },
    #[error("credential store: {0}")]
    Store(#[from] crate::auth::TokensError),
    #[error("provider HTTP client: {0}")]
    Http(#[from] reqwest::Error),
    #[error("{0}")]
    Provider(String),
}

/// Parse a `--route` spec into a named OpenAI-compatible route:
/// `<name>=<url>[,<credential>|,none]`. New gateways are overwhelmingly
/// OpenAI-compatible, so that is the only kind a spec can declare
/// (anthropic-wire or responses-wire gateways would be new kinds — code,
/// not configuration). Omitted credential defaults to the route name
/// (`<NAME>_API_KEY` env or the store); `none` = unauthenticated
/// (local servers). Inserting over an existing name replaces it.
pub fn validate_base_url(value: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(value).map_err(|_| "invalid provider URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "provider URL must be HTTP(S), with a host and without credentials, query or fragment"
                .into(),
        );
    }
    Ok(())
}

/// Explicit API-key authentication, independent of the route's store lookup.
pub fn build_with_api_key(
    route: &Route,
    model: &str,
    key: String,
) -> Result<Arc<dyn Provider>, String> {
    if let Some(url) = &route.base_url {
        validate_base_url(url)?;
    }
    match route.kind {
        Kind::OpenAiCompatible => {
            let mut provider = OpenAiProvider::new(key, model);
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.trim_end_matches('/'));
            }
            Ok(Arc::new(
                provider
                    .with_headers(route.headers.clone())
                    .map_err(|e| e.to_string())?
                    .with_stream_idle_timeout(route.stream_idle_timeout),
            ))
        }
        Kind::Anthropic => {
            let mut provider = AnthropicProvider::new(key, model);
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.trim_end_matches('/'));
            }
            if route.prompt_caching {
                provider = provider.with_prompt_caching(route.cache_ttl);
            }
            provider = provider.with_request_compression(route.request_compression);
            Ok(Arc::new(
                provider
                    .with_headers(route.headers.clone())
                    .map_err(|e| e.to_string())?
                    .with_stream_idle_timeout(route.stream_idle_timeout),
            ))
        }
        Kind::OpenAiResponses => {
            let provider = ResponsesProvider::with_api_key(key, responses_url(route)?, model);
            Ok(Arc::new(finish_responses(route, provider)?))
        }
        Kind::ChatGptResponses => {
            Err("ChatGPT subscription transport requires OAuth, not an API key".into())
        }
        Kind::GitHubCopilot => Err(
            "GitHub Copilot requires `rness auth login --provider github-copilot`, not an API key"
                .into(),
        ),
    }
}

pub fn build_with_oauth(
    route: &Route,
    model: &str,
    store: CredentialStore,
    credential: String,
    flows: &LoginFlows,
) -> Result<Arc<dyn Provider>, String> {
    if credential.is_empty() {
        return Err("OAuth credential name must not be empty".into());
    }
    let flow = oauth_flow(route, flows, &credential)?;
    if let Some(url) = &route.base_url {
        validate_base_url(url)?;
    }
    match route.kind {
        Kind::Anthropic => {
            let source = CredentialSource::new(store).oauth_only(credential);
            let mut provider = AnthropicProvider::with_credentials(source, model);
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.trim_end_matches('/'));
            }
            if route.prompt_caching {
                provider = provider.with_prompt_caching(route.cache_ttl);
            }
            provider = provider.with_request_compression(route.request_compression);
            Ok(Arc::new(
                provider
                    .with_headers(route.headers.clone())
                    .map_err(|e| e.to_string())?
                    .with_stream_idle_timeout(route.stream_idle_timeout),
            ))
        }
        Kind::ChatGptResponses => {
            let source = OAuthSource::new(store, flow).with_key(credential);
            let mut provider = ResponsesProvider::chatgpt_with(source, model);
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.trim_end_matches('/'));
            }
            Ok(Arc::new(finish_responses(route, provider)?))
        }
        Kind::GitHubCopilot => Ok(Arc::new(copilot_provider(route, model, store, credential)?)),
        Kind::OpenAiResponses => {
            let source = OAuthSource::new(store, flow).with_key(credential);
            let provider = ResponsesProvider::with_oauth(source, responses_url(route)?, model);
            Ok(Arc::new(finish_responses(route, provider)?))
        }
        Kind::OpenAiCompatible => {
            let source = OAuthSource::new(store, flow).with_key(credential);
            let mut provider = OpenAiProvider::with_oauth(source, model);
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.trim_end_matches('/'));
            }
            Ok(Arc::new(
                provider
                    .with_headers(route.headers.clone())
                    .map_err(|e| e.to_string())?
                    .with_stream_idle_timeout(route.stream_idle_timeout),
            ))
        }
    }
}

fn responses_url(route: &Route) -> Result<&str, String> {
    let url = route.base_url.as_deref();
    Ok(url
        .ok_or("openai-responses needs a base_url")?
        .trim_end_matches('/'))
}

fn finish_responses(
    route: &Route,
    provider: ResponsesProvider,
) -> Result<ResponsesProvider, String> {
    Ok(provider
        .with_headers(route.headers.clone())
        .map_err(|e| e.to_string())?
        .with_stream_idle_timeout(route.stream_idle_timeout))
}

fn copilot_provider(
    route: &Route,
    model: &str,
    store: CredentialStore,
    credential: String,
) -> Result<crate::copilot::CopilotProvider, String> {
    let mut provider =
        crate::copilot::CopilotProvider::new(store, model).with_credential(credential);
    if let Some(url) = &route.base_url {
        provider = provider.with_base_url(url.trim_end_matches('/'));
    }
    Ok(provider
        .with_headers(route.headers.clone())
        .map_err(|e| e.to_string())?
        .with_stream_idle_timeout(route.stream_idle_timeout))
}

pub fn parse_route_spec(spec: &str) -> Result<(String, Route), RouteError> {
    let bad = || RouteError::BadSpec(spec.to_string());
    let (name, rest) = spec.split_once('=').ok_or_else(bad)?;
    let name = name.trim();
    let (url, credential) = match rest.split_once(',') {
        Some((url, cred)) => {
            let cred = cred.trim();
            let credential = match cred {
                "none" => None,
                "" => return Err(bad()),
                c => Some(c.to_string()),
            };
            (url.trim(), credential)
        }
        None => (rest.trim(), Some(name.to_string())),
    };
    if name.is_empty() || name.contains('/') || validate_base_url(url).is_err() {
        return Err(bad());
    }
    Ok((
        name.to_string(),
        Route {
            kind: Kind::OpenAiCompatible,
            base_url: Some(url.to_string()),
            credential,
            headers: Default::default(),
            stream_idle_timeout: crate::sse::DEFAULT_IDLE_TIMEOUT,
            prompt_caching: false,
            cache_ttl: CacheTtl::Auto,
            request_compression: RequestCompression::Auto,
        },
    ))
}

/// An explicit (provider route, model) pair — the only way a model is
/// ever selected. No detection, no name-sniffing, no per-route default
/// model: the full pair is always stated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub route: String,
    pub model: String,
}

fn known(routes: &HashMap<String, Route>) -> String {
    let mut names: Vec<_> = routes.keys().cloned().collect();
    names.sort();
    names.join(", ")
}

impl Selection {
    /// Resolve a `provider/model` slug against the route table. Both parts
    /// are required: rness has no default provider and no default model.
    pub fn parse(
        routes: &HashMap<String, Route>,
        slug: Option<&str>,
    ) -> Result<Selection, RouteError> {
        let Some(slug) = slug.filter(|s| !s.is_empty()) else {
            return Err(RouteError::NoSelection(known(routes)));
        };
        let (name, model) = match slug.split_once('/') {
            Some((route, model)) if !model.is_empty() => (route, model),
            Some((route, _)) => (route, ""),
            None => (slug, ""),
        };
        if !routes.contains_key(name) {
            return Err(RouteError::Unknown(name.to_string(), known(routes)));
        }
        if model.is_empty() {
            return Err(RouteError::NoModel(name.to_string()));
        }
        Ok(Selection {
            route: name.to_string(),
            model: model.to_string(),
        })
    }
}

/// Resolve an API key for `credential`: env var (`<CREDENTIAL>_API_KEY`,
/// uppercased, `-` → `_`) > stored key.
fn api_key_for(store: &CredentialStore, credential: &str) -> Result<Option<String>, RouteError> {
    let env = env_var_for(credential);
    if let Ok(key) = std::env::var(&env) {
        if !key.is_empty() {
            return Ok(Some(key));
        }
    }
    Ok(store.api_key(credential)?)
}

pub fn env_var_for(credential: &str) -> String {
    format!("{}_API_KEY", credential.to_uppercase().replace('-', "_"))
}

/// Build a live provider for an explicit `selection`, resolving
/// credentials against `store`.
pub fn build(
    routes: &HashMap<String, Route>,
    selection: &Selection,
    store: CredentialStore,
) -> Result<Arc<dyn Provider>, RouteError> {
    let name = selection.route.as_str();
    let route = routes
        .get(name)
        .ok_or_else(|| RouteError::Unknown(name.to_string(), known(routes)))?;
    let model = selection.model.clone();

    match route.kind {
        Kind::Anthropic => {
            // Full credential stack: env > stored key > OAuth with refresh,
            // resolved per request inside the provider.
            let mut provider =
                AnthropicProvider::with_credentials(CredentialSource::new(store), model);
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.clone());
            }
            if route.prompt_caching {
                provider = provider.with_prompt_caching(route.cache_ttl);
            }
            provider = provider.with_request_compression(route.request_compression);
            Ok(Arc::new(
                provider
                    .with_headers(route.headers.clone())?
                    .with_stream_idle_timeout(route.stream_idle_timeout),
            ))
        }
        Kind::ChatGptResponses => {
            // Subscription OAuth only — tokens resolve per request with
            // refresh; no API key path.
            let mut provider = ResponsesProvider::chatgpt(store, model);
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.clone());
            }
            Ok(Arc::new(
                provider
                    .with_headers(route.headers.clone())?
                    .with_stream_idle_timeout(route.stream_idle_timeout),
            ))
        }
        Kind::GitHubCopilot => Ok(Arc::new(
            copilot_provider(
                route,
                &model,
                store,
                crate::auth::github_copilot::STORE_KEY.into(),
            )
            .map_err(RouteError::Provider)?,
        )),
        Kind::OpenAiResponses => {
            let credential = route.credential.as_deref().unwrap_or(name);
            let key =
                api_key_for(&store, credential)?.ok_or_else(|| RouteError::NoCredentials {
                    route: name.to_string(),
                    env: env_var_for(credential),
                    credential: credential.to_string(),
                })?;
            build_with_api_key(route, &model, key).map_err(RouteError::Provider)
        }
        Kind::OpenAiCompatible => {
            let key = match &route.credential {
                Some(credential) => {
                    api_key_for(&store, credential)?.ok_or_else(|| RouteError::NoCredentials {
                        route: name.to_string(),
                        env: env_var_for(credential),
                        credential: credential.clone(),
                    })?
                }
                None => "unauthenticated".to_string(),
            };
            let mut provider = OpenAiProvider::new(key, model);
            if route.credential.is_none() {
                provider = provider.without_auth();
            }
            if let Some(url) = &route.base_url {
                provider = provider.with_base_url(url.trim_end_matches('/'));
            }
            Ok(Arc::new(
                provider
                    .with_headers(route.headers.clone())?
                    .with_stream_idle_timeout(route.stream_idle_timeout),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_validation_rejects_ambiguous_and_credential_urls() {
        for url in [
            "httpgarbage",
            "ftp://host/v1",
            "https://user:secret@host/v1",
            "https://host/v1?key=secret",
            "https://host/v1#frag",
        ] {
            assert!(validate_base_url(url).is_err());
        }
        for url in [
            "http://localhost:11434/v1",
            "https://api.example/v1",
            "http://[::1]:8000/v1",
        ] {
            assert!(validate_base_url(url).is_ok());
        }
    }

    #[test]
    fn route_spec_url_only_defaults_credential_to_name() {
        let (name, route) = parse_route_spec("openrouter=https://openrouter.ai/api/v1").unwrap();
        assert_eq!(name, "openrouter");
        assert_eq!(route.kind, Kind::OpenAiCompatible);
        assert_eq!(
            route.base_url.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(route.credential.as_deref(), Some("openrouter"));
    }

    #[test]
    fn route_spec_explicit_credential_and_none() {
        let (_, route) = parse_route_spec("gw=https://gw.example/v1,shared-key").unwrap();
        assert_eq!(route.credential.as_deref(), Some("shared-key"));
        let (_, route) = parse_route_spec("lan=http://192.168.1.50:8000/v1,none").unwrap();
        assert_eq!(route.credential, None);
    }

    #[test]
    fn route_spec_rejects_malformed() {
        for bad in [
            "nourl",                    // no '='
            "=https://x.example/v1",    // empty name
            "a/b=https://x.example/v1", // '/' collides with -m parsing
            "gw=ftp://x.example",       // not http(s)
            "gw=https://x.example/v1,", // trailing comma, empty credential
        ] {
            assert!(parse_route_spec(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn selection_keeps_slashes_in_model_names() {
        // OpenRouter-style model ids contain '/': the FIRST segment is
        // the route, the rest is the model verbatim.
        let mut table = HashMap::new();
        table.insert(
            "openrouter".into(),
            parse_route_spec("openrouter=https://openrouter.ai/api/v1")
                .unwrap()
                .1,
        );
        let sel = Selection::parse(&table, Some("openrouter/anthropic/claude-sonnet-5")).unwrap();
        assert_eq!(sel.route, "openrouter");
        assert_eq!(sel.model, "anthropic/claude-sonnet-5");
    }
}
