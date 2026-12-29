# Provider configuration reference

A provider declaration names a connection: wire protocol, endpoint, and authentication. It does not select a model.

```lua
rness.providers.register("router", {
  protocol = "openai-chat",
  base_url = "https://openrouter.ai/api/v1",
  auth = { env = "OPENROUTER_API_KEY" },
  headers = {
    ["HTTP-Referer"] = "https://my-app.example",
    ["X-Title"] = "My App",
  },
})
```

## Fields

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| Name argument | string | Yes | Nonempty connection name; cannot contain `/` |
| `protocol` | string | Yes | `openai-chat`, `openai-responses`, `anthropic`, `chatgpt-responses`, or `github-copilot` |
| `base_url` | string | Yes | HTTP(S) endpoint base appropriate to the adapter |
| `auth` | boolean or table | Yes | Explicit authentication strategy below |
| `headers` | table of string names to string values | No | Additional provider request headers; defaults to `{}` |

Duplicate startup provider names fail. Unknown top-level declaration fields fail. User declarations can replace built-in connection names when the CLI assembles its route table.

## Custom headers

`headers` applies to every model on the connection, across all protocols.
It is sent on inference requests (including retries) and supported file upload,
metadata lookup, and deletion requests. It is **not** sent to OAuth login or
refresh endpoints. File caches and quota cleanup are isolated by header values,
so different tenant headers do not share upstream file IDs.

Names must be valid HTTP header names; they are case-insensitive, and declarations
such as `X-Tenant` plus `x-tenant` are rejected. Values must be strings of at most
8192 bytes without control characters (including tabs and newlines). Invalid or
reserved headers fail CLI startup, even for connections not currently selected.

Authentication, transport, and adapter-managed headers are reserved:

- `authorization`, `proxy-authorization`, `x-api-key`, `cookie`, `host`
- `content-length`, `content-type`, `content-encoding`, `transfer-encoding`,
  `connection`, `keep-alive`, `te`, `trailer`, `upgrade`, `expect`
- `accept`, `accept-encoding`, `user-agent`
- `anthropic-version`, `anthropic-beta`, `anthropic-dangerous-direct-browser-access`, `x-app`
- `openai-beta`, `originator`, `chatgpt-account-id`
- `openai-intent`, `x-github-api-version`, `x-initiator`, `x-interaction-type`,
  `copilot-vision-request`

Continue using `auth` for built-in authentication. Treat custom values as secrets:
header diagnostics redact values, but literals remain in your configuration file.
Use HTTPS for sensitive values. With custom headers configured, only same-origin
redirects are followed (same scheme, host, and effective port), preventing their
forwarding to a different server or an HTTP downgrade.

## Authentication

Choose one strategy:

