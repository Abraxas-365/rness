//! rness.mcp — connect MCP servers from Lua (the composition seam).
//!
//! ZERO config magic: nothing connects unless a plugin calls connect.
//! The user's init.lua IS the mcp config file (dsh does this in
//! cordis.yml; our composition root is Lua).
//!
//!   rness.mcp.connect{
//!     name = "github",            -- namespace: mcp__github__<tool>
//!     command = "npx",
//!     args = {"-y", "@modelcontextprotocol/server-github"},
//!     env = { GITHUB_TOKEN = "..." },   -- optional
//!     defer_tools = true,                 -- optional, default false
//!     timeout_ms = 30000,                 -- optional, default 30s
//!     background = true,                  -- optional, default false
//!     channel = true,                     -- optional: accept channel events
//!   } -> { "mcp__github__create_issue", ... }  (public tool names)
//!
//!   HTTP servers take `url` (+ optional `headers`, `sse`) and `auth`:
//!     auth = "auto" (default): use OAuth tokens from `rness mcp login` /
//!       `rness.mcp.login`; without them a 401 means "needs login".
//!     auth = "none": never attach OAuth tokens.
//!     auth = { client_id=, client_secret=, scopes= }: pre-registered client.
//!     An `Authorization` header disables OAuth for that server.
//!
//!   rness.mcp.disconnect("github") -> true|false
//!   rness.mcp.reconnect("github") -> { "mcp__github__create_issue", ... }
//!   rness.mcp.servers() -> { "github", ... }
//!   rness.mcp.status() -> { {name=, state="connecting"|"connected"|"failed"|
//!     "needs_login", url=?, error=?}, ... }
//!   rness.mcp.login(name, {on_url=fn(url), open_browser=true})
//!     -> { "mcp__…", ... } (commands only; suspends the command, not the
//!     VM: browser sign-in via a loopback redirect, then connects or
//!     reconnects the server. No browser on this machine (SSH)? Use
//!     `rness mcp login --manual <url>` in a terminal, then reconnect.)
//!   rness.mcp.logout(name) -> true|false (forget and revoke tokens)
//!   rness.mcp.notify(name, method, params?) -> true (send a client
//!     notification, e.g. `notifications/claude/channel/permission`)
//!
//!   Channels (Claude Code's `claude/channel` extension): a server connected
//!   with `channel = true` may push events into the session. Opt-in per
//!   server: without the flag its channel notifications are dropped. On each
//!   (re)initialize the hook `channel_ready` fires with
//!   `{server, channel, permission, instructions?}` (`channel` = the server
//!   declared `capabilities.experimental["claude/channel"]`). Each valid
//!   `notifications/claude/channel` fires the hook `channel` with
//!   `{server, content, meta}` (meta: string values under identifier keys;
//!   others dropped). plugins/channels.lua delivers them to the session.
//!   A server that also declared `claude/channel/permission` may answer a
//!   relayed tool-approval request with `notifications/claude/channel/permission`
//!   {request_id, behavior = "allow"|"deny"}: the hook `channel_permission`
//!   fires with `{server, request_id, behavior}` (malformed verdicts and
//!   verdicts from servers without the capability are dropped). See
//!   rness.approval (api/approval.rs) for the question side.
//!
//! Blocking on the VM actor (stalls Lua, never the engine) — same
//! stance as rness.http and rness.subagents. Connections live across
//! hot reloads: they belong to the HOST (this table), not the VM.
//!
//! `background = true` returns `{}` at once and finishes the handshake on
//! the async runtime, so slow servers no longer delay startup; tools appear
//! in the registry when ready, failures are logged. The server is listed by
//! `servers()` (and rejected as a duplicate) from the moment of the call;
//! `disconnect`/`reconnect` wait for an in-flight handshake. A server that
//! needs an OAuth login stays listed (state `needs_login`) so `login` and
//! `reconnect` can finish it later; other failures are removed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::api::session::{command_yield_wrapper, CommandYield};
use crate::json_guard::LuaJsonExt;
use mlua::{Lua, Table};
use rness_engine::tools::ToolRegistry;
use rness_mcp::{McpConnection, McpError, StdioServer};

fn err(e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(e.to_string())
}

/// Why a server has no live connection.
#[derive(Clone, Debug)]
enum Failure {
    NeedsLogin(String),
}

