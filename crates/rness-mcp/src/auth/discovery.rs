//! Discovery of a protected MCP server's authorization server:
//! RFC 9728 protected-resource metadata (PRM), then RFC 8414 / OpenID
//! Connect authorization-server metadata, with the MCP spec's validation.

use reqwest::Url;
use serde_json::Value;

use super::challenge::BearerChallenge;
use super::AuthError;

/// Metadata responses larger than this are refused.
const MAX_METADATA_BYTES: usize = 1 << 20;

/// Everything the login and refresh flows need about one server.
#[derive(Debug, Clone)]
pub struct Discovered {
    /// RFC 8707 resource indicator (the PRM `resource`).
    pub resource: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub revocation_endpoint: Option<String>,
    pub token_auth_methods: Vec<String>,
    /// RFC 9207: the AS sends `iss` on the redirect.
    pub iss_in_response: bool,
    /// Scope to request (challenge, else PRM `scopes_supported`, plus
    /// `offline_access` when the AS offers it).
    pub scope: Option<String>,
}

pub(crate) fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

/// HTTPS, or plain HTTP to loopback when the MCP server itself is on
/// loopback (local development and tests).
fn endpoint_allowed(url: &Url, loopback_ok: bool) -> bool {
    url.scheme() == "https" || (loopback_ok && url.scheme() == "http" && is_loopback(url))
}

/// A client for metadata, registration and token requests: no redirects,
/// no ambient proxy, bounded time. Never carries the server's headers or
/// tokens.
pub(crate) fn oauth_client(timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout)
        .timeout(timeout)
        .user_agent(concat!("rness/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("static reqwest config")
}

/// Read a body with a size cap.
pub(crate) async fn capped_text(response: reqwest::Response) -> Result<String, AuthError> {
    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| AuthError::Http(e.without_url().to_string()))?;
        if buf.len() + chunk.len() > MAX_METADATA_BYTES {
            return Err(AuthError::Http("response exceeds 1 MiB".into()));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// GET a JSON document. `Ok(None)` for 4xx (try the next candidate).
async fn get_json(client: &reqwest::Client, url: &Url) -> Result<Option<Value>, AuthError> {
    let response = client
        .get(url.clone())
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| AuthError::Http(format!("GET {url}: {}", e.without_url())))?;
    let status = response.status();
    if status.is_client_error() {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(AuthError::Discovery(format!("GET {url}: HTTP {status}")));
    }
    let text = capped_text(response).await?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| AuthError::Discovery(format!("{url}: invalid JSON ({e})")))
}

fn with_path(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    url
}

fn trimmed_path(url: &Url) -> &str {
    url.path().trim_end_matches('/')
}

/// RFC 9728 well-known locations for a resource URL: path-inserted, then
/// root.
pub(crate) fn prm_candidates(server: &Url) -> Vec<Url> {
    let path = trimmed_path(server);
    let mut out = Vec::new();
    if !path.is_empty() {
        out.push(with_path(
            server,
            &format!("/.well-known/oauth-protected-resource{path}"),
        ));
    }
    out.push(with_path(server, "/.well-known/oauth-protected-resource"));
    out
}

/// Spec order for AS metadata, by issuer shape.
pub(crate) fn as_metadata_candidates(issuer: &Url) -> Vec<Url> {
    let path = trimmed_path(issuer);
    if path.is_empty() {
        vec![
            with_path(issuer, "/.well-known/oauth-authorization-server"),
            with_path(issuer, "/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            with_path(
                issuer,
                &format!("/.well-known/oauth-authorization-server{path}"),
            ),
            with_path(issuer, &format!("/.well-known/openid-configuration{path}")),
            with_path(issuer, &format!("{path}/.well-known/openid-configuration")),
        ]
    }
}