| Declaration | Resolution |
| --- | --- |
| `auth = false` | No authentication; supported for `openai-chat` only |
| `auth = { env = "VARIABLE" }` | Read exactly that nonempty environment variable as an API key |
| `auth = { credential = "entry" }` | Read the API key from exactly that credential-store entry |
| `auth = { oauth = "entry" }` | Use stored OAuth tokens and the adapter's refresh behavior |
| `auth = { oauth = { … } }` | Declare an OAuth sign-in and use its tokens; see [below](#declaring-an-oauth-sign-in) |

Explicit environment and stored-key strategies do not silently fall back to each other. `auth = true` is invalid. The Anthropic, ChatGPT Responses and GitHub Copilot adapters use their own built-in sign-in; `openai-chat` and `openai-responses` use a declared one. ChatGPT Responses and GitHub Copilot require OAuth rather than an API key.

An OpenAI API key and a ChatGPT sign-in are different credentials. A key (`OPENAI_API_KEY`, or `rness auth set-key --provider openai`) goes with `protocol = "openai-chat"` or `"openai-responses"` at `https://api.openai.com/v1`. The ChatGPT subscription (`rness auth login --provider openai-chatgpt`) goes with `protocol = "chatgpt-responses"`. For `auth login`, `chatgpt` and `openai` are accepted as other names for `openai-chatgpt`; `auth logout --provider openai` removes only the stored API key entry.

Example stored-key management:

```sh
rness auth set-key --provider router
rness auth status
```

With no key positional argument, `set-key` reads standard input. Avoid placing keys directly in shell command arguments, where history or process inspection may expose them. Browser login is available through `rness auth login --provider anthropic` and `rness auth login --provider openai-chatgpt`; GitHub Copilot uses the device flow through `rness auth login --provider github-copilot`.

`rness auth login --provider anthropic --manual` signs in without a browser or a local callback (containers, SSH, a supervisor relaying the terminal): it prints the address to open in any browser, then reads one line from standard input, the code Anthropic's page shows after sign-in (`<code>#<state>`). A line that is not this login's code (missing the `#<state>` part, or from another sign-in) is reported and, at a terminal, the next line is read; when standard input is not a terminal (a script or a relay) the login fails with that reason instead. End of input before a code fails and saves nothing.

`rness auth status --json` prints the same status as one JSON object, for scripts: `credentials` (each stored or declared credential: `name`, `api_key` stored, `oauth` null or `{expired, refreshable, subscription}`), `env` (providers declared with `auth = { env = … }`: `provider`, `env`, `set`) and `file`. It never prints a key or token.

A string in `oauth` selects a store entry; it does not define an issuer. To sign in to another service, declare it.

### Signing in from a session

With the default flavor's `login` plugin, `/login` lists the sign-ins, `/login <name> [account]` runs one and `/logout <name> [account]` forgets its tokens. An API key stored under the same name is kept; `rness auth logout` removes the whole entry, key included. Addresses and codes appear as notices, and questions (such as the GitHub Enterprise domain) in the question overlay, which needs the `questions` plugin. The next request uses the new tokens; no restart is needed. `rness.login_ui = { open_browser = false }` only shows the address. API keys are not entered here because the overlay does not hide what you type: use `rness auth set-key`.

Plugins can use `rness.auth.flows()`, `rness.auth.login(id, { session = …, account = … })` (inside a command) and `rness.auth.logout(id, { account = … })`. Tokens are never passed to Lua.

### Declaring an OAuth sign-in

A service with standard OAuth for public clients, whose API is OpenAI-compatible, needs only configuration:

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

After a restart, sign in with `rness auth login --provider acme` or `/login acme`.

| Field | Meaning |
| --- | --- |
| `flow` | `device` (RFC 8628: enter a code in any browser) or `pkce` (browser redirect to this machine) |
| `client_id` | The public client ID the service gave you. Check the service's terms before using another application's |
| `token_url` | Token endpoint, for sign-in and refresh |
| `device_url` | `device` only, required: device authorization endpoint |
| `authorize_url` | `pkce` only, required: authorization endpoint |
| `authorize_params` | `pkce` only: extra query parameters, as a table of strings |
| `redirect_uri` | `pkce` only: the registered loopback redirect. Defaults to `http://127.0.0.1/callback`; without a port, a free one is used |
| `scope` | Space-separated scopes |
| `label` | Service name shown to you; defaults to `id` |
| `id` | Sign-in name and credential-store entry; defaults to the provider name. Providers that repeat the same declaration with the same `id` share one sign-in |

Endpoints and `base_url` must use HTTPS (HTTP is accepted on this machine only). Requests carry the access token as a bearer token. Tokens are refreshed within five minutes of expiry, and once when a request is answered with 401. Unknown fields fail startup, and an `id` cannot be the name of a built-in sign-in.

Client secrets, exchanging the token for an API key, and services with their own API format are not covered: they need a `LoginFlow` or an adapter in `rness-providers`. [Add a provider sign-in](../../guides/configuration/provider-sign-ins.md) walks through both ways, with a browser example and common errors.

## GitHub Copilot

```lua
rness.providers.register("copilot", {
  protocol = "github-copilot",
  base_url = "https://api.githubcopilot.com",
  auth = { oauth = "github-copilot" },
})
```

```sh
rness auth login --provider github-copilot                              # github.com
rness auth login --provider github-copilot --enterprise company.ghe.com # GitHub Enterprise
rness -m copilot/claude-sonnet-4.5
```

Login prints a code to enter at GitHub's device page and checks that the account has Copilot Chat; an account without a seat is refused with the reason. The GitHub token is stored as-is (Copilot accepts it directly; there is no refresh). GitHub reports the account's Copilot API host (individual, business or enterprise) at login and rness uses it instead of `base_url`; set a different `base_url` only to force a proxy.

Copilot serves different models on different APIs. On first use rness reads the account's model list (`GET /models`) and sends each model to the API it supports: Anthropic Messages for Claude, OpenAI Responses for GPT-5-class models, Chat Completions for the rest. If the list is unavailable, the model name decides (`gpt-5`+, `grok-*` and `mai-code-*` use Responses, except `gpt-5-mini`; everything else uses Chat Completions). A model your organization disabled fails with that reason. Requests answering your message are marked user-initiated; tool-loop continuations and compaction are marked agent-initiated, matching how Copilot counts premium requests.

## The credentials file

Stored keys and OAuth tokens live in `~/.rness/credentials.json` (`$RNESS_HOME/credentials.json` when set), mode 0600. Several rness processes can share it safely: every save is a locked read-modify-write (lock file `credentials.json.lock` next to it, which you can ignore in backups) and replaces the file atomically, so concurrent logins and token refreshes neither lose each other's updates nor leave a half-written file. A symlinked `credentials.json` keeps its link.

If the file is ever corrupt (for example hand-edited JSON), commands that only read it fail with `credentials file … is corrupt`. When it is not valid JSON at all (truncated, empty, a syntax error), the next save (`rness auth login`, `set-key`, a token refresh) copies it to `credentials.json.corrupt-<timestamp>` and starts a fresh file. Valid JSON with an unexpected shape (for example written by a newer rness) is never moved or overwritten: saves keep failing with the same error until you fix or delete the file.

## Multiple accounts per provider

A single provider connection can hold more than one stored credential — for example two Anthropic accounts. Credentials are addressed by key in `credentials.json`: the bare entry name (`anthropic`) is the **default account**; a named account uses `entry/account` (`anthropic/work`).

This applies to the `credential` and `oauth` auth strategies. `env`-based auth reads a single environment variable and has no account concept; switching accounts on an `env` connection means changing the variable's value yourself.

### Storing keys for named accounts

```sh
rness auth set-key --provider anthropic sk-ant-default-key
rness auth set-key --provider anthropic --account work sk-ant-work-key
rness auth login --provider anthropic --account personal
```

`--account` is accepted by `set-key`, `login`, and `logout`. Omitting it addresses the default (bare) entry, unchanged from prior behavior. `rness auth status` lists every stored account per provider.

### Selecting an account

```sh
rness --account work -m anthropic/claude-sonnet-4.5 -p "hello"
```

`--account` is a top-level CLI flag, independent of `--model`/`--provider`. It applies to whichever connection the request selects; a connection without a matching stored credential for that account name fails with a clear error at request time, not at startup.

### Declaring a default account

```lua
rness.providers.register("anthropic", {
  protocol = "anthropic", base_url = "https://api.anthropic.com",
  auth = { credential = "anthropic" },
})
rness.providers.set_default_account("anthropic", "work")
```

`set_default_account` must follow `register` for the same connection name and only accepts a bare account name (no `/`). It is a startup-only declaration, like other `rness.providers.*` calls; changing it requires a restart.

### Resolution order

For each request, the account actually used is:

1. `--account NAME` on the command line, if supplied.
2. `default_account` from the connection's registration, if declared.
3. The default (bare) stored entry, if it has a credential.
4. The first account with a stored credential for that connection, in ascending name order (the default account, if any, still sorts first).

Step 4 means a provider connection with only named accounts and no bare entry still works without `--account` or `default_account` — rness uses whichever account was stored, rather than failing because the unnamed slot is empty. When no credential exists under any account, the error names the connection and points at `rness auth set-key`.

## Endpoint validation

URLs must parse with a host and use HTTP or HTTPS. Usernames, passwords, query strings, and fragments are rejected. Include required adapter prefixes such as `/v1` for an OpenAI-compatible endpoint. A syntactically valid URL does not prove protocol compatibility.

Prefer HTTPS for remote endpoints. Plain HTTP is useful for local development but does not protect transmitted credentials or prompts.

## Model IDs

A profile stores the connection and model ID separately:

```lua
rness.profiles.declare("router-sonnet", {
  provider = "router",
  model = "anthropic/claude-sonnet-4.5",
})
```

The model ID is opaque to selection parsing. This example must be replaced if your endpoint offers a different ID. In combined CLI syntax, only the first slash separates the connection:

```sh
rness --model router/anthropic/claude-sonnet-4.5
rness --provider router --model anthropic/claude-sonnet-4.5
```

These selections identify the same connection/model pair. The `router/` prefix is rness's connection namespace, not part of the upstream model ID.

## Legacy CLI routes

`--route 'name=url[,credential|,none]'` declares an OpenAI-compatible connection for that invocation. A CLI route overrides the same-name startup connection and removes its explicit startup auth strategy and custom headers. Prefer `init.lua` declarations for reusable configuration with unambiguous authentication.

## Stream inactivity watchdog

The default deadline is **five minutes (300000 ms)**, matching DSH's DeepSeek
adapter. Configure a connection in `~/.rness/init.lua`, then restart rness:

```lua
-- Five minutes without a stream event or complete SSE comment.
rness.providers.set_stream_idle_timeout("anthropic", 300000)
rness.providers.set_stream_idle_timeout("router", 60000)
-- Zero disables it; omitting the declaration keeps the five-minute default.
rness.providers.set_stream_idle_timeout("deepseek", 0)
```

The first argument is the connection name, not the model ID. It supports built-in,
Lua-registered and CLI-declared connections. Unknown names fail startup. The last
setting for a name wins; values must be integer milliseconds from 0 through
2147483647. This is a startup declaration, not a dynamically unloadable plugin
setting. It affects every model on the connection, including headless/server use.

### What resets the deadline?

All three HTTP adapters (Anthropic, OpenAI chat-compatible, ChatGPT Responses)
use an explicit iterator watchdog. Each pull has a fresh deadline; complete SSE
comment lines reset it while waiting. Fragmentary bytes do not count as progress.
Time spent processing a returned event is excluded. This is **not** a total turn
or generation duration limit: a healthy stream can run indefinitely. Once the
first event has arrived, keepalives can keep it alive even without tokens.
Before the first event, keepalives extend the deadline only up to twice the
timeout or 15 minutes from the start of the stream, whichever is longer, so a
stream of nothing but comments eventually fails with a retryable timeout
instead of hanging. A timeout of `0` disables both limits. Waiting for initial
HTTP response headers also has the configured deadline.

The 15-minute floor exists because some gateways send only SSE comment
keep-alives while a reasoning model thinks before its first token (for
example OpenRouter's `: OPENROUTER PROCESSING`), which can take minutes. To
tune it for a connection, set its idle timeout: the first-event limit is
`max(2 × timeout, 15 min)`, so a timeout above 7.5 minutes raises it
(`set_stream_idle_timeout("router", 1200000)` allows 40 minutes), and `0`
removes it:

```lua
-- "router" points at OpenRouter: up to 40 min of keep-alives before the
-- first token, 20 min without an event or keep-alive after it.
rness.providers.set_stream_idle_timeout("router", 1200000)
```

Establishing the connection (TCP and TLS) has its own bound: 10 seconds, or half
the idle deadline when that is shorter. A host that never answers fails with a
retryable `TIMEOUT: connect timeout to <host>` instead of waiting out the idle
deadline. OAuth token requests (login, refresh) use the 10-second connect
bound too, and a 30-second limit on the whole request, so a stalled token
endpoint fails the refresh instead of holding the cross-process refresh lock.

Like DSH, this is not a timeout for AskUser, approval, or tool execution. OAuth
credential acquisition uses its own transport and is not covered by this setting.
Timeout failures are retryable; Ctrl+C remains cancellation. Partial failed output
is never committed as a successful assistant message.

## Request compression

Agent requests resend the whole conversation on every step, so a long session
uploads hundreds of KB to a few MB per step. For `anthropic` connections rness
gzip-compresses request bodies of 4096 bytes or more (fast level; transcript
JSON typically shrinks about 6×) and sends them with `Content-Encoding: gzip`.
The server decodes the body before anything else, so token counts and prompt
caching are unchanged. The gain is upload time before the model can start: large
on slow or mobile uplinks, small on fast fibre.

```lua
-- Default: gzip only toward https://api.anthropic.com with no HTTPS proxy.
rness.providers.set_request_compression("anthropic", "auto")
-- An Anthropic-wire gateway known to decode gzip bodies.
rness.providers.set_request_compression("my-gateway", "gzip")
-- Never compress.
rness.providers.set_request_compression("anthropic", "off")
```

| Mode | Behavior |
| --- | --- |
| `auto` (default) | Compress only when `base_url` is `https://api.anthropic.com` and none of `HTTPS_PROXY`, `https_proxy`, `ALL_PROXY`, `all_proxy` is set |
| `gzip` | Compress for any endpoint of this connection |
| `off` | Always send plain JSON |

If the endpoint rejects a compressed body (HTTP 415, or HTTP 400 saying the
body is not valid JSON or naming the content encoding), rness resends that
request uncompressed and stops compressing for that connection until restart.
Other errors are reported as usual and are not resent. OpenAI-compatible and
ChatGPT connections always send plain JSON, and the setting is ignored for them.
Like the other `rness.providers.set_*` calls, this is a startup declaration:
unknown connection names fail startup.

## Failures and recovery

Each failed provider attempt remains in durable session history. The TUI shows
its model, attempt number (reset after a committed model response), and cause.
History updates are published after each failure, not only when the turn ends.
The current engine default allows two automatic retries (three attempts total)
per model step for retryable failures. Non-retryable errors, such as HTTP 401,
stop immediately. Retry waits use exponential backoff (500 ms, 1000 ms for the
default budget; capped at 32 seconds for larger budgets). HTTP `Retry-After`
seconds or GMT HTTP-date overrides that delay, capped at 24 hours; malformed
values fall back to backoff. Ctrl+C interrupts the wait. Each error persists a
`code` and optional `retry_in_ms`; the TUI shows the scheduled next attempt.
Older logs without these fields remain readable. A failed turn displays an
explicit recovery-stopped notice. `/help retry` and `/retry --help` describe
manual recovery, and `/retry` is included in TUI completion.

A model response is accepted only after the provider's end-of-response marker:
Anthropic `message_stop`; OpenAI-compatible `data: [DONE]` or a chunk with a
`finish_reason`; Responses `response.completed` or `response.incomplete`. If
the connection closes before that marker, the attempt fails with a retryable
`PROVIDER` error (`stream ended before …`) and its partial output is kept only
in the failed attempt. The same applies to a stream event whose data is not
valid JSON (`bad json: …`). A successful HTTP status whose `Content-Type` is not
`text/event-stream` (for example a gateway answering `200 application/json` with
an error body) fails with a retryable `HTTP` error that quotes the body's
message, or a non-retryable `CONTEXT_OVERFLOW` when the body reports one. A
response without a `Content-Type` header is parsed as a stream.

Enter **`/retry`** in the TUI to start a new turn from the saved context. The command
is local UI control, never a prompt sent to the model. It does not append another
user message, and existing committed assistant/tool-result messages remain in
context. Previously committed tool calls are not replayed by the engine; this is
not an exactly-once guarantee against a model choosing to request a new tool call.

Retry is accepted only when the session is idle and its final durable event,
ignoring request-configuration changes, is a failed turn. This allows switching
models before retrying. Busy, empty, successful, cancelled, or otherwise modified
sessions are rejected. It is not queued and cannot race another session mutation through
the operation reservation. Use Ctrl+C to cancel an active retry normally.

HTTP clients can POST the same operation to `/api/request`:

```json
{"type":"retry","session":"SESSION_ID"}
```

A successful admission returns `{"status":"started"}`; ordinary lifecycle/history
SSE frames then report progress. Timeout configuration belongs to the local
connection and is not stored in the session log; reopening uses current startup
configuration.

## Local fault-injection QA

`scripts/fake_provider.py` is a standard-library Python Anthropic SSE simulator.
It binds only to localhost and requires no real credentials:

```sh
python3 scripts/fake_provider.py --port 8769 --stall-seconds 30
# In another terminal, use an isolated HOME if you have real startup credentials.
ANTHROPIC_API_KEY=fake-local-only rness -m anthropic/fake \
  --base-url http://127.0.0.1:8769/stall --instructions none
```

Configure a short timeout such as 500 ms in the isolated HOME's `.rness/init.lua`.
The URL's first path segment chooses the scenario:

| Scenario | Expected behavior |
| --- | --- |
| `ok` | Complete response |
| `cut` | Partial stream closes without terminal event; fails |
| `disconnect` | Connection closes before response headers |
| `stall` | Partial text then silence for `--stall-seconds` |
| `heartbeat` | Two seconds of SSE comments every 100 ms, then success |
| `recover` | First request returns 401; later requests succeed (server-wide counter); test `/retry` |
| `malformed` | Invalid JSON in SSE |
| `stream-error` | Explicit provider error event |
| `http-401`, `http-429`, `http-500` | HTTP errors; 401 stops, 429/500 retry |

Unknown scenario names currently return success. The simulator does not implement
model reasoning or tools. Restart the simulator to reset `recover`. Verify that
`stall` fails with a configured timeout, `heartbeat` survives a 500 ms timeout,
and `recover` succeeds after `/retry` without a duplicate user message. With the
timeout disabled, `stall` waits until cancellation or the server closes; closure
is an incomplete-response error, not an inactivity timeout.

Implementation: [startup declaration parser](../../../crates/rness-lua/src/api/config.rs), [CLI composition](../../../crates/rness-cli/src/main.rs), [provider routes](../../../crates/rness-providers/src/routes.rs).
