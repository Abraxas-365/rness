//! Sign-ins declared by configuration, end to end against a local server:
//! login (device code and browser redirect), requests with the stored
//! token, refresh near expiry and after a 401.

use std::sync::Mutex;
use std::time::Duration;

use rness_engine::session::projection::{ModelContext, ModelTurn};
use rness_engine::turn::provider::{Provider, StepOutcome, StepRequest};
use rness_protocol::events::*;
use rness_providers::auth::declared::OAuthDeclaration;
use rness_providers::auth::flow::{sign_in, LoginEvent, LoginFlows, LoginIo, LoginOptions, Prompt};
use rness_providers::auth::{AuthError, CredentialStore, Tokens};
use rness_providers::routes::{self, Kind, Route};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// Shows nothing; `OpenUrl` is handed to a test "browser".
#[derive(Default)]
struct Person {
    shown: Mutex<Vec<String>>,
    browser: Option<fn(String)>,
}

#[async_trait::async_trait]
impl LoginIo for Person {
    fn notify(&self, event: LoginEvent<'_>) {
        match event {
            LoginEvent::DeviceCode { url, code } => {
                self.shown.lock().unwrap().push(format!("{url} {code}"))
            }
            LoginEvent::OpenUrl { url } => {
                self.shown.lock().unwrap().push(url.into());
                if let Some(open) = self.browser {
                    open(url.into());
                }
            }
            LoginEvent::ShowUrl { .. } => unreachable!("declared sign-ins paste nothing"),
        }
    }
    async fn prompt(&self, _: Prompt<'_>) -> Result<Option<String>, AuthError> {
        unreachable!("declared sign-ins ask nothing")
    }
}

fn flows(server: &MockServer, extra: Value) -> LoginFlows {
    let mut spec = json!({
        "id": "acme", "label": "Acme Code", "client_id": "client-1", "scope": "chat offline",
        "token_url": format!("{}/token", server.uri()),
    });
    for (key, value) in extra.as_object().unwrap() {
        spec[key] = value.clone();
    }
    let spec: OAuthDeclaration = serde_json::from_value(spec).unwrap();
    let mut flows = LoginFlows::default();
    flows.declare(spec).unwrap();
    flows
}

fn device(server: &MockServer) -> LoginFlows {
    let url = format!("{}/device", server.uri());
    flows(server, json!({"flow": "device", "device_url": url}))
}

fn route(kind: Kind, base: &str) -> Route {
    Route {
        kind,
        base_url: Some(base.into()),
        credential: None,
        headers: Default::default(),
        stream_idle_timeout: Some(Duration::from_secs(5)),
        prompt_caching: false,
        cache_ttl: routes::CacheTtl::Auto,
        request_compression: Default::default(),
    }
}

fn saved(dir: &TempDir, key: &str, access: &str, expires_in: i64) -> CredentialStore {
    let store = CredentialStore::new(dir.path().join("credentials.json"));
    let expires = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(expires_in);
    store
        .save_tokens(
            key,
            &Tokens {
                access_token: access.into(),
                refresh_token: "rt-1".into(),
                expires_at: Some(expires.to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    store
}

async fn step(provider: &dyn Provider, config: CallConfig) -> StepOutcome {
    let context = ModelContext {
        turns: vec![ModelTurn::User {
            content: vec![ContentPart::Text { text: "hi".into() }],
        }],
        config,
        ..Default::default()
    };
    let request = StepRequest {
        context: &context,
        system: "",
        tools: &[],
        on_delta: None,
    };
    provider.step(request, &CancellationToken::new()).await
}

fn failure(outcome: StepOutcome) -> String {
    match outcome {
        StepOutcome::Failed { error, .. } => {
            assert!(!error.retryable, "{}", error.message);
            error.message
        }
        _ => panic!("expected a failure"),
    }
}

fn sse(chunks: &[Value], done: &str) -> ResponseTemplate {
    let body: String = chunks.iter().map(|d| format!("data: {d}\n\n")).collect();
    ResponseTemplate::new(200).set_body_raw(body + done, "text/event-stream")
}

fn chat() -> ResponseTemplate {
    sse(
        &[json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]})],
        "data: [DONE]\n\n",
    )
}

fn responses() -> ResponseTemplate {
    let body = "event: response.output_item.done\n\
                data: {\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\n\
                event: response.completed\n\
                data: {\"response\":{\"status\":\"completed\",\"usage\":{}}}\n\n";
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

async fn token_endpoint(server: &MockServer, form: &str, answer: ResponseTemplate, times: u64) {
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains(form))
        .and(body_string_contains("client_id=client-1"))
        .respond_with(answer)
        .expect(times)
        .mount(server)
        .await;
}

fn fresh() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"access_token": "at-2", "expires_in": 3600}))
}

async fn bodies(server: &MockServer, at: &str) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    let hits = requests.iter().filter(|r| r.url.path() == at);
    hits.map(|r| r.body_json().unwrap()).collect()
}

