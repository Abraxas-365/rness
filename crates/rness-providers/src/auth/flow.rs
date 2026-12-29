//! Sign-in flows: what a provider login does ([`LoginFlow`]), how it talks
//! to the person ([`LoginIo`]) and which ones exist ([`LoginFlows`]).
//!
//! A flow only obtains and refreshes tokens. Whoever runs it saves them
//! under [`LoginFlow::id`] (plus the account), the entry providers read.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::{AuthError, CredentialStore, Tokens};

/// How long a browser sign-in waits for the redirect.
pub(crate) const BROWSER_WAIT: Duration = Duration::from_secs(600);

/// Something the person has to see during a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginEvent<'a> {
    /// Sign in at `url`; the flow continues when the browser comes back.
    OpenUrl { url: &'a str },
    /// Open `url` in any browser; what it shows is then asked with a prompt.
    ShowUrl { url: &'a str },
    /// Enter `code` at `url`.
    DeviceCode { url: &'a str, code: &'a str },
}

/// A question asked during a sign-in. Any text can be the answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct Prompt<'a> {
    pub message: &'a str,
    /// Suggested answers.
    pub choices: &'a [&'a str],
    /// Why the previous answer to this question was refused.
    pub error: Option<&'a str>,
}

/// The person's side of a sign-in (a terminal, the TUI).
#[async_trait]
pub trait LoginIo: Send + Sync {
    /// Show `event`, opening a browser where that makes sense.
    fn notify(&self, event: LoginEvent<'_>);
    /// Ask and wait. `None` when the person gave no answer (end of input,
    /// dismissed question).
    async fn prompt(&self, prompt: Prompt<'_>) -> Result<Option<String>, AuthError>;
}

/// Answers given before the sign-in starts.
#[derive(Debug, Clone, Default)]
pub struct LoginOptions {
    /// GitHub Enterprise host; empty for github.com. `None` asks.
    pub enterprise: Option<String>,
    /// Paste a code instead of waiting for a local callback.
    pub manual: bool,
}

#[async_trait]
pub trait LoginFlow: Send + Sync {
    /// The credential-store entry its tokens are saved under.
    fn id(&self) -> &str;
    /// Other names the sign-in answers to.
    fn aliases(&self) -> &[&str] {
        &[]
    }
    /// The service, as shown to the person.
    fn label(&self) -> &str;
    /// Refuse options this sign-in has no use for.
    fn check(&self, options: &LoginOptions) -> Result<(), AuthError> {
        refuse_enterprise(options)?;
        refuse_manual(options)
    }
    /// Sign in and return the tokens to store. Dropping the future cancels.
    async fn login(&self, io: &dyn LoginIo, options: &LoginOptions) -> Result<Tokens, AuthError>;
    /// Exchange `old`'s refresh token. Fields the server does not return
    /// may be left empty: the caller keeps the old ones.
    async fn refresh(&self, old: &Tokens) -> Result<Tokens, AuthError>;
    /// Whose account or which plan `tokens` belong to.
    fn describe(&self, _tokens: &Tokens) -> Option<String> {
        None
    }
}

pub(crate) fn refuse_enterprise(options: &LoginOptions) -> Result<(), AuthError> {
    match &options.enterprise {
        Some(domain) if !domain.is_empty() => Err(AuthError::OAuth(
            "--enterprise applies only to --provider github-copilot".into(),
        )),
        _ => Ok(()),
    }
}

pub(crate) fn refuse_manual(options: &LoginOptions) -> Result<(), AuthError> {
    if options.manual {
        return Err(AuthError::OAuth(
            "--manual applies only to --provider anthropic".into(),
        ));
    }
    Ok(())
}

/// Run `flow` and save its tokens for `account` (`None` = the default one).
pub async fn sign_in(
    flow: &dyn LoginFlow,
    io: &dyn LoginIo,
    options: &LoginOptions,
    store: &CredentialStore,
    account: Option<&str>,
) -> Result<Tokens, AuthError> {
    flow.check(options)?;
    let tokens = flow.login(io, options).await?;
    store.save_tokens(
        &CredentialStore::credential_key(flow.id(), account),
        &tokens,
    )?;
    Ok(tokens)
}

/// The sign-ins that can be run, by name.
#[derive(Clone)]
pub struct LoginFlows {
    builtin: Vec<Arc<dyn LoginFlow>>,
    declared: Vec<Arc<super::declared::DeclaredFlow>>,
}

impl Default for LoginFlows {
    fn default() -> Self {
        Self {
            builtin: vec![
                Arc::new(super::AnthropicFlow::default()),
                Arc::new(super::openai::ChatGptFlow::default()),
                Arc::new(super::github_copilot::CopilotFlow::default()),
            ],
            declared: Vec::new(),
        }
    }
}

fn answers_to(flow: &dyn LoginFlow, name: &str) -> bool {
    flow.id() == name || flow.aliases().contains(&name)
}

impl LoginFlows {
    /// Add a sign-in declared in configuration. Several providers may share
    /// one by declaring it identically; a name can mean only one sign-in.
    pub fn declare(&mut self, spec: super::declared::OAuthDeclaration) -> Result<(), String> {
        spec.validate()?;
        if self
            .builtin
            .iter()
            .any(|f| answers_to(f.as_ref(), &spec.id))
        {
            return Err(format!(
                "oauth id '{}' is the name of a built-in sign-in; choose another id",
                spec.id
            ));
        }
        if let Some(same) = self.declared.iter().find(|f| f.id() == spec.id) {
            return if *same.spec() == spec {
                Ok(())
            } else {
                Err(format!("oauth id '{}' is declared twice", spec.id))
            };
        }
        self.declared
            .push(Arc::new(super::declared::DeclaredFlow::new(spec)));
        Ok(())
    }

    /// The sign-in called `name` (id or alias).
    pub fn get(&self, name: &str) -> Option<Arc<dyn LoginFlow>> {
        self.builtin
            .iter()
            .find(|f| answers_to(f.as_ref(), name))
            .cloned()
            .or_else(|| self.declared(name))
    }

    /// The declared sign-in with this id.
    pub fn declared(&self, id: &str) -> Option<Arc<dyn LoginFlow>> {
        let flow = self.declared.iter().find(|f| f.id() == id)?;
        Some(flow.clone())
    }

    pub fn iter(&self) -> impl Iterator<Item = &dyn LoginFlow> {
        self.builtin
            .iter()
            .map(|f| f.as_ref())
            .chain(self.declared.iter().map(|f| f.as_ref() as &dyn LoginFlow))
    }

    /// Ids, for messages: `anthropic, openai-chatgpt, …`.
    pub fn names(&self) -> String {
        self.iter().map(|f| f.id()).collect::<Vec<_>>().join(", ")
    }

    /// The store entries a logout of `name` removes: the one with that exact
    /// name, plus the sign-in it is an alias of. `openai` is only itself: it
    /// is the usual name of a platform API key, unrelated to ChatGPT.
    pub fn logout_entries(&self, name: &str) -> Vec<String> {
        let mut entries = vec![name.to_string()];
        if name != "openai" {
            if let Some(flow) = self.get(name).filter(|f| f.id() != name) {
                entries.push(flow.id().to_string());
            }
        }
        entries
    }
}

/// One answer of a device-flow token poll.
pub(crate) enum Poll<T> {
    Ready(T),
    Pending,
    /// Wait longer between polls, by the interval given or 5 s more.
    SlowDown(Option<u64>),
}

/// Fallback when the device response carries no `expires_in`.
const DEFAULT_DEVICE_TTL_SECS: u64 = 900;

/// Poll a device-flow token endpoint until it answers or the code expires.
/// A failed connection counts as "slow down" (RFC 8628 §3.5).
pub(crate) async fn poll_device<T, F, Fut>(
    interval_secs: u64,
    expires_in_secs: u64,
    margin: Duration,
    mut poll: F,
) -> Result<T, AuthError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Poll<T>, AuthError>>,
{
    let ttl = if expires_in_secs > 0 {
        expires_in_secs
    } else {
        DEFAULT_DEVICE_TTL_SECS
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(ttl);
    let mut wait = Duration::from_secs(interval_secs.max(1));
    loop {
        tokio::time::sleep(wait + margin).await;
        if tokio::time::Instant::now() >= deadline {
            return Err(AuthError::OAuth(
                "device code expired before it was approved; run the login again".into(),
            ));
        }
        match poll().await {
            Ok(Poll::Ready(value)) => return Ok(value),
            Ok(Poll::Pending) => {}
            Ok(Poll::SlowDown(Some(secs))) if secs > 0 => wait = Duration::from_secs(secs),
            Ok(Poll::SlowDown(_)) | Err(AuthError::Transport(_)) => wait += Duration::from_secs(5),
            Err(e) => return Err(e),
        }
    }
}

/// Is `url` safe to send codes and tokens to, or to open in a browser:
/// HTTPS, or HTTP to this machine?
pub(crate) fn is_secure_url(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => is_loopback(&url),
        _ => false,
    }
}

pub(crate) fn is_loopback(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records what was shown and answers prompts from a list.
    #[derive(Default)]
    pub(crate) struct FakeIo {
        pub shown: Mutex<Vec<String>>,
        pub errors: Mutex<Vec<String>>,
        #[allow(clippy::type_complexity)]
        pub answer: Option<Box<dyn Fn(&FakeIo) -> Option<String> + Send + Sync>>,
    }

    #[async_trait]
    impl LoginIo for FakeIo {
        fn notify(&self, event: LoginEvent<'_>) {
            self.shown.lock().unwrap().push(match event {
                LoginEvent::OpenUrl { url } | LoginEvent::ShowUrl { url } => url.to_string(),
                LoginEvent::DeviceCode { url, code } => format!("{url} {code}"),
            });
        }
        async fn prompt(&self, prompt: Prompt<'_>) -> Result<Option<String>, AuthError> {
            if let Some(error) = prompt.error {
                self.errors.lock().unwrap().push(error.to_string());
            }
            Ok(self.answer.as_ref().and_then(|answer| answer(self)))
        }
    }

    #[test]
    fn every_sign_in_name_saves_where_the_provider_reads() {
        let flows = LoginFlows::default();
        let id = |name: &str| flows.get(name).map(|f| f.id().to_string());
        for name in ["openai-chatgpt", "chatgpt", "openai"] {
            assert_eq!(id(name).as_deref(), Some("openai-chatgpt"), "{name}");
        }
        for name in ["github-copilot", "copilot"] {
            assert_eq!(id(name).as_deref(), Some("github-copilot"), "{name}");
        }
        assert_eq!(id("anthropic").as_deref(), Some("anthropic"));
        assert_eq!(id("openrouter"), None);
        assert_eq!(flows.names(), "anthropic, openai-chatgpt, github-copilot");
    }

    #[test]
    fn logout_follows_aliases_but_keeps_openai_api_keys_apart() {
        let flows = LoginFlows::default();
        for (name, entries) in [
            ("chatgpt", vec!["chatgpt", "openai-chatgpt"]),
            ("copilot", vec!["copilot", "github-copilot"]),
            ("openai-chatgpt", vec!["openai-chatgpt"]),
            ("openai", vec!["openai"]),
            ("router", vec!["router"]),
        ] {
            assert_eq!(flows.logout_entries(name), entries, "{name}");
        }
    }

    #[test]
    fn options_are_refused_where_they_mean_nothing() {
        let flows = LoginFlows::default();
        let check = |name: &str, options: &LoginOptions| flows.get(name).unwrap().check(options);
        let manual = LoginOptions {
            manual: true,
            ..Default::default()
        };
        let enterprise = LoginOptions {
            enterprise: Some("corp.ghe.com".into()),
            ..Default::default()
        };
        assert!(check("anthropic", &manual).is_ok());
        assert!(check("openai-chatgpt", &manual).is_err());
        assert!(check("github-copilot", &manual).is_err());
        assert!(check("github-copilot", &enterprise).is_ok());
        assert!(check("anthropic", &enterprise).is_err());
        assert!(check("openai-chatgpt", &enterprise).is_err());
    }

    #[test]
    fn only_https_or_this_machine_is_secure() {
        for good in [
            "https://a.b/c",
            "http://127.0.0.1:1/x",
            "http://localhost/x",
        ] {
            assert!(is_secure_url(good), "{good}");
        }
        for bad in [
            "http://a.b/c",
            "ftp://a",
            "file:///x",
            "https://u:p@a.b",
            "x",
        ] {
            assert!(!is_secure_url(bad), "{bad}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn device_polling_slows_down_and_expires() {
        let mut answers = vec![
            Poll::Ready("token"),
            Poll::SlowDown(None),
            Poll::SlowDown(Some(7)),
            Poll::Pending,
        ];
        let started = tokio::time::Instant::now();
        let token = poll_device(5, 60, Duration::ZERO, || {
            let answer = answers.pop().unwrap();
            async move { Ok(answer) }
        })
        .await
        .unwrap();
        assert_eq!(token, "token");
        // 5, then 5 again, then 7, then 7 + 5.
        assert_eq!(started.elapsed().as_secs(), 5 + 5 + 7 + 12);

        let error = poll_device::<(), _, _>(5, 12, Duration::ZERO, || async { Ok(Poll::Pending) })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("expired"), "{error}");
    }
}
