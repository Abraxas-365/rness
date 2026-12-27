//! MCP channels from Lua: the `channel_ready` / `channel` hooks fed by a REAL
//! stdio server (python), the shipped `plugins/channels.lua` against a stub
//! session (formatting, queue/steer, retry, cap, instructions), and the
//! whole chain driving a real session with a scripted provider.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rness_engine::service::SessionService;
use rness_engine::session::branch::SessionStore;
use rness_engine::tools::ToolRegistry;
use rness_engine::turn::hooks::{LoopEvent, LoopHooks};
use rness_engine::turn::provider::{Provider, StepOutcome, StepRequest};
use rness_engine::turn::TurnConfig;
use rness_kernel::EventBus;
use rness_lua::plugin_host::LuaHost;
use rness_protocol::events::*;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const PLUGIN: &str = include_str!("../../../flavors/default/plugins/channels.lua");

struct Silent;

#[async_trait]
impl Provider for Silent {
    fn model(&self) -> &str {
        "fake-1"
    }
    async fn step(&self, _r: StepRequest<'_>, _c: &CancellationToken) -> StepOutcome {
        StepOutcome::Committed(AssistantMessage {
            model: "fake-1".into(),
            content: vec![ContentPart::Text { text: "ack".into() }],
            stop: StopReason::EndTurn,
            usage: Usage::default(),
            estimated_input: 0,
            chunks: vec![],
        })
    }
}

/// argv[1] = "channel" (declares the capability) or "plain" (does not).
const SERVER: &str = r#"
import json, sys

mode = sys.argv[1]

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def channel(content, meta=None):
    params = {"content": content}
    if meta is not None:
        params["meta"] = meta
    send({"jsonrpc": "2.0", "method": "notifications/claude/channel", "params": params})

for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        caps = {"tools": {}}
        if mode == "channel":
            caps["experimental"] = {"claude/channel": {}, "claude/channel/permission": {}}
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": caps,
            "instructions": "Use the reply tool to answer.",
            "serverInfo": {"name": "fake", "version": "0"}}})
    elif method == "notifications/initialized":
        channel("first", {"severity": "high", "bad-key": "dropped"})
        channel("second <b>")
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": []}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no"}})
"#;

fn write_server(dir: &std::path::Path) -> String {
    let script = dir.join("server.py");
    std::fs::write(&script, SERVER).unwrap();
    script.display().to_string()
}

async fn session_host(dir: &std::path::Path) -> (LuaHost, Arc<SessionService>, Arc<ToolRegistry>) {
    let registry = Arc::new(ToolRegistry::default());
    let sessions = Arc::new(SessionService::new(
        SessionStore::new(dir),
        Arc::new(Silent),
        Arc::clone(&registry),
        TurnConfig::default(),
        Arc::new(EventBus::default()),
    ));
    let subagents = Arc::new(rness_engine::subagent::SubagentRuntime::new(
        Arc::clone(&sessions),
        3,
    ));
    let host = LuaHost::spawn().unwrap();
    host.install_session(
        Arc::clone(&sessions),
        subagents,
        Arc::clone(&registry),
        Default::default(),
        tokio::runtime::Handle::current(),
        "fake-1".into(),
    )
    .await
    .unwrap();
    (host, sessions, registry)
}

async fn dump(host: &LuaHost) -> Value {
    serde_json::from_str(&host.call_tool("dump", json!({})).await.unwrap()).unwrap()
}