/// Host-owned connection set — survives VM swaps.
pub struct ManagedConnection {
    /// `None` while a background handshake is in flight (it holds the lock)
    /// or after one failed.
    connection: tokio::sync::Mutex<Option<Arc<McpConnection>>>,
    cancel: tokio_util::sync::CancellationToken,
    /// What `connect` was given, so a login can finish a failed connect.
    server: Server,
    defer_tools: bool,
    policy: rness_mcp::reconnect::ReconnectPolicy,
    /// Channel observer (`channel = true`), carried over reconnects.
    sink: Option<rness_mcp::NotificationSink>,
    failure: Mutex<Option<Failure>>,
    /// Generation of the current reconnect supervisor: each `supervise`
    /// starts a fresh one (e.g. after a login) and older ones exit.
    supervisor: std::sync::atomic::AtomicU64,
}
impl Drop for ManagedConnection {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
pub type McpConnections = Arc<Mutex<HashMap<String, Arc<ManagedConnection>>>>;

/// Fires a Lua hook on the VM thread (fire-and-forget). Installed by the
/// host before init.lua runs; without one, channel events are dropped.
pub type HookSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

struct HookSinkSlot(HookSink);

pub fn set_hook_sink(lua: &Lua, sink: HookSink) {
    lua.set_app_data(HookSinkSlot(sink));
}

/// The installed hook sink, if the host set one.
pub(crate) fn hook_sink(lua: &Lua) -> Option<HookSink> {
    lua.app_data_ref::<HookSinkSlot>()
        .map(|slot| Arc::clone(&slot.0))
}

/// Largest channel event body accepted (bytes); longer content is cut.
pub const MAX_CHANNEL_CONTENT: usize = 64 * 1024;
const MAX_META_ENTRIES: usize = 32;
/// Largest server `instructions` text passed on (bytes).
pub const MAX_INSTRUCTIONS: usize = 8 * 1024;
const MAX_META_VALUE: usize = 1024;

/// Channel method names (Claude Code's extension, same wire names).
pub const CHANNEL_CAPABILITY: &str = "claude/channel";
pub const CHANNEL_PERMISSION_CAPABILITY: &str = "claude/channel/permission";
pub const CHANNEL_NOTIFICATION: &str = "notifications/claude/channel";
/// Server → client verdict on a relayed permission request.
pub const CHANNEL_PERMISSION_NOTIFICATION: &str = "notifications/claude/channel/permission";
/// Client → server: a tool call is waiting for approval.
pub const CHANNEL_PERMISSION_REQUEST: &str = "notifications/claude/channel/permission_request";

/// `meta` keys must be identifiers: ASCII letters, digits and underscores.
fn meta_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Validate one `notifications/claude/channel` params object into the
/// `channel` hook payload. `None` = malformed (no string `content`).
pub fn channel_event(server: &str, params: &serde_json::Value) -> Option<serde_json::Value> {
    let content = params.get("content")?.as_str()?;
    if content.trim().is_empty() {
        return None;
    }
    let mut meta = serde_json::Map::new();
    if let Some(entries) = params.get("meta").and_then(serde_json::Value::as_object) {
        for (key, value) in entries {
            if meta.len() >= MAX_META_ENTRIES {
                break;
            }
            // Keys that are not identifiers are dropped silently (spec).
            let Some(value) = value.as_str() else {
                continue;
            };
            if meta_key(key) {
                meta.insert(key.clone(), cut(value, MAX_META_VALUE).into());
            }
        }
    }
    Some(serde_json::json!({
        "server": server,
        "content": cut(content, MAX_CHANNEL_CONTENT),
        "meta": meta,
    }))
}

/// Validate one `notifications/claude/channel/permission` params object into
/// the `channel_permission` hook payload. `None` = malformed: `request_id`
/// must be a short string and `behavior` exactly `allow` or `deny`.
pub fn permission_verdict(server: &str, params: &serde_json::Value) -> Option<serde_json::Value> {
    let request_id = params.get("request_id")?.as_str()?;
    if request_id.is_empty() || request_id.len() > 64 {
        return None;
    }
    let behavior = params.get("behavior")?.as_str()?;
    if !matches!(behavior, "allow" | "deny") {
        return None;
    }
    Some(serde_json::json!({
        "server": server,
        "request_id": request_id,
        "behavior": behavior,
    }))
}

/// The notification observer of a `channel = true` server.
struct ChannelRelay {
    server: String,
    hooks: HookSink,
    /// The latest initialize declared the channel capability.
    channel: std::sync::atomic::AtomicBool,
    /// ... and `claude/channel/permission` (only meaningful with `channel`).
    permission: std::sync::atomic::AtomicBool,
}

impl rness_mcp::Notifications for ChannelRelay {
    fn initialized(&self, init: &rness_mcp::ServerInit) {
        let channel = init.experimental(CHANNEL_CAPABILITY);
        let permission = channel && init.experimental(CHANNEL_PERMISSION_CAPABILITY);
        self.channel
            .store(channel, std::sync::atomic::Ordering::Release);
        self.permission
            .store(permission, std::sync::atomic::Ordering::Release);
        if !channel {
            tracing::warn!(server = %self.server, "MCP server connected with channel = true but does not declare the claude/channel capability; its events are ignored");
        }
        let mut payload = serde_json::json!({
            "server": self.server,
            "channel": channel,
            "permission": permission,
        });
        // Absent rather than JSON null (which reaches Lua as a userdata).
        if let Some(text) = &init.instructions {
            payload["instructions"] = cut(text, MAX_INSTRUCTIONS).into();
        }
        (self.hooks)("channel_ready", payload);
    }

