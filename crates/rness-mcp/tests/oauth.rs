//! End-to-end MCP OAuth against a fake authorization server + protected
//! MCP server (one axum app on loopback): discovery, DCR, PKCE login via the
//! loopback redirect and via a pasted URL, bearer on requests, refresh +
//! single retry after 401, invalid_grant → AuthRequired, cross-instance
//! refresh lock, explicit Authorization disabling OAuth, PRM validation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::{Form, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine;
use rness_mcp::auth::{self, AuthConfig, AuthMode, LoginIo, LoginOptions, McpAuthStore};
use rness_mcp::{http::HttpServer, McpConnection, McpError};
use serde_json::{json, Value};
use sha2::Digest;

#[derive(Default)]
struct Fake {
    base: String,
    /// PRM `resource` override (mismatch test).
    resource: Option<String>,
    clients: Vec<(String, String)>, // (client_id, redirect_uri)
    codes: HashMap<String, (String, String, String)>, // code -> (challenge, client_id, resource)
    /// Valid access tokens.
    access: Vec<String>,
    /// Valid refresh tokens.
    refresh: Vec<String>,
    refresh_calls: usize,
    seq: usize,
    /// Authorization headers seen by the MCP endpoint.
    seen_auth: Vec<Option<String>>,
    revoke_refresh: bool,
    /// Token endpoint answers 503 (outage) to refreshes.
    token_down: bool,
    lifetime: u64,
}

type Shared = Arc<Mutex<Fake>>;

async fn prm(State(s): State<Shared>) -> Json<Value> {
    let s = s.lock().unwrap();
    Json(json!({
        "resource": s.resource.clone().unwrap_or(format!("{}/mcp", s.base)),
        "authorization_servers": [s.base],
        "scopes_supported": ["mcp:read", "mcp:write"],
    }))
}

async fn as_meta(State(s): State<Shared>) -> Json<Value> {
    let b = s.lock().unwrap().base.clone();
    Json(json!({
        "issuer": b,
        "authorization_endpoint": format!("{b}/authorize"),
        "token_endpoint": format!("{b}/token"),
        "registration_endpoint": format!("{b}/register"),
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ["mcp:read", "mcp:write", "offline_access"],
        "authorization_response_iss_parameter_supported": true,
    }))
}

async fn register(State(s): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut s = s.lock().unwrap();
    assert_eq!(body["token_endpoint_auth_method"], "none");
    s.seq += 1;
    let id = format!("client-{}", s.seq);
    let redirect = body["redirect_uris"][0].as_str().unwrap().to_string();
    assert!(redirect.starts_with("http://127.0.0.1:"), "{redirect}");
    s.clients.push((id.clone(), redirect));
    (StatusCode::CREATED, Json(json!({"client_id": id}))).into_response()
}

/// The "browser": validates the authorize request and mints a code. The
/// test calls it directly and follows the redirect itself.
async fn authorize(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mut s = s.lock().unwrap();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["resource"], format!("{}/mcp", s.base));
    assert_eq!(q["scope"], "mcp:read mcp:write offline_access");
    assert!(s
        .clients
        .iter()
        .any(|(id, r)| id == &q["client_id"] && r == &q["redirect_uri"]));
    s.seq += 1;
    let code = format!("code-{}", s.seq);
    s.codes.insert(
        code.clone(),
        (
            q["code_challenge"].clone(),
            q["client_id"].clone(),
            q["resource"].clone(),
        ),
    );
    let location = format!(
        "{}?code={code}&state={}&iss={}",
        q["redirect_uri"],
        q["state"],
        urlencode(&s.base)
    );
    (StatusCode::FOUND, [("location", location)]).into_response()
}

fn urlencode(s: &str) -> String {
    s.replace(':', "%3A").replace('/', "%2F")
}

fn mint(s: &mut Fake) -> Value {
    s.seq += 1;
    let at = format!("at-{}", s.seq);
    let rt = format!("rt-{}", s.seq);
    s.access.push(at.clone());
    s.refresh.push(rt.clone());
    json!({"access_token": at, "refresh_token": rt, "token_type": "Bearer", "expires_in": s.lifetime})
}

