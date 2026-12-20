//! MCP OAuth from a session: a server needing a sign-in stays listed as
//! `needs_login`, the default flavor's `/mcp` plugin notifies the person
//! and tells the model once, and `/mcp login <name>` signs in through the
//! loopback redirect (driven here by a fake "browser"), then connects.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    extract::{Form, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rness_engine::service::{FrameEv, SessionService};
use rness_engine::session::branch::SessionStore;
use rness_engine::tools::ToolRegistry;
use rness_engine::turn::provider::{Provider, StepOutcome, StepRequest};
use rness_engine::turn::TurnConfig;
use rness_kernel::EventBus;
use rness_protocol::events::*;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct Silent;

#[async_trait]
impl Provider for Silent {
    fn model(&self) -> &str {
        "fake-1"
    }
    async fn step(&self, _r: StepRequest<'_>, _c: &CancellationToken) -> StepOutcome {
        StepOutcome::Committed(AssistantMessage {
            model: "fake-1".into(),
            content: vec![],
            stop: StopReason::EndTurn,
            usage: Usage::default(),
            estimated_input: 0,
            chunks: vec![],
        })
    }
}

#[derive(Default)]
struct Fake {
    base: String,
    codes: HashMap<String, String>,
    tokens: Vec<String>,
    seq: usize,
}
type Shared = Arc<Mutex<Fake>>;

async fn prm(State(s): State<Shared>) -> Json<Value> {
    let b = s.lock().unwrap().base.clone();
    Json(json!({"resource": format!("{b}/mcp"), "authorization_servers": [b]}))
}

async fn as_meta(State(s): State<Shared>) -> Json<Value> {
    let b = s.lock().unwrap().base.clone();
    Json(json!({
        "issuer": b,
        "authorization_endpoint": format!("{b}/authorize"),
        "token_endpoint": format!("{b}/token"),
        "registration_endpoint": format!("{b}/register"),
        "code_challenge_methods_supported": ["S256"],
    }))
}

async fn register() -> Response {
    (
        StatusCode::CREATED,
        Json(json!({"client_id": "lua-client"})),
    )
        .into_response()
}

async fn authorize(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let mut s = s.lock().unwrap();
    s.seq += 1;
    let code = format!("code-{}", s.seq);
    s.codes.insert(code.clone(), q["redirect_uri"].clone());
    let location = format!("{}?code={code}&state={}", q["redirect_uri"], q["state"]);
    (StatusCode::FOUND, [("location", location)]).into_response()
}

async fn token(State(s): State<Shared>, Form(f): Form<HashMap<String, String>>) -> Response {
    let mut s = s.lock().unwrap();
    if f.get("grant_type").map(String::as_str) != Some("authorization_code")
        || s.codes.remove(&f["code"]).is_none()
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    }
    s.seq += 1;
    let at = format!("at-{}", s.seq);
    s.tokens.push(at.clone());
    Json(json!({"access_token": at, "token_type": "Bearer", "expires_in": 3600})).into_response()
}

