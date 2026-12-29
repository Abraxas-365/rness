//! rness.auth — sign in to model providers from a command.
//!
//!   rness.auth.flows() -> { {id=, label=, signed_in=, accounts={…}}, ... }
//!     every sign-in: the built-in ones and those declared with
//!     `auth = { oauth = { … } }`. `signed_in` is the default account,
//!     `accounts` the named ones.
//!   rness.auth.login(id, {session=ctx.session, account=, enterprise=,
//!     manual=, open_browser=true}) -> {id=, label=, account=, who=}
//!     (commands only; suspends the command, not the VM). Addresses and
//!     codes are shown as notices in `session`, questions in its question
//!     overlay. Without `enterprise` ("" = github.com) Copilot asks.
//!   rness.auth.logout(id, {account=}) -> true|false (forget the tokens)
//!
//! Tokens never reach Lua.

use std::sync::Arc;

use mlua::{Lua, Table};
use rness_engine::questions::{OptionItem, Question, Questions};
use rness_engine::service::SessionService;
use rness_providers::auth::flow::{
    sign_in, LoginEvent, LoginFlow, LoginFlows, LoginIo, LoginOptions, Prompt,
};
use rness_providers::auth::{AuthError, CredentialStore};
use tokio_util::sync::CancellationToken;

use crate::api::session::{command_yield_wrapper, CommandYield};

fn err(e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(e.to_string())
}

fn store() -> CredentialStore {
    CredentialStore::new(CredentialStore::default_path())
}

fn flows(lua: &Lua) -> LoginFlows {
    lua.app_data_ref::<LoginFlows>()
        .map(|flows| flows.clone())
        .unwrap_or_default()
}

fn flow(lua: &Lua, name: &str) -> mlua::Result<Arc<dyn LoginFlow>> {
    let flows = flows(lua);
    flows
        .get(name)
        .ok_or_else(|| err(format!("no sign-in '{name}' ({})", flows.names())))
}

fn account(options: Option<&Table>) -> mlua::Result<Option<String>> {
    let account: Option<String> = match options {
        Some(options) => options.get("account")?,
        None => None,
    };
    if account
        .as_ref()
        .is_some_and(|a| a.trim().is_empty() || a.contains('/'))
    {
        return Err(err("account must be nonempty and must not contain '/'"));
    }
    Ok(account)
}

/// The person's side of a sign-in: notices and the question overlay.
struct SessionIo {
    sessions: Arc<SessionService>,
    session: String,
    questions: Option<Arc<Questions>>,
    cancel: CancellationToken,
    open_browser: bool,
    label: String,
    id: String,
}

impl SessionIo {
    fn show(&self, text: String) {
        let _ = self.sessions.notify(&self.session, &text);
    }
}

#[async_trait::async_trait]
impl LoginIo for SessionIo {
    fn notify(&self, event: LoginEvent<'_>) {
        let label = &self.label;
        let (url, text) = match event {
            LoginEvent::OpenUrl { url } => (
                Some(url),
                format!(
                    "Signing in to {label}. If the browser didn't open, visit:\n\n{url}\n\n\
                     Waiting for authorization… (the browser must run on this machine)"
                ),
            ),
            LoginEvent::ShowUrl { url } => (
                None,
                format!("Open this address in any browser and sign in to {label}:\n\n{url}"),
            ),
            LoginEvent::DeviceCode { url, code } => (
                Some(url),
                format!(
                    "Signing in to {label}. Open {url} and enter the code:\n\n{code}\n\n\
                     Waiting for authorization…"
                ),
            ),
        };
        self.show(text);
        if let Some(url) = url.filter(|_| self.open_browser) {
            let _ = open::that_detached(url);
        }
    }