async fn token(State(s): State<Shared>, Form(f): Form<HashMap<String, String>>) -> Response {
    let mut s = s.lock().unwrap();
    let base = s.base.clone();
    assert_eq!(
        f["resource"],
        format!("{base}/mcp"),
        "RFC 8707 resource on every token request"
    );
    let bad = || {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response()
    };
    match f["grant_type"].as_str() {
        "authorization_code" => {
            let Some((challenge, client, _)) = s.codes.remove(&f["code"]) else {
                return bad();
            };
            let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(sha2::Sha256::digest(f["code_verifier"].as_bytes()));
            assert_eq!(computed, challenge, "PKCE verifier");
            assert_eq!(f["client_id"], client);
            Json(mint(&mut s)).into_response()
        }
        "refresh_token" => {
            s.refresh_calls += 1;
            if s.token_down {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "<html>upstream secret-ish page</html>",
                )
                    .into_response();
            }
            if s.revoke_refresh {
                return bad();
            }
            let Some(pos) = s.refresh.iter().position(|r| r == &f["refresh_token"]) else {
                return bad();
            };
            s.refresh.remove(pos); // rotation: one use
            Json(mint(&mut s)).into_response()
        }
        other => panic!("grant {other}"),
    }
}

async fn mcp(State(s): State<Shared>, headers: HeaderMap, Json(msg): Json<Value>) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .map(String::from);
    let mut st = s.lock().unwrap();
    st.seen_auth.push(auth.clone());
    let ok = match auth.as_deref() {
        Some("Bearer static-key") => true,
        Some(h) => h
            .strip_prefix("Bearer ")
            .is_some_and(|t| st.access.iter().any(|a| a == t)),
        None => false,
    };
    if !ok {
        let challenge = format!(
            r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource/mcp", scope="mcp:read mcp:write""#,
            st.base
        );
        return (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response();
    }
    drop(st);
    if msg.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match msg["method"].as_str().unwrap() {
        "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}}),
        "tools/list" => json!({"tools": [{"name": "ping", "inputSchema": {"type": "object"}}]}),
        "tools/call" => json!({"content": [{"type": "text", "text": "pong"}]}),
        _ => json!({}),
    };
    Json(json!({"jsonrpc": "2.0", "id": msg["id"], "result": result})).into_response()
}

async fn start() -> (String, Shared) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state: Shared = Arc::new(Mutex::new(Fake {
        base: base.clone(),
        lifetime: 3600,
        ..Default::default()
    }));
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(prm))
        .route("/.well-known/oauth-authorization-server", get(as_meta))
        .route("/register", post(register))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route(
            "/mcp",
            post(mcp).delete(|| async { StatusCode::NO_CONTENT }),
        )
        .with_state(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, state)
}

fn config(store: &std::path::Path) -> AuthConfig {
    AuthConfig {
        mode: AuthMode::Auto,
        store: Some(store.to_path_buf()),
    }
}

fn server(url: &str, store: &std::path::Path, headers: Vec<(String, String)>) -> HttpServer {
    HttpServer {
        name: "fake".into(),
        url: url.into(),
        headers,
        timeout: Duration::from_secs(5),
        sse: Default::default(),
        auth: config(store),
    }
}

/// Plays the browser: GET the authorize URL, return its redirect Location.
async fn browser(authorize_url: &str) -> String {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = client.get(authorize_url).send().await.unwrap();
    assert_eq!(response.status(), 302);
    response.headers()["location"].to_str().unwrap().to_string()
}

fn options(store: &std::path::Path) -> LoginOptions {
    let mut o = LoginOptions::new(McpAuthStore::new(store));
    o.name = Some("fake".into());
    o.wait = Duration::from_secs(10);
    o
}

/// Browser login: the "browser" follows the redirect to the loopback.
async fn login_via_browser(url: &str, store: &std::path::Path) -> auth::LoginOutcome {
    let io = LoginIo {
        on_url: Box::new(|authorize, _redirect| {
            let authorize = authorize.to_string();
            tokio::spawn(async move {
                let location = browser(&authorize).await;
                reqwest::get(location).await.unwrap();
            });
        }),
        paste: None,
        on_invalid_paste: Box::new(|_| {}),
    };
    auth::login(url, options(store), io).await.unwrap()
}

async fn call_ping(conn: &Arc<McpConnection>) -> String {
    let registry = rness_engine::tools::ToolRegistry::default();
    conn.bridge_tools(&registry).await.unwrap();
    registry
        .get("mcp__fake__ping")
        .unwrap()
        .execute(json!({}))
        .await
        .unwrap()
}

#[tokio::test]
async fn unauthenticated_connect_reports_login_needed_without_a_browser() {
    let (base, _) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{base}/mcp");
    let err = McpConnection::connect_http(server(&url, &dir.path().join("c.json"), vec![]))
        .await
        .err()
        .expect("must fail");
    match &err {
        McpError::AuthRequired { server, url: u, .. } => {
            assert_eq!(server, "fake");
            assert_eq!(u, &url);
        }
        other => panic!("{other}"),
    }
    let text = err.to_string();
    assert!(text.contains("/mcp login fake"), "{text}");
    assert!(!dir.path().join("c.json").exists(), "nothing written");
}