/// Does the PRM `resource` cover this server URL? Same origin, and its
/// path equals the server path or is a segment prefix of it.
pub(crate) fn resource_covers(resource: &Url, server: &Url) -> bool {
    if resource.scheme() != server.scheme()
        || resource.host_str().map(str::to_ascii_lowercase)
            != server.host_str().map(str::to_ascii_lowercase)
        || resource.port_or_known_default() != server.port_or_known_default()
    {
        return false;
    }
    let (r, s) = (trimmed_path(resource), trimmed_path(server));
    r.is_empty() || s == r || s.starts_with(&format!("{r}/"))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Ask the server, unauthenticated, for its challenge: an `initialize`
/// POST that a protected server answers with 401 + `WWW-Authenticate`.
pub async fn probe(
    client: &reqwest::Client,
    server: &Url,
) -> Result<Option<BearerChallenge>, AuthError> {
    let body = serde_json::json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": crate::initialize_params(),
    });
    let response = client
        .post(server.clone())
        .header("Accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
        .map_err(|e| AuthError::Http(format!("POST {server}: {}", e.without_url())))?;
    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(None);
    }
    let values: Vec<String> = response
        .headers()
        .get_all("www-authenticate")
        .iter()
        .filter_map(|v| v.to_str().ok().map(String::from))
        .collect();
    Ok(Some(
        super::challenge::bearer(values.iter().map(String::as_str)).unwrap_or_default(),
    ))
}