    async fn prompt(&self, prompt: Prompt<'_>) -> Result<Option<String>, AuthError> {
        let question = Question {
            id: "answer".into(),
            question: match prompt.error {
                Some(why) => format!("{why}\n\n{}", prompt.message),
                None => prompt.message.into(),
            },
            markdown: None,
            plan_review: None,
            header: format!("Sign in to {}", self.label),
            options: prompt
                .choices
                .iter()
                .map(|label| OptionItem {
                    label: label.to_string(),
                    description: String::new(),
                })
                .collect(),
            multi_select: false,
        };
        let Some(questions) = self.questions.as_ref().filter(|q| q.is_available()) else {
            return Err(AuthError::OAuth(format!(
                "this sign-in has a question and no question overlay is available here; \
                 run `rness auth login --provider {}` in a terminal",
                self.id
            )));
        };
        let answer = questions
            .ask_one(&self.session, question, &self.cancel)
            .await
            .map_err(AuthError::OAuth)?;
        Ok(answer.and_then(|answer| {
            answer
                .custom
                .filter(|text| !text.trim().is_empty())
                .or_else(|| answer.selected.into_iter().next())
        }))
    }
}

pub fn install(lua: &Lua, rness: &Table, sessions: Arc<SessionService>) -> mlua::Result<()> {
    let auth = lua.create_table()?;
    auth.set(
        "flows",
        lua.create_function(|lua, ()| {
            let store = store();
            let out = lua.create_table()?;
            for flow in flows(lua).iter() {
                let mut signed_in = false;
                let accounts = lua.create_table()?;
                for account in store.accounts(flow.id()).map_err(err)? {
                    let key = CredentialStore::credential_key(flow.id(), account.as_deref());
                    let tokens = store.tokens(&key).map_err(err)?;
                    if tokens.is_none_or(|t| t.access_token.is_empty()) {
                        continue;
                    }
                    match account {
                        Some(account) => accounts.push(account)?,
                        None => signed_in = true,
                    }
                }
                let entry = lua.create_table()?;
                entry.set("id", flow.id())?;
                entry.set("label", flow.label())?;
                entry.set("signed_in", signed_in)?;
                entry.set("accounts", accounts)?;
                out.push(entry)?;
            }
            Ok(out)
        })?,
    )?;

    let prepare = lua.create_function(move |lua, (name, options): (String, Table)| {
        let flow = flow(lua, &name)?;
        let account = account(Some(&options))?;
        let login = LoginOptions {
            enterprise: options.get("enterprise")?,
            manual: options.get::<Option<bool>>("manual")?.unwrap_or(false),
        };
        flow.check(&login).map_err(err)?;
        if lua
            .app_data_ref::<rness_engine::service::CommandPermit>()
            .is_none()
        {
            return Err(err("rness.auth.login runs only inside a command"));
        }
        let cancel = lua
            .app_data_ref::<CancellationToken>()
            .map(|cancel| cancel.clone())
            .unwrap_or_default();
        let io = SessionIo {
            sessions: Arc::clone(&sessions),
            session: options.get("session")?,
            questions: lua.app_data_ref::<Arc<Questions>>().map(|q| q.clone()),
            cancel: cancel.clone(),
            open_browser: options.get::<Option<bool>>("open_browser")?.unwrap_or(true),
            label: flow.label().to_string(),
            id: flow.id().to_string(),
        };
        Ok(CommandYield(Box::pin(async move {
            let store = store();
            let tokens = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err("sign-in cancelled".to_string()),
                tokens = sign_in(flow.as_ref(), &io, &login, &store, account.as_deref()) => {
                    tokens.map_err(|e| e.to_string())?
                }
            };
            // Absent fields are left out: a JSON null is not nil in Lua.
            let mut result = serde_json::json!({ "id": flow.id(), "label": flow.label() });
            for (key, value) in [("account", account), ("who", flow.describe(&tokens))] {
                if let Some(value) = value {
                    result[key] = value.into();
                }
            }
            Ok(result)
        })))
    })?;
    auth.set("login", command_yield_wrapper(lua, prepare)?)?;

    auth.set(
        "logout",
        lua.create_function(|lua, (name, options): (String, Option<Table>)| {
            flow(lua, &name)?;
            let account = account(options.as_ref())?;
            let store = store();
            let mut removed = false;
            for entry in flows(lua).logout_entries(&name) {
                let key = CredentialStore::credential_key(&entry, account.as_deref());
                removed |= store.delete_tokens(&key).map_err(err)?;
            }
            Ok(removed)
        })?,
    )?;
    rness.set("auth", auth)?;
    Ok(())
}