#[tokio::test]
async fn browser_login_then_connect_refresh_and_retry() {
    let (base, state) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");

    let outcome = login_via_browser(&url, &store).await;
    assert!(outcome.refreshable);
    assert_eq!(
        outcome.scope.as_deref(),
        Some("mcp:read mcp:write offline_access")
    );
    let st = auth::status(&McpAuthStore::new(&store)).unwrap();
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].name.as_deref(), Some("fake"));
    assert_eq!(st[0].client, "dcr");

    let conn = McpConnection::connect_http(server(&url, &store, vec![]))
        .await
        .unwrap();
    assert_eq!(call_ping(&conn).await, "pong");

    // Server-side revocation of the access token: 401 → refresh → retry once.
    state.lock().unwrap().access.clear();
    let before = state.lock().unwrap().refresh_calls;
    conn.request("tools/list", json!({})).await.unwrap();
    assert_eq!(state.lock().unwrap().refresh_calls, before + 1);
    // The refreshed token was persisted for other processes.
    let saved = McpAuthStore::new(&store).entry(&url).unwrap().unwrap();
    let at = saved.tokens.unwrap().access_token;
    assert!(state.lock().unwrap().access.contains(&at));

    // Refresh token revoked too: a clear AuthRequired, one refresh attempt.
    {
        let mut s = state.lock().unwrap();
        s.access.clear();
        s.revoke_refresh = true;
    }
    let before = state.lock().unwrap().refresh_calls;
    let err = conn.request("tools/list", json!({})).await.unwrap_err();
    assert!(matches!(err, McpError::AuthRequired { .. }), "{err}");
    assert_eq!(
        state.lock().unwrap().refresh_calls,
        before + 1,
        "no retry loop"
    );
    // The spent tokens are dropped (the client is kept): later requests do
    // not keep spending the dead refresh token.
    let saved = McpAuthStore::new(&store).entry(&url).unwrap().unwrap();
    assert!(saved.tokens.is_none());
    assert_eq!(saved.client.source, "dcr");
    let err = McpConnection::connect_http(server(&url, &store, vec![]))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, McpError::AuthRequired { .. }), "{err}");
    assert_eq!(state.lock().unwrap().refresh_calls, before + 1);
}

#[tokio::test]
async fn token_endpoint_outage_is_retryable_not_a_login() {
    let (base, state) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");
    login_via_browser(&url, &store).await;
    let conn = McpConnection::connect_http(server(&url, &store, vec![]))
        .await
        .unwrap();
    {
        let mut s = state.lock().unwrap();
        s.access.clear();
        s.token_down = true;
    }
    let err = conn.request("tools/list", json!({})).await.unwrap_err();
    assert!(!matches!(err, McpError::AuthRequired { .. }), "{err}");
    let text = err.to_string();
    assert!(text.contains("retryable"), "{text}");
    assert!(
        !text.contains("secret-ish"),
        "raw error bodies are not echoed: {text}"
    );
    // The refresh token survives the outage.
    let saved = McpAuthStore::new(&store).entry(&url).unwrap().unwrap();
    assert!(saved.tokens.unwrap().refresh_token.is_some());
    // Once it is back, a reconnect (what the supervisor does) refreshes.
    state.lock().unwrap().token_down = false;
    let conn = McpConnection::connect_http(server(&url, &store, vec![]))
        .await
        .unwrap();
    assert_eq!(call_ping(&conn).await, "pong");
}

#[tokio::test]
async fn forged_callback_does_not_abort_the_login() {
    let (base, _) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");
    let io = LoginIo {
        on_url: Box::new(|authorize, redirect| {
            let (authorize, redirect) = (authorize.to_string(), redirect.to_string());
            tokio::spawn(async move {
                // A local process races the browser with forged redirects.
                for forged in ["?code=evil&state=guess", "?error=access_denied"] {
                    let r = reqwest::get(format!("{redirect}{forged}")).await.unwrap();
                    assert_eq!(r.status(), 400);
                }
                let location = browser(&authorize).await;
                reqwest::get(location).await.unwrap();
            });
        }),
        paste: None,
        on_invalid_paste: Box::new(|_| {}),
    };
    let outcome = auth::login(&url, options(&store), io).await.unwrap();
    assert!(outcome.refreshable);
}

