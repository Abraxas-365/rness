use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rness_mcp::{http::HttpServer, McpConnection};
use serde_json::{json, Value};
use std::time::Duration;

async fn handler(headers: HeaderMap, Json(message): Json<Value>) -> Response {
    if headers.get("authorization").and_then(|h| h.to_str().ok()) != Some("Bearer test-secret") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if message["method"] != "initialize" {
        assert_eq!(headers["mcp-session-id"], "session-1");
        assert_eq!(headers["mcp-protocol-version"], "2025-03-26");
    }
    if message.get("method").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match message["method"].as_str().unwrap() {
        "rpc-error" => return Json(json!({"jsonrpc":"2.0", "id":message["id"], "error":{"code":-32602,"message":"bad arguments"}})).into_response(),
        "initialize" => json!({"protocolVersion":"2025-03-26", "capabilities":{"tools":{}}}),
        "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
        "tools/list" => json!({"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}),
        "tools/call" => {
            let data = json!({"jsonrpc":"2.0", "id":message["id"], "result":{"content":[{"type":"text","text":"pong"}]}});
            let ping = json!({"jsonrpc":"2.0", "id":message["id"], "method":"ping"});
            return ([("content-type", "text/event-stream")], format!("data: {ping}\r\n\r\nevent: message\r\ndata: {data}\r\n\r\n")).into_response();
        },
        _ => json!({}),
    };
    (
        [("mcp-session-id", "session-1")],
        Json(json!({"jsonrpc":"2.0","id":message["id"],"result":result})),
    )
        .into_response()
}

#[tokio::test]
async fn authenticated_json_and_sse_roundtrip() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().route(
                "/mcp",
                axum::routing::post(handler).delete(|| async { StatusCode::NO_CONTENT }),
            ),
        )
        .await
        .unwrap();
    });
    let conn = McpConnection::connect_http(HttpServer {
        name: "remote".into(),
        url,
        headers: vec![("Authorization".into(), "Bearer test-secret".into())],
        timeout: Duration::from_secs(2),
        sse: Default::default(),
        auth: no_oauth(),
    })
    .await
    .unwrap();
    let registry = rness_engine::tools::ToolRegistry::default();
    assert!(matches!(
        conn.request("rpc-error", json!({})).await,
        Err(rness_mcp::McpError::Rpc { .. })
    ));
    assert!(!conn.is_closed());
    conn.bridge_tools(&registry).await.unwrap();
    assert_eq!(
        registry
            .get("mcp__remote__ping")
            .unwrap()
            .execute(json!({}))
            .await
            .unwrap(),
        "pong"
    );
    conn.disconnect(&registry).await;
    assert!(registry.names().is_empty());
    server.abort();
}

/// Server that forgets `session-1` after the first tool call: the next request
/// with it gets 404 and must transparently run on a fresh session.
#[tokio::test]
async fn expired_session_reinitializes_and_retries_once() {
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct State {
        sessions: u32,
        live: Option<String>,
        reject_all: bool,
        log: Vec<String>,
    }
    let state = Arc::new(Mutex::new(State::default()));
    let shared = state.clone();
    let handler = move |headers: HeaderMap, Json(message): Json<Value>| {
        let state = shared.clone();
        async move {
            let mut state = state.lock().unwrap();
            let method = message["method"].as_str().unwrap_or("<reply>").to_owned();
            let session = headers
                .get("mcp-session-id")
                .map(|h| h.to_str().unwrap().to_owned());
            state
                .log
                .push(format!("{method}@{}", session.as_deref().unwrap_or("-")));
            if method == "initialize" {
                assert!(
                    session.is_none(),
                    "re-initialize must not send the stale session"
                );
                state.sessions += 1;
                let id = format!("session-{}", state.sessions);
                state.live = Some(id.clone());
                return (
                    [("mcp-session-id", id)],
                    Json(json!({"jsonrpc":"2.0","id":message["id"],"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}})),
                )
                    .into_response();
            }
            if state.reject_all || session != state.live {
                return StatusCode::NOT_FOUND.into_response();
            }
            if message.get("id").is_none() {
                return StatusCode::ACCEPTED.into_response();
            }
            let result = match method.as_str() {
                "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
                "tools/call" => {
                    // Expire this session after answering.
                    state.live = None;
                    json!({"content":[{"type":"text","text":format!("ok {}", state.sessions)}]})
                }
                _ => json!({}),
            };
            Json(json!({"jsonrpc":"2.0","id":message["id"],"result":result})).into_response()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().route(
                "/mcp",
                axum::routing::post(handler).delete(|| async { StatusCode::NO_CONTENT }),
            ),
        )
        .await
        .unwrap();
    });
    let conn = McpConnection::connect_http(HttpServer {
        name: "remote".into(),
        url,
        headers: vec![],
        timeout: Duration::from_secs(2),
        sse: Default::default(),
        auth: no_oauth(),
    })
    .await
    .unwrap();
    let registry = rness_engine::tools::ToolRegistry::default();
    conn.bridge_tools(&registry).await.unwrap();
    let tool = registry.get("mcp__remote__echo").unwrap();
    assert_eq!(tool.execute(json!({})).await.unwrap(), "ok 1");
    // session-1 is now expired server-side.
    assert_eq!(tool.execute(json!({})).await.unwrap(), "ok 2");
    assert!(!conn.is_closed());
    let log = state.lock().unwrap().log.clone();
    assert_eq!(
        log,
        [
            "initialize@-",
            "notifications/initialized@session-1",
            "tools/list@session-1",
            "tools/call@session-1",
            "tools/call@session-1",
            "initialize@-",
            "notifications/initialized@session-2",
            "tools/call@session-2",
        ]
    );
    // A server that keeps rejecting the fresh session does not loop.
    state.lock().unwrap().reject_all = true;
    let before = state.lock().unwrap().log.len();
    assert!(tool.execute(json!({})).await.is_err());
    let log = state.lock().unwrap().log[before..].to_vec();
    // call@2 (404) → initialize → initialized (404) → give up.
    assert_eq!(
        log.iter().filter(|l| l.starts_with("initialize@")).count(),
        1,
        "{log:?}"
    );
    assert!(conn.is_closed());
    conn.disconnect(&registry).await;
    server.abort();
}

#[tokio::test]
async fn remote_plaintext_and_reserved_headers_are_rejected() {
    for (url, headers) in [
        ("http://example.com/mcp", vec![]),
        (
            "https://example.com/mcp",
            vec![("Host".into(), "evil".into())],
        ),
    ] {
        assert!(McpConnection::connect_http(HttpServer {
            name: "remote".into(),
            url: url.into(),
            headers,
            timeout: Duration::from_millis(10),
            sse: Default::default(),
            auth: no_oauth(),
        })
        .await
        .is_err());
    }
}

/// Existing transport tests never touch the user's MCP credentials file.
fn no_oauth() -> rness_mcp::auth::AuthConfig {
    rness_mcp::auth::AuthConfig {
        mode: rness_mcp::auth::AuthMode::None,
        store: None,
    }
}