    fn notification(&self, method: &str, params: &serde_json::Value) {
        if method == CHANNEL_PERMISSION_NOTIFICATION {
            // A verdict from a server that never declared the permission
            // capability is not trusted to approve anything.
            if !self.permission.load(std::sync::atomic::Ordering::Acquire) {
                tracing::debug!(server = %self.server, "permission verdict from a server without the capability dropped");
                return;
            }
            match permission_verdict(&self.server, params) {
                Some(payload) => (self.hooks)("channel_permission", payload),
                None => {
                    tracing::warn!(server = %self.server, "malformed permission verdict dropped (request_id, behavior allow|deny)")
                }
            }
            return;
        }
        if method != CHANNEL_NOTIFICATION {
            tracing::debug!(server = %self.server, method, "MCP notification ignored");
            return;
        }
        if !self.channel.load(std::sync::atomic::Ordering::Acquire) {
            tracing::debug!(server = %self.server, "channel event from a server without the capability dropped");
            return;
        }
        match channel_event(&self.server, params) {
            Some(payload) => (self.hooks)("channel", payload),
            None => {
                tracing::warn!(server = %self.server, "malformed channel event dropped (content must be a nonempty string)")
            }
        }
    }
}

#[derive(Clone)]
enum Server {
    Stdio(StdioServer),
    Http(rness_mcp::http::HttpServer),
}

impl Server {
    fn http(&self) -> Option<&rness_mcp::http::HttpServer> {
        match self {
            Server::Http(spec) => Some(spec),
            Server::Stdio(_) => None,
        }
    }
}

impl ManagedConnection {
    fn new(
        server: Server,
        defer_tools: bool,
        policy: rness_mcp::reconnect::ReconnectPolicy,
        sink: Option<rness_mcp::NotificationSink>,
    ) -> Self {
        Self {
            connection: tokio::sync::Mutex::new(None),
            cancel: Default::default(),
            server,
            defer_tools,
            policy,
            sink,
            failure: Mutex::new(None),
            supervisor: Default::default(),
        }
    }