#[tokio::test]
async fn device_code_login_saves_tokens_for_the_named_account() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/device"))
        .and(body_string_contains("scope=chat+offline"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "dev-1", "user_code": "AB-12", "interval": 1,
            "verification_uri": "https://acme.test/device",
            "verification_uri_complete": "https://acme.test/device?code=AB-12",
        })))
        .expect(1)
        .mount(&server)
        .await;
    let polls = Mutex::new(0);
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("device_code=dev-1"))
        .respond_with(move |_: &Request| {
            let mut polls = polls.lock().unwrap();
            *polls += 1;
            if *polls == 1 {
                let pending = json!({"error": "authorization_pending"});
                return ResponseTemplate::new(400).set_body_json(pending);
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "at-1", "refresh_token": "rt-1", "expires_in": 3600,
            }))
        })
        .expect(2)
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let store = CredentialStore::new(dir.path().join("credentials.json"));
    let person = Person::default();
    let flow = device(&server).get("acme").unwrap();
    let options = LoginOptions::default();
    sign_in(flow.as_ref(), &person, &options, &store, Some("work"))
        .await
        .unwrap();
    assert_eq!(
        *person.shown.lock().unwrap(),
        ["https://acme.test/device?code=AB-12 AB-12"]
    );
    let tokens = store.tokens("acme/work").unwrap().unwrap();
    assert_eq!(
        (&*tokens.access_token, &*tokens.refresh_token),
        ("at-1", "rt-1")
    );
    assert!(tokens.expires_at.is_some());
    assert!(store.tokens("acme").unwrap().is_none());
}

#[tokio::test]
async fn an_unprotected_verification_address_is_never_shown() {
    let server = MockServer::start().await;
    Mock::given(path("/device"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "d", "user_code": "c", "verification_uri": "http://acme.test/device",
        })))
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let store = CredentialStore::new(dir.path().join("credentials.json"));
    let person = Person::default();
    let flow = device(&server).get("acme").unwrap();
    let error = sign_in(
        flow.as_ref(),
        &person,
        &LoginOptions::default(),
        &store,
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("not https"), "{error}");
    assert!(person.shown.lock().unwrap().is_empty());
}

#[tokio::test]
async fn browser_login_exchanges_the_code_with_its_verifier() {
    let server = MockServer::start().await;
    token_endpoint(
        &server,
        "grant_type=authorization_code&code=the-code",
        ResponseTemplate::new(200).set_body_json(json!({"access_token": "at-1"})),
        1,
    )
    .await;
    let flows = flows(
        &server,
        json!({
            "flow": "pkce",
            "authorize_url": "https://acme.test/authorize",
            "authorize_params": {"audience": "code"},
            "redirect_uri": "http://localhost/cb",
        }),
    );
    let person = Person {
        browser: Some(|url| {
            tokio::spawn(async move {
                let url = reqwest::Url::parse(&url).unwrap();
                let get = |name: &str| {
                    let mut pairs = url.query_pairs();
                    pairs.find(|(k, _)| k == name).unwrap().1.into_owned()
                };
                assert_eq!(get("audience"), "code");
                assert_eq!(get("code_challenge_method"), "S256");
                let back = get("redirect_uri");
                assert!(back.starts_with("http://localhost:") && back.ends_with("/cb"));
                // A redirect of some other sign-in does not end this one.
                let _ = reqwest::get(format!("{back}?code=bad&state=other")).await;
                reqwest::get(format!("{back}?code=the-code&state={}", get("state")))
                    .await
                    .unwrap();
            });
        }),
        ..Default::default()
    };
    let dir = TempDir::new().unwrap();
    let store = CredentialStore::new(dir.path().join("credentials.json"));
    let flow = flows.get("acme").unwrap();
    let login = LoginOptions::default();
    tokio::time::timeout(
        Duration::from_secs(20),
        sign_in(flow.as_ref(), &person, &login, &store, None),
    )
    .await
    .unwrap()
    .unwrap();
    let tokens = store.tokens("acme").unwrap().unwrap();
    assert_eq!(tokens.access_token, "at-1");
    assert_eq!(tokens.expires_at, None);
}

#[tokio::test]
async fn a_rejected_token_is_refreshed_once_and_the_request_repeated() {
    for (kind, at, answer) in [
        (Kind::OpenAiCompatible, "/chat/completions", chat()),
        (Kind::OpenAiResponses, "/responses", responses()),
    ] {
        let server = MockServer::start().await;
        token_endpoint(&server, "refresh_token=rt-1", fresh(), 1).await;
        for (token, answer) in [("at-1", ResponseTemplate::new(401)), ("at-2", answer)] {
            Mock::given(path(at))
                .and(header("authorization", format!("Bearer {token}").as_str()))
                .respond_with(answer)
                .expect(1)
                .mount(&server)
                .await;
        }
        let dir = TempDir::new().unwrap();
        let store = saved(&dir, "acme/work", "at-1", 3600);
        let flows = device(&server);
        let route = route(kind, &server.uri());
        let provider =
            routes::build_with_oauth(&route, "m", store.clone(), "acme/work".into(), &flows)
                .unwrap();
        let outcome = step(provider.as_ref(), CallConfig::default()).await;
        assert!(matches!(outcome, StepOutcome::Committed(_)), "{at}");
        let tokens = store.tokens("acme/work").unwrap().unwrap();
        assert_eq!(tokens.access_token, "at-2");
        assert_eq!(tokens.refresh_token, "rt-1", "kept: the server sent none");
    }
}

