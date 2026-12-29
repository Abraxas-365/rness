//! Exercise configured authentication against real local HTTP sockets.
use rness_engine::{
    session::projection::ModelContext,
    turn::provider::{Provider, StepRequest},
};
use rness_providers::{
    auth::{CredentialStore, Tokens},
    routes::{self, Kind, Route, Selection},
};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn custom_headers() -> rness_providers::headers::ProviderHeaders {
    rness_providers::headers::ProviderHeaders::new(
        &[
            ("X-Tenant".into(), "tenant-secret".into()),
            ("X-Title".into(), "My App".into()),
        ]
        .into(),
    )
    .unwrap()
}

#[tokio::test]
async fn body_inactivity_timeout_is_explicit_and_retryable() {
    use rness_engine::turn::provider::StepOutcome;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for kind in [
        Kind::Anthropic,
        Kind::OpenAiCompatible,
        Kind::ChatGptResponses,
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 8192];
            assert!(
                socket.read(&mut request).await.unwrap() > 0,
                "client closed before sending a request"
            );
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: connected\n\n").await.unwrap();
            std::future::pending::<()>().await;
        });
        let route = Route {
            kind,
            base_url: Some(url),
            credential: None,
            headers: custom_headers(),
            stream_idle_timeout: Some(std::time::Duration::from_millis(50)),
            prompt_caching: false,
            cache_ttl: routes::CacheTtl::Auto,
            request_compression: Default::default(),
        };
        let dir = tempfile::tempdir().unwrap();
        let provider = if matches!(kind, Kind::ChatGptResponses) {
            let store = CredentialStore::new(dir.path().join("credentials.json"));
            store
                .save_tokens(
                    "qa",
                    &Tokens {
                        access_token: "fake".into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            routes::build_with_oauth(&route, "test", store, "qa".into(), &Default::default())
                .unwrap()
        } else {
            routes::build_with_api_key(&route, "test", "fake".into()).unwrap()
        };
        let context = ModelContext::default();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            provider.step(
                StepRequest {
                    context: &context,
                    system: "",
                    tools: &[],
                    on_delta: None,
                },
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        server.abort();
        let StepOutcome::Failed { error, .. } = outcome else {
            panic!("expected timeout failure")
        };
        assert!(error.retryable);
        assert_eq!(error.code, "TIMEOUT");
        assert!(
            error.message.contains("inactivity timeout"),
            "{}",
            error.message
        );
    }
}

async fn send(provider: &dyn Provider) {
    let context = ModelContext::default();
    let _ = provider
        .step(
            StepRequest {
                context: &context,
                system: "",
                tools: &[],
                on_delta: None,
            },
            &CancellationToken::new(),
        )
        .await;
}

#[tokio::test]
async fn api_keys_use_protocol_specific_headers() {
    for (kind, expected) in [
        (Kind::Anthropic, "x-api-key"),
        (Kind::OpenAiCompatible, "authorization"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        let route = Route {
            kind,
            base_url: Some(server.uri()),
            credential: None,
            headers: custom_headers(),
            stream_idle_timeout: None,
            prompt_caching: false,
            cache_ttl: routes::CacheTtl::Auto,
            request_compression: Default::default(),
        };
        let provider = routes::build_with_api_key(&route, "test", "fake-key".into()).unwrap();
        send(provider.as_ref()).await;
        let requests = server.received_requests().await.unwrap();
        let headers = &requests[0].headers;
        assert_eq!(headers["x-tenant"], "tenant-secret");
        assert_eq!(headers["x-title"], "My App");
        assert_eq!(
            headers.get(expected).unwrap().to_str().unwrap(),
            if expected == "x-api-key" {
                "fake-key"
            } else {
                "Bearer fake-key"
            }
        );
        assert!(!headers.contains_key(if expected == "x-api-key" {
            "authorization"
        } else {
            "x-api-key"
        }));
    }
}

#[tokio::test]
async fn no_auth_means_no_authorization_header() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = CredentialStore::new(dir.path().join("credentials.json"));
    let routes = [(
        "local".into(),
        Route {
            kind: Kind::OpenAiCompatible,
            base_url: Some(server.uri()),
            credential: None,
            headers: custom_headers(),
            stream_idle_timeout: None,
            prompt_caching: false,
            cache_ttl: routes::CacheTtl::Auto,
            request_compression: Default::default(),
        },
    )]
    .into();
    let provider = routes::build(
        &routes,
        &Selection {
            route: "local".into(),
            model: "test".into(),
        },
        store,
    )
    .unwrap();
    send(provider.as_ref()).await;
    assert_eq!(
        server.received_requests().await.unwrap()[0].headers["x-tenant"],
        "tenant-secret"
    );
    assert!(!server.received_requests().await.unwrap()[0]
        .headers
        .contains_key("authorization"));
}

#[tokio::test]
async fn oauth_uses_named_tokens_not_stored_api_keys() {
    for kind in [Kind::Anthropic, Kind::ChatGptResponses] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::new(dir.path().join("credentials.json"));
        let mut tokens = Tokens {
            access_token: "named-token".into(),
            ..Default::default()
        };
        tokens
            .extra
            .insert("accountId".into(), serde_json::json!("named-account"));
        store.save_tokens("custom-login", &tokens).unwrap();
        let route = Route {
            kind,
            base_url: Some(server.uri()),
            credential: None,
            headers: custom_headers(),
            stream_idle_timeout: None,
            prompt_caching: false,
            cache_ttl: routes::CacheTtl::Auto,
            request_compression: Default::default(),
        };
        let provider = routes::build_with_oauth(
            &route,
            "test",
            store,
            "custom-login".into(),
            &Default::default(),
        )
        .unwrap();
        send(provider.as_ref()).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests[0].headers["x-tenant"], "tenant-secret");
        assert_eq!(
            requests[0].headers.get("authorization").unwrap(),
            "Bearer named-token"
        );
        assert!(!requests[0].headers.contains_key("x-api-key"));
        if matches!(route.kind, Kind::ChatGptResponses) {
            assert_eq!(
                requests[0].headers.get("chatgpt-account-id").unwrap(),
                "named-account"
            );
        }
    }
}

#[tokio::test]
async fn custom_headers_follow_same_origin_redirects_only() {
    for same_origin in [false, true] {
        let server = MockServer::start().await;
        let other = MockServer::start().await;
        let target = if same_origin { &server } else { &other };
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/redirected", target.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(wiremock::matchers::path("/redirected"))
            .and(wiremock::matchers::header("x-tenant", "tenant-secret"))
            .respond_with(ResponseTemplate::new(400))
            .expect(if same_origin { 1 } else { 0 })
            .mount(target)
            .await;
        let provider = rness_providers::openai::OpenAiProvider::new("key", "model")
            .with_base_url(server.uri())
            .with_headers(
                rness_providers::headers::ProviderHeaders::new(
                    &[
                        ("X-Tenant".into(), "tenant-secret".into()),
                        ("Referer".into(), "https://my-app.example".into()),
                    ]
                    .into(),
                )
                .unwrap(),
            )
            .unwrap();
        send(&provider).await;
        for request in server.received_requests().await.unwrap() {
            assert_eq!(request.headers["referer"], "https://my-app.example");
        }
        if !same_origin {
            assert!(other.received_requests().await.unwrap().is_empty());
        }
    }
}