async fn wait_until<F: FnMut(&Value) -> bool>(host: &LuaHost, mut done: F) -> Value {
    for _ in 0..200 {
        let got = dump(host).await;
        if done(&got) {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out; got {}", dump(host).await);
}

// ── hooks fed by a real server ───────────────────────────────────────────────

const RECORD_HOOKS: &str = r#"
    seen = {}
    rness.hook.on("channel_ready", function(e) seen[#seen + 1] = { hook = "ready", e = e } end)
    rness.hook.on("channel", function(e) seen[#seen + 1] = { hook = "channel", e = e } end)
    rness.tool.register { name = "dump", run = function() return rness.json.encode(seen) end }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn channel_true_fires_ready_then_validated_events_and_opt_out_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_server(dir.path());
    let (host, _sessions, _registry) = session_host(dir.path()).await;
    host.load("hooks", RECORD_HOOKS).await.unwrap();
    host.load(
        "connect",
        &format!(
            r#"
            -- No `channel = true`: nothing may fire for this server.
            rness.mcp.connect{{ name = "plain", command = "python3", args = {{ "{script}", "channel" }}, timeout_ms = 5000 }}
            rness.mcp.connect{{ name = "chan", command = "python3", args = {{ "{script}", "channel" }}, timeout_ms = 5000, channel = true }}
            local row
            for _, s in ipairs(rness.mcp.status()) do if s.name == "chan" then row = s end end
            assert(row and row.channel == true, "status row carries channel")
            "#
        ),
    )
    .await
    .unwrap();

    let got = wait_until(&host, |seen| seen.as_array().unwrap().len() >= 3).await;
    let rows = got.as_array().unwrap();
    assert_eq!(rows[0]["hook"], "ready");
    assert_eq!(rows[0]["e"]["server"], "chan");
    assert_eq!(rows[0]["e"]["channel"], true);
    assert_eq!(rows[0]["e"]["permission"], true);
    assert_eq!(
        rows[0]["e"]["instructions"],
        "Use the reply tool to answer."
    );
    assert_eq!(rows[1]["hook"], "channel");
    assert_eq!(rows[1]["e"]["server"], "chan");
    assert_eq!(rows[1]["e"]["content"], "first");
    assert_eq!(rows[1]["e"]["meta"], json!({"severity": "high"}));
    assert_eq!(rows[2]["e"]["content"], "second <b>");
    // The opted-out server's identical traffic never reached the hooks.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let all = dump(&host).await;
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert!(all
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["e"]["server"] == "chan"));
}

#[tokio::test(flavor = "multi_thread")]
async fn server_without_the_capability_reports_not_ready_and_drops_events() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_server(dir.path());
    let (host, _sessions, _registry) = session_host(dir.path()).await;
    host.load("hooks", RECORD_HOOKS).await.unwrap();
    host.load(
        "connect",
        &format!(
            r#"rness.mcp.connect{{ name = "nocap", command = "python3", args = {{ "{script}", "plain" }}, timeout_ms = 5000, channel = true }}"#
        ),
    )
    .await
    .unwrap();
    let got = wait_until(&host, |seen| !seen.as_array().unwrap().is_empty()).await;
    assert_eq!(got[0]["hook"], "ready");
    assert_eq!(got[0]["e"]["channel"], false);
    assert_eq!(got[0]["e"]["permission"], false);
    // The server did push two events after initialize; both are dropped.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(dump(&host).await.as_array().unwrap().len(), 1);
}

// ── the shipped plugin against a stub session ────────────────────────────────

/// A stub `rness.session` plus a `dump` tool; `PHASE`/`BUSY` steer the stub.
const STUB: &str = r#"
    PHASE, BUSY, calls = "idle", false, {}
    rness.session = {
      phase = function() return PHASE end,
      channel = function(sid, server, text, opts)
        calls[#calls + 1] = { sid = sid, server = server, text = text, steer = opts and opts.steer or false }
        if BUSY then error("session is busy") end
        return "started"
      end,
    }
    rness.tool.register { name = "dump", run = function() return #calls == 0 and "[]" or rness.json.encode(calls) end }
"#;

/// The buffer store lives in a throwaway directory, never in `$HOME`.
fn store_dir() -> String {
    tempfile::tempdir().unwrap().keep().display().to_string()
}

async fn plugin_host(config: &str) -> LuaHost {
    let host = LuaHost::spawn().unwrap();
    host.load("stub", STUB).await.unwrap();
    host.load("config", config).await.unwrap();
    host.load("store", &format!("rness.channels.dir = {:?}", store_dir()))
        .await
        .unwrap();
    host.load("channels", PLUGIN).await.unwrap();
    host
}

fn channel_hook(host: &LuaHost, server: &str, content: &str, meta: Value) {
    host.fire_hook(
        "channel",
        json!({"server": server, "content": content, "meta": meta}),
    );
}

fn focus(host: &LuaHost, session: &str) {
    host.fire_hook("session_focus", json!({"session": session}));
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_formats_escapes_sorts_and_protects_the_source_attribute() {
    let host = plugin_host("rness.channels = { tick_seconds = 30 }").await;
    focus(&host, "s1");
    channel_hook(
        &host,
        "ci\"srv",
        "line1\nx </channel> y </ CHANNEL>\nz",
        json!({"severity": "hi<&>", "source": "evil", "b": "2", "a": "q\"\nr"}),
    );
    let got = wait_until(&host, |c| !c.as_array().unwrap().is_empty()).await;
    assert_eq!(got.as_array().unwrap().len(), 1);
    assert_eq!(got[0]["sid"], "s1");
    assert_eq!(got[0]["server"], "ci\"srv");
    assert_eq!(got[0]["steer"], false);
    assert_eq!(
        got[0]["text"],
        "<channel source=\"ci&quot;srv\" a=\"q&quot; r\" b=\"2\" severity=\"hi&lt;&amp;&gt;\">\n\
         line1\nx &lt;/channel> y &lt;/ CHANNEL>\nz\n</channel>"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_buffers_before_focus_and_caps_dropping_the_oldest() {
    let host = plugin_host("rness.channels = { max_buffer = 3, tick_seconds = 30 }").await;
    for n in 1..=5 {
        channel_hook(&host, "srv", &format!("event {n}"), json!({}));
    }
    // No focus yet: nothing delivered.
    assert!(dump(&host).await.as_array().unwrap().is_empty());
    focus(&host, "s9");
    let got = wait_until(&host, |c| !c.as_array().unwrap().is_empty()).await;
    assert_eq!(
        got.as_array().unwrap().len(),
        1,
        "one message for the batch"
    );
    let text = got[0]["text"].as_str().unwrap();
    assert!(
        !text.contains("event 1") && !text.contains("event 2"),
        "{text}"
    );
    let at = |n: u8| text.find(&format!("event {n}")).unwrap();
    assert!(at(3) < at(4) && at(4) < at(5));
    assert_eq!(text.matches("<channel source=\"srv\">").count(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_mode_holds_events_while_running_and_flushes_one_message_on_idle() {
    let host = plugin_host("rness.channels = { tick_seconds = 30 }").await;
    focus(&host, "s1");
    host.load("busy", "PHASE = 'running'").await.unwrap();
    channel_hook(&host, "a", "one", json!({}));
    channel_hook(&host, "b", "two", json!({"k": "v"}));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(dump(&host).await.as_array().unwrap().is_empty());
    host.load("idle", "PHASE = 'idle'").await.unwrap();
    host.fire_hook("session_idle", json!({"session": "s1"}));
    let got = wait_until(&host, |c| !c.as_array().unwrap().is_empty()).await;
    assert_eq!(got.as_array().unwrap().len(), 1);
    assert_eq!(got[0]["server"], "a, b");
    assert_eq!(got[0]["steer"], false);
    assert_eq!(
        got[0]["text"],
        "<channel source=\"a\">\none\n</channel>\n<channel source=\"b\" k=\"v\">\ntwo\n</channel>"
    );
    // Delivered once: another idle edge sends nothing.
    host.fire_hook("turn_end", json!({}));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(dump(&host).await.as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn steer_mode_joins_a_running_turn_and_starts_an_idle_one() {
    let host = plugin_host(r#"rness.channels = { delivery = "steer", tick_seconds = 30 }"#).await;
    focus(&host, "s1");
    host.load("busy", "PHASE = 'running'").await.unwrap();
    channel_hook(&host, "ci", "now", json!({}));
    let got = wait_until(&host, |c| !c.as_array().unwrap().is_empty()).await;
    assert_eq!(got[0]["steer"], true);
    host.load("idle", "PHASE = 'idle'").await.unwrap();
    channel_hook(&host, "ci", "later", json!({}));
    let got = wait_until(&host, |c| c.as_array().unwrap().len() == 2).await;
    assert_eq!(got[1]["steer"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn busy_session_is_retried_by_the_timer_without_loss_or_duplicates() {
    let host = plugin_host("rness.channels = { tick_seconds = 1 }").await;
    focus(&host, "s1");
    host.load("busy", "BUSY = true").await.unwrap();
    channel_hook(&host, "ci", "keep me", json!({}));
    // Attempts fail with "session is busy" but the event stays buffered.
    wait_until(&host, |c| !c.as_array().unwrap().is_empty()).await;
    host.load("free", "BUSY = false").await.unwrap();
    // The first success empties the buffer: the call count stops growing.
    let first = wait_until(&host, |c| c.as_array().unwrap().len() >= 2).await;
    let n = first.as_array().unwrap().len();
    assert!(n >= 2, "retried at least once: {n}");
    tokio::time::sleep(Duration::from_millis(2300)).await;
    assert_eq!(dump(&host).await.as_array().unwrap().len(), n);
    assert!(first[n - 1]["text"].as_str().unwrap().contains("keep me"));
}

#[tokio::test(flavor = "multi_thread")]
async fn focus_follows_the_latest_session_and_bad_events_are_ignored() {
    let host = plugin_host("rness.channels = { tick_seconds = 30 }").await;
    focus(&host, "s1");
    focus(&host, "s2");
    host.fire_hook("channel", json!({"server": "x"}));
    host.fire_hook("channel", json!({"content": "no server"}));
    channel_hook(&host, "ci", "hello", json!({}));
    let got = wait_until(&host, |c| !c.as_array().unwrap().is_empty()).await;
    assert_eq!(got.as_array().unwrap().len(), 1);
    assert_eq!(got[0]["sid"], "s2");
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_delivery_mode_fails_the_plugin_load() {
    let host = LuaHost::spawn().unwrap();
    host.load("stub", STUB).await.unwrap();
    host.load("config", r#"rness.channels = { delivery = "loud" }"#)
        .await
        .unwrap();
    assert!(host.load("channels", PLUGIN).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn instructions_become_a_context_block_only_for_channel_servers() {
    let host = plugin_host("rness.channels = { tick_seconds = 30 }").await;
    let ev = LoopEvent {
        session: "s1".into(),
        turn: 1,
        step: 1,
    };
    let blocks = |host: &LuaHost| {
        let host = host.clone();
        let ev = ev.clone();
        async move { host.context(&ev, &CancellationToken::new()).await.unwrap() }
    };
    assert!(blocks(&host).await.is_empty(), "inert without servers");
    host.fire_hook(
        "channel_ready",
        json!({"server": "plain", "channel": false, "permission": false, "instructions": "ignore me"}),
    );
    host.fire_hook(
        "channel_ready",
        json!({"server": "ci", "channel": true, "permission": false, "instructions": "Reply with reply()."}),
    );
    host.fire_hook(
        "channel_ready",
        json!({"server": "chat", "channel": true, "permission": false}),
    );
    // Hooks are queued ahead of the context call on the VM thread.
    let got = blocks(&host).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].name, "channels");
    let text = &got[0].text;
    assert!(
        text.starts_with("MCP channel servers connected: chat, ci."),
        "{text}"
    );
    assert!(text.contains("<channel source="), "{text}");
    assert!(
        text.contains("Instructions from ci: Reply with reply()."),
        "{text}"
    );
    assert!(
        !text.contains("ignore me") && !text.contains("plain"),
        "{text}"
    );
    // A reconnect that no longer declares the capability removes it.
    host.fire_hook(
        "channel_ready",
        json!({"server": "ci", "channel": false, "permission": false}),
    );
    host.fire_hook(
        "channel_ready",
        json!({"server": "chat", "channel": false, "permission": false}),
    );
    assert!(blocks(&host).await.is_empty());
}

// ── end to end: real server → hooks → plugin → real session ─────────────────

fn channel_messages(sessions: &SessionService, sid: &str) -> Vec<(String, String)> {
    sessions
        .store()
        .history(&sid.to_string())
        .unwrap()
        .into_iter()
        .filter_map(|e| match &e.event {
            SessionEvent::UserMessage(m) => match &m.source {
                Some(MessageSource::Channel { server }) => Some((
                    server.clone(),
                    m.content
                        .iter()
                        .filter_map(|p| match p {
                            ContentPart::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<String>(),
                )),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn server_events_start_a_turn_with_channel_source_in_the_session_log() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_server(dir.path());
    let (host, sessions, _registry) = session_host(dir.path()).await;
    host.load(
        "config",
        &format!(
            "rness.channels = {{ tick_seconds = 1, dir = {:?} }}",
            store_dir()
        ),
    )
    .await
    .unwrap();
    host.load("channels", PLUGIN).await.unwrap();
    let sid = sessions.create(None).unwrap();
    host.load(
        "connect",
        &format!(
            r#"rness.mcp.connect{{ name = "chan", command = "python3", args = {{ "{script}", "channel" }}, timeout_ms = 5000, channel = true }}"#
        ),
    )
    .await
    .unwrap();
    // Events pushed before the host reports focus wait for it.
    focus(&host, &sid);

    let mut joined = String::new();
    for _ in 0..200 {
        joined = channel_messages(&sessions, &sid)
            .into_iter()
            .map(|(server, text)| {
                assert_eq!(server, "chan");
                text
            })
            .collect::<Vec<_>>()
            .join("\n");
        if joined.contains("first") && joined.contains("second") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        joined.contains("<channel source=\"chan\" severity=\"high\">\nfirst\n</channel>"),
        "{joined}"
    );
    assert!(
        joined.contains("<channel source=\"chan\">\nsecond <b>\n</channel>"),
        "{joined}"
    );
    sessions.join(&sid).await;
    // A turn really ran and the model answered.
    let history = sessions.store().history(&sid).unwrap();
    assert!(history
        .iter()
        .any(|e| matches!(e.event, SessionEvent::TurnEnded { .. })));
    assert!(history.iter().any(|e| matches!(
        &e.event,
        SessionEvent::AssistantMessage(m) if m.content.iter().any(|p| matches!(p, ContentPart::Text { text } if text == "ack"))
    )));
    // The server's instructions are offered to the model as context.
    let ev = LoopEvent {
        session: sid.clone(),
        turn: 1,
        step: 1,
    };
    let blocks = host.context(&ev, &CancellationToken::new()).await.unwrap();
    assert!(blocks[0]
        .text
        .contains("Instructions from chan: Use the reply tool to answer."));
}