#[tokio::test]
async fn a_token_near_expiry_is_refreshed_before_the_request() {
    let server = MockServer::start().await;
    token_endpoint(&server, "refresh_token=rt-1", fresh(), 1).await;
    Mock::given(path("/chat/completions"))
        .and(header("authorization", "Bearer at-2"))
        .respond_with(chat())
        .expect(2)
        .mount(&server)
        .await;
    let dir = TempDir::new().unwrap();
    let store = saved(&dir, "acme", "at-1", 30);
    let flows = device(&server);
    let route = route(Kind::OpenAiCompatible, &server.uri());
    for _ in 0..2 {
        let provider =
            routes::build_with_oauth(&route, "m", store.clone(), "acme".into(), &flows).unwrap();
        let outcome = step(provider.as_ref(), CallConfig::default()).await;
        assert!(matches!(outcome, StepOutcome::Committed(_)));
    }
}

#[tokio::test]
async fn a_dead_session_names_the_login_to_run() {
    let server = MockServer::start().await;
    let gone = json!({"error": "invalid_grant", "refresh_token": "secret"});
    let gone = ResponseTemplate::new(400).set_body_json(gone);
    token_endpoint(&server, "refresh_token=rt-1", gone, 1).await;
    let dir = TempDir::new().unwrap();
    let store = saved(&dir, "acme", "at-1", -60);
    let flows = device(&server);
    let route = route(Kind::OpenAiCompatible, &server.uri());
    let provider =
        routes::build_with_oauth(&route, "m", store.clone(), "acme".into(), &flows).unwrap();
    let message = failure(step(provider.as_ref(), CallConfig::default()).await);
    assert!(
        message.contains("Acme Code refresh token revoked"),
        "{message}"
    );
    assert!(
        message.contains("rness auth login --provider acme"),
        "{message}"
    );
    assert!(!message.contains("secret"), "{message}");

    store.delete("acme").unwrap();
    let message = failure(step(provider.as_ref(), CallConfig::default()).await);
    assert!(message.contains("no Acme Code credentials"), "{message}");
}

#[tokio::test]
async fn plain_responses_asks_for_reasoning_only_when_chosen() {
    let server = MockServer::start().await;
    Mock::given(path("/v1/responses"))
        .and(header("authorization", "Bearer key-1"))
        .respond_with(responses())
        .expect(2)
        .mount(&server)
        .await;
    let route = route(Kind::OpenAiResponses, &format!("{}/v1/", server.uri()));
    let provider = routes::build_with_api_key(&route, "m", "key-1".into()).unwrap();
    assert!(provider.supports_max_output_tokens());
    let effort = CallConfig {
        reasoning: Some(Reasoning::Effort {
            effort: "high".into(),
        }),
        ..Default::default()
    };
    for config in [CallConfig::default(), effort] {
        let outcome = step(provider.as_ref(), config).await;
        assert!(matches!(outcome, StepOutcome::Committed(_)));
    }
    let bodies = bodies(&server, "/v1/responses").await;
    assert!(bodies[0].get("reasoning").is_none(), "{}", bodies[0]);
    assert!(bodies[0].get("include").is_none());
    assert_eq!(bodies[1]["reasoning"]["effort"], "high");
}

#[tokio::test]
async fn tokens_only_go_where_their_sign_in_belongs() {
    let server = MockServer::start().await;
    let flows = device(&server);
    let check = |kind, url: &str, credential: &str| {
        routes::oauth_flow(&route(kind, url), &flows, credential).map(|flow| flow.id().to_string())
    };
    let secure = "https://api.acme.test/v1";
    for kind in [Kind::OpenAiCompatible, Kind::OpenAiResponses] {
        assert_eq!(check(kind, secure, "acme/work").unwrap(), "acme");
        let error = check(kind, "http://api.acme.test/v1", "acme").unwrap_err();
        assert!(error.contains("https"), "{error}");
        // A subscription token is not for other servers.
        for builtin in ["anthropic", "openai-chatgpt", "github-copilot", "nope"] {
            assert!(check(kind, secure, builtin).is_err(), "{builtin}");
        }
    }
    for (kind, id) in [
        (Kind::Anthropic, "anthropic"),
        (Kind::ChatGptResponses, "openai-chatgpt"),
        (Kind::GitHubCopilot, "github-copilot"),
    ] {
        assert!(check(kind, secure, "acme").is_err());
        assert_eq!(check(kind, secure, "my-own-entry").unwrap(), id);
    }
}