    fn set_failure(&self, failure: Option<Failure>) {
        *self.failure.lock().expect("mcp failure lock") = failure;
    }
}

/// Handshake, bridge the catalog and start watching for list changes.
async fn open(
    server: Server,
    registry: &Arc<ToolRegistry>,
    defer_tools: bool,
    sink: Option<rness_mcp::NotificationSink>,
) -> Result<(Arc<McpConnection>, Vec<String>), McpError> {
    let conn = match server {
        Server::Stdio(spec) => McpConnection::connect_with(spec, sink).await?,
        Server::Http(spec) => McpConnection::connect_http_with(spec, sink).await?,
    };
    let tools = match conn.bridge_tools(registry).await {
        Ok(tools) => tools,
        Err(error) => {
            conn.disconnect(registry).await;
            return Err(error);
        }
    };
    conn.watch(registry, defer_tools).await;
    Ok((conn, tools))
}

/// Connect (or reconnect) a managed server whose slot the caller holds.
async fn establish(
    managed: &Arc<ManagedConnection>,
    slot: &mut Option<Arc<McpConnection>>,
    registry: &Arc<ToolRegistry>,
) -> Result<Vec<String>, McpError> {
    let result = match slot.as_ref() {
        Some(connection) => {
            let deferred = connection.tools_deferred();
            connection
                .reconnect(registry)
                .await
                .map(|fresh| (fresh, deferred))
        }
        None => open(
            managed.server.clone(),
            registry,
            managed.defer_tools,
            managed.sink.clone(),
        )
        .await
        .map(|(conn, _)| (conn, managed.defer_tools)),
    };
    match result {
        Ok((fresh, deferred)) => {
            fresh.watch(registry, deferred).await;
            let names = fresh.tool_names(registry);
            *slot = Some(fresh);
            managed.set_failure(None);
            // A fresh supervisor (and budget) replaces any running one;
            // the previous one stops when a login is needed.
            supervise(managed, registry, &tokio::runtime::Handle::current());
            Ok(names)
        }
        Err(error) => {
            if let McpError::AuthRequired { reason, .. } = &error {
                managed.set_failure(Some(Failure::NeedsLogin(reason.clone())));
            }
            Err(error)
        }
    }
}

/// Background connect: hold the slot while handshaking so disconnect and
/// reconnect wait; give up quietly if disconnected meanwhile.
fn connect_in_background(
    name: String,
    managed: Arc<ManagedConnection>,
    connections: McpConnections,
    registry: Arc<ToolRegistry>,
    rt: tokio::runtime::Handle,
) {
    let handle = rt.clone();
    rt.spawn(async move {
        let mut slot = managed.connection.lock().await;
        if managed.cancel.is_cancelled() {
            return;
        }
        match open(
            managed.server.clone(),
            &registry,
            managed.defer_tools,
            managed.sink.clone(),
        )
        .await
        {
            Ok((conn, tools)) => {
                if managed.cancel.is_cancelled() {
                    conn.disconnect(&registry).await;
                    return;
                }
                tracing::info!(server = %name, tools = tools.len(), "MCP connected in background");
                *slot = Some(conn);
                drop(slot);
                supervise(&managed, &registry, &handle);
            }
            Err(McpError::AuthRequired { reason, .. }) => {
                // Stays listed: `/mcp login <name>` finishes the connect.
                tracing::warn!(server = %name, %reason, "MCP server needs a login");
                managed.set_failure(Some(Failure::NeedsLogin(reason)));
            }
            Err(error) => {
                tracing::warn!(server = %name, %error, "MCP background connect failed");
                drop(slot);
                let mut conns = connections.lock().expect("mcp lock");
                if conns.get(&name).is_some_and(|m| Arc::ptr_eq(m, &managed)) {
                    conns.remove(&name);
                }
            }
        }
    });
}

/// How long `rness.mcp.login` blocks the VM for discovery and client
/// registration before it can show the sign-in address.
const LOGIN_DISCOVERY_WAIT: Duration = Duration::from_secs(20);

/// A spawned task aborted when its handle is dropped.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn supervise(
    managed: &Arc<ManagedConnection>,
    registry: &Arc<ToolRegistry>,
    rt: &tokio::runtime::Handle,
) {
    use std::sync::atomic::Ordering;
    let policy = managed.policy.clone();
    if !policy.enabled {
        return;
    }
    let generation = managed.supervisor.fetch_add(1, Ordering::AcqRel) + 1;
    let weak = Arc::downgrade(managed);
    let registry = Arc::downgrade(registry);
    let cancel = managed.cancel.clone();
    rt.spawn(async move {
        // A bounded budget per explicit connect, not reset by a short-lived
        // successful handshake (otherwise a crash loop retries forever).
        let mut attempts = 0;
        let mut delay = policy.initial_delay_ms;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(100)) => {},
            }
            let (Some(managed), Some(registry)) = (weak.upgrade(), registry.upgrade()) else { break; };
            if managed.supervisor.load(Ordering::Acquire) != generation { break; }
            if !managed.connection.lock().await.as_ref().is_some_and(|c| c.is_closed()) { continue; }
            if attempts >= policy.max_attempts { break; }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(delay)) => {},
            }
            let mut slot = managed.connection.lock().await;
            if cancel.is_cancelled() { break; }
            let Some(connection) = slot.as_ref() else { break; };
            if !connection.is_closed() { continue; }
            attempts += 1;
            // Do not cancel catalog installation halfway through; disconnect
            // waits on this mutex and removes any newly installed tools.
            match connection.reconnect(&registry).await {
                Ok(fresh) => {
                    let deferred = connection.tools_deferred();
                    fresh.watch(&registry, deferred).await;
                    *slot = Some(fresh);
                },
                Err(McpError::AuthRequired { reason, .. }) => {
                    // A login is needed: retrying cannot help.
                    tracing::warn!(%reason, "MCP server needs a login; reconnect stopped");
                    managed.set_failure(Some(Failure::NeedsLogin(reason)));
                    break;
                },
                Err(error) => tracing::warn!(%error, attempts, "MCP reconnect failed; tool calls are not replayed"),
            }
            delay = delay.saturating_mul(2).min(policy.max_delay_ms);
        }
    });
}

