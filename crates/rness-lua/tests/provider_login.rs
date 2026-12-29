//! `/login` and `/logout` from a session, with the default flavor's plugin:
//! a sign-in declared in init.lua runs to the end, the VM keeps serving
//! while it waits, cancelling ends it, and questions go to the overlay.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
use rness_engine::inbox::Disposition;
use rness_engine::questions::{Answer, Answers, Questions};
use rness_engine::service::{FrameEv, SessionService};
use rness_engine::session::branch::SessionStore;
use rness_engine::tools::ToolRegistry;
use rness_engine::turn::provider::{Provider, StepOutcome, StepRequest};
use rness_engine::turn::TurnConfig;
use rness_kernel::EventBus;
use rness_providers::auth::{CredentialStore, Tokens};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct Silent;

#[async_trait]
impl Provider for Silent {
    fn model(&self) -> &str {
        "fake-1"
    }
    async fn step(&self, _: StepRequest<'_>, _: &CancellationToken) -> StepOutcome {
        StepOutcome::Cancelled { partial: vec![] }
    }
}

/// Whether the person has approved the device code.
type Approved = Arc<Mutex<bool>>;

async fn token(State(approved): State<Approved>) -> (StatusCode, Json<Value>) {
    if *approved.lock().unwrap() {
        let tokens = json!({"access_token": "at-1", "refresh_token": "rt-1"});
        (StatusCode::OK, Json(tokens))
    } else {
        let pending = json!({"error": "authorization_pending"});
        (StatusCode::BAD_REQUEST, Json(pending))
    }
}

async fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(value) = check() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out");
}