#[tokio::test]
async fn expiring_token_is_refreshed_before_use() {
    let (base, state) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");
    state.lock().unwrap().lifetime = 10; // inside the 60s refresh buffer
    login_via_browser(&url, &store).await;
    state.lock().unwrap().seen_auth.clear(); // the login's own unauthenticated probe
    let conn = McpConnection::connect_http(server(&url, &store, vec![]))
        .await
        .unwrap();
    assert_eq!(call_ping(&conn).await, "pong");
    let s = state.lock().unwrap();
    assert!(s.refresh_calls >= 1, "pre-expiry refresh happened");
    assert!(
        !s.seen_auth.iter().any(|a| a.is_none()),
        "never sent unauthenticated once logged in"
    );
}

#[tokio::test]
async fn concurrent_refreshes_spend_the_refresh_token_once() {
    let (base, state) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");
    login_via_browser(&url, &store).await;
    let rejected = McpAuthStore::new(&store)
        .entry(&url)
        .unwrap()
        .unwrap()
        .tokens
        .unwrap()
        .access_token;
    state.lock().unwrap().access.clear();
    // Two independent runtimes' worth of state (as two processes would have).
    let a = auth::McpAuth::new("fake", &url, &config(&store), Duration::from_secs(5));
    let b = auth::McpAuth::new("fake", &url, &config(&store), Duration::from_secs(5));
    let (ra, rb) = tokio::join!(
        a.after_unauthorized(&rejected),
        b.after_unauthorized(&rejected)
    );
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!(ra, rb, "the second adopted the first's token");
    assert_eq!(state.lock().unwrap().refresh_calls, 1);
}

#[tokio::test]
async fn manual_login_with_pasted_redirect() {
    let (base, _) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let invalid = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = invalid.clone();
    let io = LoginIo {
        on_url: Box::new(move |authorize, _| {
            let authorize = authorize.to_string();
            let tx = tx.clone();
            tokio::spawn(async move {
                let location = browser(&authorize).await;
                tx.send("not a url".into()).await.unwrap();
                tx.send(String::new()).await.unwrap();
                tx.send(location).await.unwrap(); // never delivered to the listener
            });
        }),
        paste: Some(rx),
        on_invalid_paste: Box::new(move |why| seen.lock().unwrap().push(why.into())),
    };
    let outcome = auth::login(&url, options(&store), io).await.unwrap();
    assert!(outcome.refreshable);
    assert_eq!(invalid.lock().unwrap().len(), 1);
    let conn = McpConnection::connect_http(server(&url, &store, vec![]))
        .await
        .unwrap();
    assert_eq!(call_ping(&conn).await, "pong");
}

#[tokio::test]
async fn explicit_authorization_header_disables_oauth() {
    let (base, state) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");
    login_via_browser(&url, &store).await;
    state.lock().unwrap().seen_auth.clear(); // the login's own unauthenticated probe
    let conn = McpConnection::connect_http(server(
        &url,
        &store,
        vec![("Authorization".into(), "Bearer static-key".into())],
    ))
    .await
    .unwrap();
    assert_eq!(call_ping(&conn).await, "pong");
    let s = state.lock().unwrap();
    assert!(s
        .seen_auth
        .iter()
        .all(|a| a.as_deref() == Some("Bearer static-key")));
}

#[tokio::test]
async fn mismatched_protected_resource_is_refused() {
    let (base, state) = start().await;
    state.lock().unwrap().resource = Some("https://evil.example/mcp".into());
    let dir = tempfile::tempdir().unwrap();
    let url = format!("{base}/mcp");
    let io = LoginIo {
        on_url: Box::new(|_, _| panic!("must not reach authorization")),
        paste: None,
        on_invalid_paste: Box::new(|_| {}),
    };
    let err = auth::login(&url, options(&dir.path().join("c.json")), io)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("refusing"), "{err}");
}

#[tokio::test]
async fn logout_forgets_the_server() {
    let (base, _) = start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("c.json");
    let url = format!("{base}/mcp");
    login_via_browser(&url, &store).await;
    let s = McpAuthStore::new(&store);
    assert_eq!(
        s.url_for_name("fake").unwrap().as_deref(),
        Some(url.as_str())
    );
    assert!(auth::logout(&s, &url, true).await.unwrap());
    assert!(!auth::logout(&s, &url, true).await.unwrap());
    assert!(auth::status(&s).unwrap().is_empty());
    let err = McpConnection::connect_http(server(&url, &store, vec![]))
        .await
        .err()
        .unwrap();
    assert!(matches!(err, McpError::AuthRequired { .. }));
}