/// `auth` field of a connect spec.
fn auth_mode(value: mlua::Value) -> mlua::Result<rness_mcp::auth::AuthMode> {
    use rness_mcp::auth::AuthMode;
    match value {
        mlua::Value::Nil => Ok(AuthMode::Auto),
        mlua::Value::String(s) => match s.to_str()?.as_ref() {
            "auto" => Ok(AuthMode::Auto),
            "none" => Ok(AuthMode::None),
            other => Err(err(format!(
                "MCP auth must be \"auto\", \"none\" or a table, got {other:?}"
            ))),
        },
        mlua::Value::Table(t) => {
            for pair in t.pairs::<String, mlua::Value>() {
                let (key, _) = pair?;
                if !matches!(key.as_str(), "client_id" | "client_secret" | "scopes") {
                    return Err(err(format!("unknown MCP auth field {key:?}")));
                }
            }
            let scopes = match t.get::<mlua::Value>("scopes")? {
                mlua::Value::Nil => None,
                mlua::Value::String(s) => Some(s.to_str()?.to_string()),
                mlua::Value::Table(list) => Some(
                    list.sequence_values::<String>()
                        .collect::<mlua::Result<Vec<_>>>()?
                        .join(" "),
                ),
                _ => return Err(err("MCP auth.scopes must be a string or a list")),
            };
            let client_secret: Option<String> = t.get("client_secret")?;
            let client_id: Option<String> = t.get("client_id")?;
            if client_secret.is_some() && client_id.is_none() {
                return Err(err("MCP auth.client_secret requires client_id"));
            }
            Ok(AuthMode::Client {
                client_id,
                client_secret,
                scopes,
            })
        }
        _ => Err(err("MCP auth must be \"auto\", \"none\" or a table")),
    }
}

fn managed(connections: &McpConnections, name: &str) -> mlua::Result<Arc<ManagedConnection>> {
    connections
        .lock()
        .expect("mcp lock")
        .get(name)
        .cloned()
        .ok_or_else(|| err(format!("unknown MCP server '{name}'")))
}

fn cancel_token(lua: &Lua) -> tokio_util::sync::CancellationToken {
    lua.app_data_ref::<tokio_util::sync::CancellationToken>()
        .map(|c| c.clone())
        .unwrap_or_default()
}