#[tokio::test(flavor = "multi_thread")]
async fn slash_login_signs_in_and_out() {
    let approved = Approved::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/device",
            post(|| async {
                Json(json!({
                    "device_code": "d", "user_code": "WXYZ-99", "interval": 1,
                    "verification_uri": "https://acme.test/device",
                }))
            }),
        )
        .route("/token", post(token))
        .with_state(approved.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    // The Lua API uses the default store: keep it inside the test.
    std::env::set_var("RNESS_HOME", dir.path());
    let store = CredentialStore::new(CredentialStore::default_path());
    assert!(store.path().starts_with(dir.path()));

    let init = dir.path().join("init.lua");
    std::fs::write(
        &init,
        format!(
            r#"rness.login_ui = {{ open_browser = false }}
            rness.providers.register("acme", {{
              protocol = "openai-chat", base_url = "{base}/v1",
              auth = {{ oauth = {{ label = "Acme Code", flow = "device", client_id = "c",
                device_url = "{base}/device", token_url = "{base}/token" }} }},
            }})"#
        ),
    )
    .unwrap();
    let (host, _) = rness_lua::plugin_host::LuaHost::spawn_from_init(init).unwrap();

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
    let subagents = rness_engine::subagent::SubagentRuntime::new(Arc::clone(&sessions), 3);
    host.install_session(
        Arc::clone(&sessions),
        Arc::new(subagents),
        registry,
        Default::default(),
        tokio::runtime::Handle::current(),
        "test/model".into(),
    )
    .await
    .unwrap();
    let questions = Arc::new(Questions::default());
    host.install_questions(questions.clone()).await.unwrap();
    host.load(
        "login",
        include_str!("../../../flavors/default/plugins/login.lua"),
    )
    .await
    .unwrap();
    let outside = host
        .load("bad", r#"rness.auth.login("acme", { session = "x" })"#)
        .await
        .unwrap_err();
    assert!(outside.contains("only inside a command"), "{outside}");

    let id = sessions.create(None).unwrap();
    let run = |input: &str| {
        let (sessions, id, input) = (sessions.clone(), id.clone(), input.to_string());
        tokio::task::spawn_blocking(move || {
            let prepared = sessions.prepare_command(&id, &input).unwrap().unwrap();
            match prepared.execute(&sessions) {
                Ok(Disposition::Command(result)) => Ok(result.message),
                Ok(_) => panic!("command"),
                Err(error) => Err(error.to_string()),
            }
        })
    };
    let notice = |text: &'static str| {
        let notices = notices.clone();
        wait_for(move || {
            let mut notices = notices.lock().unwrap();
            let at = notices.iter().position(|n| n.contains(text))?;
            Some(notices.remove(at))
        })
    };

    let listing = run("/login").await.unwrap().unwrap();
    assert!(
        listing.contains("anthropic  Claude  → /login anthropic"),
        "{listing}"
    );
    assert!(
        listing.contains("acme  Acme Code  → /login acme"),
        "{listing}"
    );

    // The code is shown while the command waits, and the VM still answers.
    let login = run("/login acme work");
    let shown = notice("WXYZ-99").await;
    assert!(shown.contains("https://acme.test/device"), "{shown}");
    let quick = tokio::time::timeout(Duration::from_secs(1), host.tool_specs()).await;
    assert!(quick.is_ok(), "the VM is blocked by the sign-in");
    assert!(!login.is_finished());
    *approved.lock().unwrap() = true;
    let message = login.await.unwrap().unwrap();
    assert_eq!(message, "Signed in to Acme Code (account work).");
    assert_eq!(
        store.tokens("acme/work").unwrap().unwrap().access_token,
        "at-1"
    );
    let listing = run("/login").await.unwrap().unwrap();
    assert!(
        listing.contains("acme  Acme Code  account work"),
        "{listing}"
    );
    assert!(!listing.contains("at-1"));

    // Ctrl-C ends the wait and saves nothing.
    *approved.lock().unwrap() = false;
    let login = run("/login acme");
    notice("WXYZ-99").await;
    sessions.cancel(&id);
    let error = login.await.unwrap().unwrap_err();
    assert!(error.contains("cancel"), "{error}");
    assert!(store.tokens("acme").unwrap().is_none());

    // Copilot asks where the account is; without an overlay it says so.
    let error = run("/login copilot").await.unwrap().unwrap_err();
    assert!(
        error.contains("rness auth login --provider github-copilot"),
        "{error}"
    );
    questions.set_available(true);
    let answer = |selected: &[&str], custom: Option<&str>| {
        let selected = selected.iter().map(|s| s.to_string()).collect();
        let custom = custom.map(String::from);
        let questions = questions.clone();
        async move {
            let asked = wait_for(|| questions.pending().pop()).await;
            let answers = vec![Answer {
                id: asked.questions[0].id.clone(),
                selected,
                custom,
                edited_markdown: None,
            }];
            questions
                .resolve(&asked.session, &asked.call, Answers { answers })
                .unwrap();
            asked.questions[0].clone()
        }
    };
    let login = run("/login copilot");
    let asked = answer(&[], Some("not a host/")).await;
    assert_eq!(asked.options[0].label, "github.com");
    let error = login.await.unwrap().unwrap_err();
    assert!(
        error.contains("invalid GitHub Enterprise domain"),
        "{error}"
    );
    let login = run("/login copilot");
    let asked = wait_for(|| questions.pending().pop()).await;
    assert!(questions.dismiss(&asked.session, &asked.call));
    let error = login.await.unwrap().unwrap_err();
    assert!(error.contains("sign-in cancelled"), "{error}");

    // The manual sign-in asks again, saying why, until the code fits.
    let login = run("/login anthropic --manual");
    notice("code=true").await;
    answer(&[], Some("half-a-code")).await;
    let again = answer(&[], Some("x#other")).await;
    assert!(
        again.question.contains("copy it with the part after #"),
        "{again:?}"
    );
    let again = wait_for(|| questions.pending().pop()).await;
    assert!(again.questions[0].question.contains("another sign-in"));
    sessions.cancel(&id);
    login.await.unwrap().unwrap_err();
    wait_for(|| questions.pending().is_empty().then_some(())).await;

    for (input, why) in [
        ("/login nope", "no sign-in 'nope'"),
        ("/login acme --manual", "--manual applies only"),
        ("/login acme a/b", "must not contain '/'"),
        ("/login a b c", "Usage: /login"),
        ("/logout", "Usage: /logout"),
    ] {
        let error = run(input).await.unwrap().unwrap_err();
        assert!(error.contains(why), "{input}: {error}");
    }

    // Signing out leaves an API key of the same name alone.
    let tokens = Tokens {
        access_token: "at".into(),
        ..Default::default()
    };
    store.save_tokens("anthropic", &tokens).unwrap();
    store.save_api_key("anthropic", "sk").unwrap();
    let message = run("/logout anthropic").await.unwrap().unwrap();
    assert_eq!(message, "Signed out of anthropic.");
    assert_eq!(store.api_key("anthropic").unwrap().unwrap(), "sk");
    // `openai` names the platform API key entry, not the ChatGPT sign-in.
    store.save_tokens("openai-chatgpt", &tokens).unwrap();
    let message = run("/logout openai").await.unwrap().unwrap();
    assert_eq!(message, "No stored sign-in for openai.");
    assert!(store.tokens("openai-chatgpt").unwrap().is_some());
    let message = run("/logout chatgpt").await.unwrap().unwrap();
    assert_eq!(message, "Signed out of chatgpt.");
    assert!(store.tokens("openai-chatgpt").unwrap().is_none());
    let message = run("/logout acme work").await.unwrap().unwrap();
    assert_eq!(message, "Signed out of acme (account work).");
    let message = run("/logout acme").await.unwrap().unwrap();
    assert_eq!(message, "No stored sign-in for acme.");
}
