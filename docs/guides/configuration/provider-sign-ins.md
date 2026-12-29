# Add a provider sign-in

Outcome: `rness auth login --provider acme` and `/login acme` sign you in to a service that rness does not know, and its models use the resulting tokens.

This guide is about signing in with an account (OAuth). If the service gives you an API key, you do not need any of it: use `auth = { env = "ACME_API_KEY" }` or `rness auth set-key`, as described in the [provider reference](../../reference/configuration/providers.md).

## Choose the way

| The service has | What to write |
| --- | --- |
| Standard OAuth for public clients, and an OpenAI-compatible API | [A declaration in Lua](#declare-it-in-lua). No recompiling |
| Its own sign-in steps, a client secret, a token that must be exchanged for another one, or its own API format | [A sign-in in Rust](#write-it-in-rust) |

"Standard OAuth" here means one of two flows:

- **`device`**: rness shows a code, and you enter it on a web page from any device. It also works over SSH.
- **`pkce`**: the browser opens, and the service redirects back to this machine.

Only declarative data goes in Lua. rness obtains, stores and refreshes the tokens, and Lua code never sees them.

## Declare it in Lua

### 1. Collect the details

From the service's OAuth documentation you need a public client ID registered for your application, the token endpoint, the scopes, and:

- for `device`, the device authorization endpoint;
- for `pkce`, the authorization endpoint and the redirect address you registered, which must be on `127.0.0.1` or `localhost`.

Many services return a refresh token only if you ask for a scope such as `offline_access`. Without one you have to sign in again whenever the token expires.

### 2. Register the provider

Add it to `~/.rness/init.lua` or a module it loads with `require`. Providers can only be registered at startup, so this does not work from a plugin.

With a device code:

```lua
rness.providers.register("acme", {
  protocol = "openai-chat", -- or "openai-responses"
  base_url = "https://api.acme.example/v1",
  auth = { oauth = {
    label = "Acme Code",
    flow = "device",
    client_id = "YOUR_CLIENT_ID",
    scope = "chat offline_access",
    device_url = "https://auth.acme.example/oauth/device/code",
    token_url = "https://auth.acme.example/oauth/token",
  } },
})
```

With a browser redirect:

```lua
rness.providers.register("acme", {
  protocol = "openai-chat",
  base_url = "https://api.acme.example/v1",
  auth = { oauth = {
    label = "Acme Code",
    flow = "pkce",
    client_id = "YOUR_CLIENT_ID",
    scope = "chat offline_access",
    authorize_url = "https://auth.acme.example/oauth/authorize",
    token_url = "https://auth.acme.example/oauth/token",
    redirect_uri = "http://127.0.0.1:8765/callback", -- exactly as registered
    authorize_params = { audience = "https://api.acme.example" }, -- if the service asks for it
  } },
})
```

The [field table](../../reference/configuration/providers.md#declaring-an-oauth-sign-in) describes each field and its default.

### 3. Sign in and use it

```sh
rness auth login --provider acme
rness auth status
rness -m acme/MODEL_ID
```

Inside a session, restart rness once so it reads the declaration, then use `/login acme`. `/login` needs the `login` plugin: if your `~/.rness` predates it, copy `flavors/default/plugins/login.lua` to `~/.rness/plugins/` and add `{ name = "login", file = "plugins/login.lua" }` to `rness.plugins.setup`.

Add `--account work` (or `/login acme work`) to keep a second account; see [multiple accounts](../../reference/configuration/providers.md#multiple-accounts-per-provider).

### Share one sign-in between providers

Another provider can use the same tokens by naming the sign-in instead of repeating it:

```lua
rness.providers.register("acme-responses", {
  protocol = "openai-responses",
  base_url = "https://api.acme.example/v1",
  auth = { oauth = "acme" },
})
```

### If it fails

| Message | Cause |
| --- | --- |
| `no OAuth login for 'acme'` | The declaration is not in the configuration rness loaded, or the sign-in has another `id`. The message lists the ones that exist |
| `unknown field …` | A misspelled field, or one that is not supported, such as `client_secret` |
| `oauth id '…' is the name of a built-in sign-in` | Set another `id` |
| `no oauth sign-in 'acme'` | `auth = { oauth = "acme" }` names a sign-in that no provider declares |
| `works with protocols openai-chat and openai-responses only` | The other protocols are tied to their own service's sign-in |
| `cannot listen on localhost:…` | Another program uses the port of `redirect_uri` |
| The browser reports an invalid redirect | `redirect_uri` differs from the registered one; the host, port and path all count |
| `no Acme Code credentials` | You are not signed in, or the token was rejected and there is no refresh token |

## Write it in Rust

A sign-in in Rust comes with the protocol that uses it: `openai-chat` and `openai-responses` accept only declared sign-ins, so that a built-in service's token is never sent to another address. You need to change `rness-providers` and `rness-cli`, and rebuild.

### 1. Implement `LoginFlow`

Create `crates/rness-providers/src/auth/acme.rs` and add `pub mod acme;` to `auth/mod.rs`. This one asks for a code and exchanges it:

```rust
use async_trait::async_trait;
use serde_json::{json, Value};

use super::flow::{LoginEvent, LoginFlow, LoginIo, LoginOptions, Prompt};
use super::{AuthError, Tokens};

/// Sign-in name and credential-store entry.
pub const STORE_KEY: &str = "acme";

pub struct AcmeFlow {
    http: reqwest::Client,
    base_url: String,
}

impl Default for AcmeFlow {
    fn default() -> Self {
        Self {
            http: crate::oauth_http_client(crate::OAUTH_REQUEST_TIMEOUT),
            base_url: "https://auth.acme.example".into(),
        }
    }
}

impl AcmeFlow {
    /// `refused` is the error for a code or token the server rejects.
    async fn exchange(
        &self,
        body: Value,
        refused: fn(String) -> AuthError,
    ) -> Result<Tokens, AuthError> {
        let url = format!("{}/token", self.base_url);
        let response = self.http.post(url).json(&body).send().await?;
        let status = response.status();
        if !status.is_success() {
            // The body may hold secrets: report only the status.
            let error = format!("Acme refused the sign-in (http {})", status.as_u16());
            return Err(match status.as_u16() {
                400 | 401 => refused(error),
                _ => AuthError::OAuth(error),
            });
        }
        let body: Value = response.json().await?;
        let text = |key: &str| body[key].as_str().unwrap_or_default().to_string();
        let access_token = text("access_token");
        if access_token.is_empty() {
            return Err(AuthError::OAuth("Acme sent no access token".into()));
        }
        let lifetime = jiff::SignedDuration::from_secs(body["expires_in"].as_i64().unwrap_or(3600));
        Ok(Tokens {
            access_token,
            refresh_token: text("refresh_token"),
            expires_at: Some((jiff::Timestamp::now() + lifetime).to_string()),
            ..Default::default()
        })
    }
}

#[async_trait]
impl LoginFlow for AcmeFlow {
    fn id(&self) -> &str {
        STORE_KEY
    }
    fn label(&self) -> &str {
        "Acme"
    }
    async fn login(&self, io: &dyn LoginIo, _: &LoginOptions) -> Result<Tokens, AuthError> {
        let url = format!("{}/cli", self.base_url);
        io.notify(LoginEvent::ShowUrl { url: &url });
        let code = io
            .prompt(Prompt {
                message: "Paste the code Acme shows",
                ..Default::default()
            })
            .await?
            .ok_or_else(|| AuthError::OAuth("sign-in cancelled".into()))?;
        self.exchange(json!({ "code": code.trim() }), AuthError::OAuth)
            .await
    }
    async fn refresh(&self, old: &Tokens) -> Result<Tokens, AuthError> {
        let body = json!({ "refresh_token": old.refresh_token });
        self.exchange(body, AuthError::InvalidGrant).await
    }
}
```

What each part must do:

- **`login`** talks to the person only through `io`, never with `println!`. That is what makes the same code work in the terminal and in the session. Use `LoginEvent::OpenUrl` when the browser comes back by itself, `ShowUrl` when the person brings something back, and `DeviceCode` for a code to enter. `prompt` returns `None` when the person cancels.
- **`login` does not save anything.** The caller stores the tokens under `id()` and the account.
- **`refresh`** may leave empty what the server did not return; the old values are kept. Return `AuthError::InvalidGrant` when the refresh token no longer works, so the person is told to sign in again. Do not use it in `login`: its message talks about a revoked token.
- **Errors** reach the screen and the session: never include a token or a response body.
- Optional methods: `aliases` (other names), `describe` (plan or account shown after signing in), and `check`, which by default refuses `--manual` and `--enterprise`.

`flow.rs` also has `poll_device` for device codes and `is_secure_url` for addresses sent by a server. For a browser redirect, use `rness_oauth::callback::Loopback`, as `ChatGptFlow` does; it checks `state` for you.

### 2. Register it

Add `Arc::new(super::acme::AcmeFlow::default())` to `LoginFlows::default` in [`auth/flow.rs`](../../../crates/rness-providers/src/auth/flow.rs). `rness auth login`, `/login` and `/logout` find it there.

### 3. Connect it to a protocol

In [`routes.rs`](../../../crates/rness-providers/src/routes.rs):

1. Add a variant to `Kind` and its name to `Kind::parse`. That name is the `protocol` in Lua.
2. Return `Some(crate::auth::acme::STORE_KEY)` for it in `Kind::builtin_flow`.
3. Handle it in `build`, `build_with_oauth` and `build_with_api_key`; the compiler points to all three. If the service has no API keys, the last one returns an error, as for GitHub Copilot. If the API is OpenAI-compatible, `OpenAiProvider::with_oauth` or `ResponsesProvider::with_oauth` with an `OAuthSource` already sends the token, refreshes it and retries once after a 401. Otherwise write an adapter that calls `OAuthSource::resolve` before each request and `handle_unauthorized` after a 401.

In [`rness-cli/src/main.rs`](../../../crates/rness-cli/src/main.rs), add the variant to `oauth_only` if the service has no API keys. The compiler does not remind you of this one.

### 4. Test it

Test against a local server, never the real service. [`tests/declared_oauth.rs`](../../../crates/rness-providers/tests/declared_oauth.rs) is a model to follow: it covers signing in, a request with the stored token, and refreshing before expiry and after a 401. Then sign in for real once, and add the protocol to the [provider reference](../../reference/configuration/providers.md).

## Related

- [Provider configuration reference](../../reference/configuration/providers.md)
- [The init.lua entry point](init-lua.md)
- [Native extension contracts](../../contributing/native-extensions.md)