async fn mcp(State(s): State<Shared>, headers: HeaderMap, Json(msg): Json<Value>) -> Response {
    let st = s.lock().unwrap();
    let ok = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .is_some_and(|t| st.tokens.iter().any(|a| a == t));
    if !ok {
        let challenge = format!(
            r#"Bearer resource_metadata="{}/.well-known/oauth-protected-resource/mcp""#,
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
        _ => json!({}),
    };
    Json(json!({"jsonrpc": "2.0", "id": msg["id"], "result": result})).into_response()
}

async fn start() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state: Shared = Arc::new(Mutex::new(Fake {
        base: base.clone(),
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
        .with_state(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The "browser": follow the authorize redirect to the loopback listener.
async fn browse(authorize: String) {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = client.get(&authorize).send().await.unwrap();
    let location = response.headers()["location"].to_str().unwrap().to_string();
    client.get(location).send().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn slash_mcp_login_signs_in_and_connects() {
    let base = start().await;
    let dir = tempfile::tempdir().unwrap();
    // The Lua API uses the default store: keep it inside the test.
    std::env::set_var("RNESS_HOME", dir.path().join("home"));

    let registry = Arc::new(ToolRegistry::default());
    let bus = Arc::new(EventBus::default());
    let sessions = Arc::new(SessionService::new(
        SessionStore::new(dir.path().join("sessions")),
        Arc::new(Silent),
        Arc::clone(&registry),
        TurnConfig::default(),
        Arc::clone(&bus),
    ));
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = notices.clone();
    let _sub = bus.on::<FrameEv>(move |frame| {
        if let rness_protocol::frames::Frame::Notice { text, .. } = frame {
            seen.lock().unwrap().push(text.clone());
        }
    });
    let host = rness_lua::plugin_host::LuaHost::spawn().unwrap();
    host.install_session(
        Arc::clone(&sessions),
        Arc::new(rness_engine::subagent::SubagentRuntime::new(
            Arc::clone(&sessions),
            3,
        )),
        Arc::clone(&registry),
        Default::default(),
        tokio::runtime::Handle::current(),
        "test/model".into(),
    )
    .await
    .unwrap();
    host.load(
        "mcp-config.lua",
        &format!(
            r#"
            rness.mcp_ui = {{ open_browser = false }}
            for _, bad in ipairs({{ "sometimes", {{ client_secret = "s" }}, {{ nope = 1 }} }}) do
              local ok = pcall(rness.mcp.connect, {{ name = "x", url = "{base}/mcp", auth = bad }})
              assert(not ok, "invalid auth rejected")
            end
            assert(not pcall(rness.mcp.connect, {{ name = "x", command = "true", auth = "none" }}))
            rness.mcp.connect {{ name = "remote", url = "{base}/mcp", background = true, timeout_ms = 5000 }}
            "#
        ),
    )
    .await
    .unwrap();
    host.load(
        "mcp",
        include_str!("../../../flavors/default/plugins/mcp.lua"),
    )
    .await
    .unwrap();

    let id = sessions.create(None).unwrap();
    let run = |input: &str| {
        let prepared = sessions.prepare_command(&id, input).unwrap().unwrap();
        match prepared.execute(&sessions).unwrap() {
            rness_engine::inbox::Disposition::Command(result) => result.message,
            _ => panic!("command"),
        }
    };
    // The background connect settles as needs_login (not removed).
    let mut listing = String::new();
    for _ in 0..100 {
        listing = run("/mcp");
        if !listing.contains("connecting") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(listing.contains("remote  needs_login"), "{listing}");
    assert!(listing.contains("/mcp login remote"), "{listing}");
    assert!(registry.get("mcp__remote__ping").is_none());

    // The model is told once (pre_step).
    let event = rness_engine::turn::hooks::LoopEvent {
        session: id.clone(),
        turn: 1,
        step: 1,
    };
    use rness_engine::turn::hooks::LoopHooks as _;
    let cancel = CancellationToken::new();
    let first = format!("{:?}", host.pre_step(&event, &cancel).await.unwrap());
    assert!(first.contains("/mcp login remote"), "{first}");
    let again = format!("{:?}", host.pre_step(&event, &cancel).await.unwrap());
    assert!(!again.contains("/mcp login"), "only once: {again}");

    // /mcp login: the notice carries the address; the "browser" follows it.
    let watcher = {
        let notices = notices.clone();
        tokio::spawn(async move {
            loop {
                let url = notices.lock().unwrap().iter().find_map(|n| {
                    n.lines()
                        .map(str::trim)
                        .find(|l| l.contains("/authorize?"))
                        .map(String::from)
                });
                if let Some(url) = url {
                    browse(url).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
    };
    let sessions2 = Arc::clone(&sessions);
    let id2 = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        let prepared = sessions2
            .prepare_command(&id2, "/mcp login remote")
            .unwrap()
            .unwrap();
        prepared.execute(&sessions2)
    })
    .await
    .unwrap()
    .unwrap();
    watcher.await.unwrap();
    let rness_engine::inbox::Disposition::Command(result) = result else {
        panic!("command")
    };
    assert_eq!(result.message, "Signed in to 'remote'; 1 tools available.");
    assert!(registry.get("mcp__remote__ping").is_some());
    let store = std::fs::read_to_string(dir.path().join("home/mcp-credentials.json")).unwrap();
    assert!(store.contains("\"remote\""), "name remembered: {store}");

    // Signed in: the model hears nothing more.
    let after = format!("{:?}", host.pre_step(&event, &cancel).await.unwrap());
    assert!(!after.contains("/mcp login"), "{after}");

    // /mcp logout drops the tools and the tokens.
    assert_eq!(run("/mcp logout remote"), "Signed out of 'remote'.");
    assert!(registry.get("mcp__remote__ping").is_none());
}