pub fn install(
    lua: &Lua,
    rness: &Table,
    registry: Arc<ToolRegistry>,
    connections: McpConnections,
    rt: tokio::runtime::Handle,
) -> Result<(), mlua::Error> {
    let mcp = lua.create_table()?;

    let conns = Arc::clone(&connections);
    let reg = Arc::clone(&registry);
    let handle = rt.clone();
    mcp.set(
        "connect",
        lua.create_function(move |lua, spec: Table| {
            let policy: rness_mcp::reconnect::ReconnectPolicy =
                match spec.get::<Option<Table>>("reconnect")? {
                    Some(table) => lua.from_value_guarded(mlua::Value::Table(table))?,
                    None => Default::default(),
                };
            policy.validate().map_err(err)?;
            let sse: rness_mcp::http::SsePolicy = match spec.get::<Option<Table>>("sse")? {
                Some(table) => lua.from_value_guarded(mlua::Value::Table(table))?,
                None => Default::default(),
            };
            sse.validate().map_err(err)?;
            let name: String = spec.get("name")?;
            let command: Option<String> = spec.get("command")?;
            let url: Option<String> = spec.get("url")?;
            if command.is_some() == url.is_some() {
                return Err(err("MCP requires exactly one of command or url"));
            }
            let auth_value: mlua::Value = spec.get("auth")?;
            if url.is_none() && !auth_value.is_nil() {
                return Err(err("MCP auth applies only to url servers"));
            }
            let auth = auth_mode(auth_value)?;
            let headers: HashMap<String, String> = spec
                .get::<Option<HashMap<String, String>>>("headers")?
                .unwrap_or_default();
            let args: Vec<String> = spec.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
            let env: Vec<(String, String)> = spec
                .get::<Option<HashMap<String, String>>>("env")?
                .unwrap_or_default()
                .into_iter()
                .collect();
            let timeout_ms: u64 = spec.get::<Option<u64>>("timeout_ms")?.unwrap_or(30_000);
            let defer_tools: bool = spec.get::<Option<bool>>("defer_tools")?.unwrap_or(false);
            let background: bool = spec.get::<Option<bool>>("background")?.unwrap_or(false);
            let channel: bool = spec.get::<Option<bool>>("channel")?.unwrap_or(false);
            let sink: Option<rness_mcp::NotificationSink> = if channel {
                let hooks = lua
                    .app_data_ref::<HookSinkSlot>()
                    .map(|slot| Arc::clone(&slot.0))
                    .ok_or_else(|| err("MCP channel = true needs the plugin host"))?;
                Some(Arc::new(ChannelRelay {
                    server: name.clone(),
                    hooks,
                    channel: Default::default(),
                    permission: Default::default(),
                }))
            } else {
                None
            };

            if conns.lock().expect("mcp lock").contains_key(&name) {
                return Err(err(format!("mcp server '{name}' is already connected")));
            }
            if timeout_ms == 0 {
                return Err(err("MCP timeout_ms must be positive"));
            }
            let server = if let Some(url) = url {
                Server::Http(rness_mcp::http::HttpServer {
                    name: name.clone(),
                    url,
                    headers: headers.into_iter().collect(),
                    timeout: Duration::from_millis(timeout_ms),
                    sse,
                    auth: rness_mcp::auth::AuthConfig {
                        mode: auth,
                        store: None,
                    },
                })
            } else {
                Server::Stdio(StdioServer {
                    name: name.clone(),
                    command: command.expect("validated command"),
                    args,
                    env,
                    cwd: None,
                    timeout: Duration::from_millis(timeout_ms),
                })
            };
            let managed = Arc::new(ManagedConnection::new(server, defer_tools, policy, sink));
            if background {
                {
                    let mut map = conns.lock().expect("mcp lock");
                    if map.contains_key(&name) {
                        return Err(err(format!("mcp server '{name}' is already connected")));
                    }
                    map.insert(name.clone(), Arc::clone(&managed));
                }
                connect_in_background(
                    name,
                    managed,
                    Arc::clone(&conns),
                    Arc::clone(&reg),
                    handle.clone(),
                );
                return Ok(Vec::new());
            }
            let (conn, tools) = handle
                .block_on(open(
                    managed.server.clone(),
                    &reg,
                    defer_tools,
                    managed.sink.clone(),
                ))
                .map_err(err)?;
            handle.block_on(async { *managed.connection.lock().await = Some(conn) });
            supervise(&managed, &reg, &handle);
            conns.lock().expect("mcp lock").insert(name, managed);
            Ok(tools)
        })?,
    )?;

    let conns = Arc::clone(&connections);
    let reg = Arc::clone(&registry);
    let handle = rt.clone();
    mcp.set(
        "disconnect",
        lua.create_function(move |_, name: String| {
            let Some(conn) = conns.lock().expect("mcp lock").remove(&name) else {
                return Ok(false);
            };
            conn.cancel.cancel();
            handle.block_on(async {
                if let Some(connection) = conn.connection.lock().await.take() {
                    connection.disconnect(&reg).await;
                }
            });
            Ok(true)
        })?,
    )?;

    let conns = Arc::clone(&connections);
    mcp.set(
        "servers",
        lua.create_function(move |_, ()| {
            let mut v: Vec<String> = conns.lock().expect("mcp lock").keys().cloned().collect();
            v.sort();
            Ok(v)
        })?,
    )?;

    let conns = Arc::clone(&connections);
    mcp.set(
        "status",
        lua.create_function(move |lua, ()| {
            let mut all: Vec<(String, Arc<ManagedConnection>)> = conns
                .lock()
                .expect("mcp lock")
                .iter()
                .map(|(n, m)| (n.clone(), Arc::clone(m)))
                .collect();
            all.sort_by(|a, b| a.0.cmp(&b.0));
            let out = lua.create_table()?;
            for (name, managed) in all {
                let row = lua.create_table()?;
                row.set("name", name)?;
                if let Some(spec) = managed.server.http() {
                    row.set("url", spec.url.clone())?;
                }
                let failure = managed.failure.lock().expect("mcp failure lock").clone();
                let state = match (failure, managed.connection.try_lock()) {
                    (Some(Failure::NeedsLogin(reason)), _) => {
                        row.set("error", reason)?;
                        "needs_login"
                    }
                    (None, Err(_)) => "connecting",
                    (None, Ok(slot)) => match slot.as_ref() {
                        Some(c) if !c.is_closed() => "connected",
                        _ => "failed",
                    },
                };
                row.set("state", state)?;
                row.set("channel", managed.sink.is_some())?;
                out.push(row)?;
            }
            Ok(out)
        })?,
    )?;

    let conns = Arc::clone(&connections);
    let reg = Arc::clone(&registry);
    let handle = rt.clone();
    mcp.set(
        "reconnect",
        lua.create_function(move |_, name: String| {
            let old = managed(&conns, &name)?;
            handle.block_on(async {
                let mut slot = old.connection.lock().await;
                if slot.is_none() && old.failure.lock().expect("mcp failure lock").is_none() {
                    return Err(err(format!("mcp server '{name}' failed to connect")));
                }
                establish(&old, &mut slot, &reg).await.map_err(err)
            })
        })?,
    )?;

    // rness.mcp.login(name, {on_url=fn(url)}): a command-only, suspending
    // call. `on_url` runs before the wait (show the URL; the browser is
    // opened by the host unless `open_browser = false`).
    let conns = Arc::clone(&connections);
    let reg = Arc::clone(&registry);
    let handle = rt.clone();
    let prepare = lua.create_function(move |lua, (name, opts): (String, Option<Table>)| {
        let managed = managed(&conns, &name)?;
        let spec = managed
            .server
            .http()
            .cloned()
            .ok_or_else(|| err(format!("mcp server '{name}' is not an HTTP server")))?;
        if spec.auth.mode == rness_mcp::auth::AuthMode::None {
            return Err(err(format!("mcp server '{name}' has auth = \"none\"")));
        }
        if spec
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        {
            return Err(err(format!(
                "mcp server '{name}' sends its own Authorization header; remove it to use OAuth"
            )));
        }
        let on_url: Option<mlua::Function> = match &opts {
            Some(t) => t.get("on_url")?,
            None => None,
        };
        let open_browser = match &opts {
            Some(t) => t.get::<Option<bool>>("open_browser")?.unwrap_or(true),
            None => true,
        };
        if lua
            .app_data_ref::<rness_engine::service::CommandPermit>()
            .is_none()
        {
            return Err(err("rness.mcp.login runs only inside a command"));
        }
        let cancel = cancel_token(lua);
        if cancel.is_cancelled() {
            return Err(err("command cancelled"));
        }
        // The URL reaches Lua before the command suspends: a callback
        // cannot run on the VM while the login future is pending.
        let (url_tx, url_rx) = std::sync::mpsc::sync_channel::<String>(1);

        let mut options = rness_mcp::auth::LoginOptions::new(spec.auth.store());
        options.name = Some(name.clone());
        options.timeout = spec.timeout;
        options.client_id = spec.auth.mode.client_id().map(String::from);
        options.client_secret = spec.auth.mode.client_secret().map(String::from);
        options.scope = spec.auth.mode.scopes().map(String::from);
        let io = rness_mcp::auth::LoginIo {
            on_url: Box::new(move |authorize, _redirect| {
                let _ = url_tx.try_send(authorize.to_string());
                if open_browser {
                    let _ = open::that_detached(authorize);
                }
            }),
            paste: None,
            on_invalid_paste: Box::new(|_| {}),
        };
        let url = spec.url.clone();
        // Aborted when dropped: an error below, or a yield that is never
        // polled, must not leave the listener (and token storage) behind.
        let login = AbortOnDrop(
            handle.spawn(async move { rness_mcp::auth::login(&url, options, io).await }),
        );
        // Discovery and registration happen before the URL exists; wait
        // for it so `on_url` can show it. This blocks the VM, so it is
        // capped well below a slow server's worst case.
        let started = std::time::Instant::now();
        let authorize = loop {
            match url_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(url) => break Some(url),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if login.0.is_finished() || cancel.is_cancelled() {
                        break url_rx.try_recv().ok();
                    }
                    if started.elapsed() >= LOGIN_DISCOVERY_WAIT {
                        return Err(err(format!(
                            "mcp server '{name}': OAuth discovery did not finish within {}s",
                            LOGIN_DISCOVERY_WAIT.as_secs()
                        )));
                    }
                }
            }
        };
        if let (Some(url), Some(on_url)) = (&authorize, on_url) {
            on_url.call::<()>(url.clone())?;
        }
        let managed_for_future = Arc::clone(&managed);
        let reg = Arc::clone(&reg);
        Ok(CommandYield(Box::pin(async move {
            let mut login = login;
            let outcome = tokio::select! {
                _ = cancel.cancelled() => Err("login cancelled".to_string()),
                joined = &mut login.0 => joined
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| e.to_string())),
            };
            outcome?;
            let mut slot = managed_for_future.connection.lock().await;
            let names = establish(&managed_for_future, &mut slot, &reg)
                .await
                .map_err(|e| format!("signed in, but connecting failed: {e}"))?;
            Ok(serde_json::json!(names))
        })))
    })?;
    mcp.set("login", command_yield_wrapper(lua, prepare)?)?;

    let conns = Arc::clone(&connections);
    let reg = Arc::clone(&registry);
    let handle = rt.clone();
    mcp.set(
        "logout",
        lua.create_function(move |_, name: String| {
            let managed = managed(&conns, &name)?;
            let spec = managed
                .server
                .http()
                .cloned()
                .ok_or_else(|| err(format!("mcp server '{name}' is not an HTTP server")))?;
            handle.block_on(async {
                let removed = rness_mcp::auth::logout(&spec.auth.store(), &spec.url, true)
                    .await
                    .map_err(err)?;
                if let Some(connection) = managed.connection.lock().await.take() {
                    connection.disconnect(&reg).await;
                }
                managed.set_failure(Some(Failure::NeedsLogin("signed out".into())));
                Ok(removed)
            })
        })?,
    )?;

    let conns = Arc::clone(&connections);
    let handle = rt.clone();
    mcp.set(
        "notify",
        lua.create_function(
            move |lua, (name, method, params): (String, String, Option<mlua::Value>)| {
                let params = match params {
                    None | Some(mlua::Value::Nil) => serde_json::json!({}),
                    Some(value) => lua.from_value_guarded(value)?,
                };
                if !params.is_object() {
                    return Err(err("rness.mcp.notify: params must be a table"));
                }
                let managed = managed(&conns, &name)?;
                handle.block_on(async {
                    let slot = managed.connection.lock().await;
                    let connection = slot
                        .as_ref()
                        .ok_or_else(|| err(format!("mcp server '{name}' is not connected")))?;
                    connection
                        .notify_server(&method, params)
                        .await
                        .map_err(err)?;
                    Ok(true)
                })
            },
        )?,
    )?;

    rness.set("mcp", mcp)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn channel_event_keeps_identifier_meta_and_string_values() {
        let got = channel_event(
            "hook",
            &json!({
                "content": "build failed",
                "meta": {"severity": "high", "run_id": "1234", "bad-key": "x",
                          "n": 5, "chat id": "y", "Ok_9": "z"},
            }),
        )
        .unwrap();
        assert_eq!(
            got,
            json!({"server": "hook", "content": "build failed",
                   "meta": {"severity": "high", "run_id": "1234", "Ok_9": "z"}})
        );
    }

    #[test]
    fn channel_event_rejects_missing_or_empty_content() {
        assert!(channel_event("s", &json!({})).is_none());
        assert!(channel_event("s", &json!({"content": 5})).is_none());
        assert!(channel_event("s", &json!({"content": "  "})).is_none());
        let got = channel_event("s", &json!({"content": "x", "meta": "nope"})).unwrap();
        assert_eq!(got["meta"], json!({}));
    }

    #[test]
    fn channel_event_caps_sizes_on_char_boundaries() {
        let long = "é".repeat(MAX_CHANNEL_CONTENT);
        let got = channel_event("s", &json!({"content": long})).unwrap();
        let content = got["content"].as_str().unwrap();
        assert!(content.len() <= MAX_CHANNEL_CONTENT);
        assert!(content.len() >= MAX_CHANNEL_CONTENT - 1);
        let meta: serde_json::Map<_, _> = (0..100).map(|i| (format!("k{i}"), json!("v"))).collect();
        let got = channel_event("s", &json!({"content": "x", "meta": meta})).unwrap();
        assert_eq!(got["meta"].as_object().unwrap().len(), MAX_META_ENTRIES);
    }
}