/// Resolve and validate PRM + AS metadata for `server`.
pub async fn discover(
    client: &reqwest::Client,
    server: &Url,
    challenge: Option<&BearerChallenge>,
) -> Result<Discovered, AuthError> {
    let loopback_ok = is_loopback(server);

    // 1. Protected-resource metadata.
    let mut candidates = Vec::new();
    if let Some(url) = challenge.and_then(|c| c.resource_metadata.as_deref()) {
        let url = Url::parse(url)
            .map_err(|_| AuthError::Discovery(format!("bad resource_metadata URL {url:?}")))?;
        if !endpoint_allowed(&url, loopback_ok) {
            return Err(AuthError::Discovery(format!(
                "resource_metadata {url} is not HTTPS"
            )));
        }
        candidates.push(url);
    } else {
        candidates = prm_candidates(server);
    }
    let mut prm = None;
    for url in &candidates {
        if let Some(doc) = get_json(client, url).await? {
            prm = Some(doc);
            break;
        }
    }
    let prm = prm.ok_or_else(|| {
        AuthError::Discovery(format!(
            "{server} publishes no OAuth protected-resource metadata; it does not support MCP OAuth \
             (use a token in `headers` instead)"
        ))
    })?;
    let resource = prm["resource"].as_str().ok_or_else(|| {
        AuthError::Discovery("protected-resource metadata has no `resource`".into())
    })?;
    let resource_url = Url::parse(resource)
        .map_err(|_| AuthError::Discovery(format!("bad PRM resource {resource:?}")))?;
    if !resource_covers(&resource_url, server) {
        return Err(AuthError::Discovery(format!(
            "protected-resource metadata is for {resource}, not {server}; refusing (RFC 9728 §3.3)"
        )));
    }
    let issuer = strings(&prm["authorization_servers"])
        .into_iter()
        .next()
        .ok_or_else(|| AuthError::Discovery("PRM lists no authorization_servers".into()))?;
    let issuer_url =
        Url::parse(&issuer).map_err(|_| AuthError::Discovery(format!("bad issuer {issuer:?}")))?;
    if !endpoint_allowed(&issuer_url, loopback_ok) {
        return Err(AuthError::Discovery(format!(
            "issuer {issuer} is not HTTPS"
        )));
    }

    // 2. Authorization-server metadata.
    let mut meta = None;
    for url in as_metadata_candidates(&issuer_url) {
        if let Some(doc) = get_json(client, &url).await? {
            meta = Some(doc);
            break;
        }
    }
    let meta = meta.ok_or_else(|| {
        AuthError::Discovery(format!(
            "no authorization-server metadata found for {issuer}"
        ))
    })?;
    if meta["issuer"].as_str().map(|s| s.trim_end_matches('/'))
        != Some(issuer.trim_end_matches('/'))
    {
        return Err(AuthError::Discovery(format!(
            "authorization-server metadata issuer {} does not match {issuer}; refusing",
            meta["issuer"]
        )));
    }
    if !strings(&meta["code_challenge_methods_supported"])
        .iter()
        .any(|m| m == "S256")
    {
        return Err(AuthError::Discovery(format!(
            "{issuer} does not advertise PKCE S256; refusing (MCP authorization requires it)"
        )));
    }
    let endpoint = |key: &str, required: bool| -> Result<Option<String>, AuthError> {
        match meta[key].as_str() {
            Some(s) => {
                let url =
                    Url::parse(s).map_err(|_| AuthError::Discovery(format!("bad {key} {s:?}")))?;
                if !endpoint_allowed(&url, loopback_ok) {
                    return Err(AuthError::Discovery(format!("{key} {s} is not HTTPS")));
                }
                Ok(Some(s.to_string()))
            }
            None if required => Err(AuthError::Discovery(format!(
                "authorization-server metadata has no {key}"
            ))),
            None => Ok(None),
        }
    };
    let authorization_endpoint = endpoint("authorization_endpoint", true)?.expect("required");
    let token_endpoint = endpoint("token_endpoint", true)?.expect("required");
    let registration_endpoint = endpoint("registration_endpoint", false)?;
    let revocation_endpoint = endpoint("revocation_endpoint", false)?;

    // 3. Scope selection.
    let mut scopes: Vec<String> = match challenge.and_then(|c| c.scope.as_deref()) {
        Some(s) => s.split_whitespace().map(String::from).collect(),
        None => strings(&prm["scopes_supported"]),
    };
    let as_scopes = strings(&meta["scopes_supported"]);
    if !scopes.is_empty()
        && as_scopes.iter().any(|s| s == "offline_access")
        && !scopes.iter().any(|s| s == "offline_access")
    {
        scopes.push("offline_access".into());
    }

    Ok(Discovered {
        resource: resource.to_string(),
        issuer,
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        revocation_endpoint,
        token_auth_methods: strings(&meta["token_endpoint_auth_methods_supported"]),
        iss_in_response: meta["authorization_response_iss_parameter_supported"] == true,
        scope: (!scopes.is_empty()).then(|| scopes.join(" ")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn well_known_candidates() {
        assert_eq!(
            prm_candidates(&u("https://mcp.linear.app/mcp"))
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            [
                "https://mcp.linear.app/.well-known/oauth-protected-resource/mcp",
                "https://mcp.linear.app/.well-known/oauth-protected-resource"
            ]
        );
        assert_eq!(prm_candidates(&u("https://x.example/")).len(), 1);
        assert_eq!(
            as_metadata_candidates(&u("https://auth.atlassian.com/TENANT"))
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            [
                "https://auth.atlassian.com/.well-known/oauth-authorization-server/TENANT",
                "https://auth.atlassian.com/.well-known/openid-configuration/TENANT",
                "https://auth.atlassian.com/TENANT/.well-known/openid-configuration"
            ]
        );
        assert_eq!(
            as_metadata_candidates(&u("https://mcp.linear.app"))
                .iter()
                .map(Url::as_str)
                .collect::<Vec<_>>(),
            [
                "https://mcp.linear.app/.well-known/oauth-authorization-server",
                "https://mcp.linear.app/.well-known/openid-configuration"
            ]
        );
    }

    #[test]
    fn resource_matching() {
        let server = u("https://mcp.atlassian.com/v2/mcp");
        assert!(resource_covers(
            &u("https://mcp.atlassian.com/v2/mcp"),
            &server
        ));
        assert!(resource_covers(
            &u("https://MCP.atlassian.com/v2/"),
            &server
        ));
        assert!(resource_covers(&u("https://mcp.atlassian.com"), &server));
        assert!(!resource_covers(
            &u("https://mcp.atlassian.com/v2/mc"),
            &server
        ));
        assert!(!resource_covers(&u("https://evil.example/v2/mcp"), &server));
        assert!(!resource_covers(
            &u("http://mcp.atlassian.com/v2/mcp"),
            &server
        ));
        assert!(!resource_covers(
            &u("https://mcp.atlassian.com:8443/v2/mcp"),
            &server
        ));
    }

    #[test]
    fn endpoint_policy() {
        assert!(endpoint_allowed(&u("https://a/x"), false));
        assert!(!endpoint_allowed(&u("http://a/x"), true));
        assert!(!endpoint_allowed(&u("http://127.0.0.1/x"), false));
        assert!(endpoint_allowed(&u("http://127.0.0.1:9/x"), true));
    }
}
