//! The permission relay half of `plugins/channels.lua` against stubbed
//! `rness.mcp.notify` / `rness.approval.resolve`: which servers are asked,
//! the request text a remote approver sees (sanitized, masked, elided), id
//! rules and verdict handling. The real engine + real server chain is in
//! `channels_permission.rs`.

use std::time::Duration;

use rness_lua::plugin_host::LuaHost;
use serde_json::{json, Value};

const PLUGIN: &str = include_str!("../../../flavors/default/plugins/channels.lua");

const STUB: &str = r#"
    sent, resolved, DOWN = {}, {}, {}
    rness.session = { phase = function() return "idle" end, channel = function() return "started" end }
    rness.mcp = {
      notify = function(name, method, params)
        if DOWN[name] then error("mcp server '" .. name .. "' is not connected") end
        sent[#sent + 1] = { server = name, method = method, params = params }
        return true
      end,
    }
    rness.approval = {
      resolve = function(ticket, behavior)
        resolved[#resolved + 1] = { ticket = ticket, behavior = behavior }
        return true
      end,
    }
    rness.tool.register { name = "dump", run = function()
      return rness.json.encode({ sent = sent, resolved = resolved })
    end }
"#;

async fn start(config: &str) -> LuaHost {
    let host = LuaHost::spawn().unwrap();
    host.load("stub", STUB).await.unwrap();
    let dir = tempfile::tempdir().unwrap().keep();
    host.load(
        "config",
        &format!(
            "rness.channels = {{ tick_seconds = 30, dir = {:?}, {config} }}",
            dir.display().to_string()
        ),
    )
    .await
    .unwrap();
    host.load("channels", PLUGIN).await.unwrap();
    host
}

async fn dump(host: &LuaHost) -> Value {
    let out = host.call_tool("dump", json!({})).await.unwrap();
    // Empty Lua tables encode as `{}`; normalize to arrays.
    let mut doc: Value = serde_json::from_str(&out).unwrap();
    for key in ["sent", "resolved"] {
        if !doc[key].is_array() {
            doc[key] = json!([]);
        }
    }
    doc
}

fn ready(host: &LuaHost, server: &str, channel: bool, permission: bool) {
    host.fire_hook(
        "channel_ready",
        json!({"server": server, "channel": channel, "permission": permission}),
    );
}

fn open(host: &LuaHost, ticket: u64, tool: &str, args: Value) {
    host.fire_hook(
        "approval_open",
        json!({"ticket": ticket, "session": "s1", "call": format!("c{ticket}"), "tool": tool, "args": args}),
    );
}

fn close(host: &LuaHost, ticket: u64) {
    host.fire_hook(
        "approval_close",
        json!({"ticket": ticket, "session": "s1", "call": format!("c{ticket}")}),
    );
}

fn verdict(host: &LuaHost, server: &str, id: &str, behavior: &str) {
    host.fire_hook(
        "channel_permission",
        json!({"server": server, "request_id": id, "behavior": behavior}),
    );
}

const REQUEST: &str = "notifications/claude/channel/permission_request";

#[tokio::test(flavor = "multi_thread")]
async fn only_channel_servers_with_the_permission_capability_are_asked() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    ready(&host, "capable2", true, true);
    ready(&host, "chat-only", true, false);
    ready(&host, "no-channel", false, false);
    // permission without channel never qualifies (the server did not
    // declare claude/channel, so it is not a channel server at all).
    ready(&host, "odd", false, true);
    open(
        &host,
        1,
        "Bash",
        json!({"command": "ls", "description": "List files"}),
    );
    let got = dump(&host).await;
    let sent = got["sent"].as_array().unwrap();
    assert_eq!(
        sent.iter()
            .map(|s| s["server"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["capable", "capable2"]
    );
    assert!(sent.iter().all(|s| s["method"] == REQUEST));
    assert_eq!(sent[0]["params"], sent[1]["params"], "one id, one text");
    let params = &sent[0]["params"];
    let id = params["request_id"].as_str().unwrap();
    assert_eq!(id.len(), 5);
    assert!(
        id.chars().all(|c| c.is_ascii_lowercase() && c != 'l'),
        "{id}"
    );
    assert_eq!(params["tool_name"], "Bash");
    assert_eq!(params["description"], "List files");
    assert_eq!(
        params["input_preview"],
        r#"{"command": "ls", "description": "List files"}"#
    );
    assert_eq!(
        params.as_object().unwrap().len(),
        4,
        "exactly the four spec fields"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_to_ask_means_no_traffic_and_verdicts_resolve_nothing() {
    let host = start("").await;
    ready(&host, "chat-only", true, false);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    verdict(&host, "chat-only", "abcde", "allow");
    let got = dump(&host).await;
    assert!(got["sent"].as_array().unwrap().is_empty());
    assert!(got["resolved"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_relay_false_never_asks_and_never_listens() {
    let host = start("permission_relay = false").await;
    ready(&host, "capable", true, true);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    verdict(&host, "capable", "abcde", "allow");
    let got = dump(&host).await;
    assert!(got["sent"].as_array().unwrap().is_empty());
    assert!(got["resolved"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_matching_verdict_resolves_that_ticket_once() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    open(&host, 41, "Write", json!({"path": "/tmp/x"}));
    open(&host, 42, "Bash", json!({"command": "pwd"}));
    let sent = dump(&host).await["sent"].as_array().unwrap().clone();
    assert_eq!(sent.len(), 2);
    let first = sent[0]["params"]["request_id"].as_str().unwrap().to_owned();
    let second = sent[1]["params"]["request_id"].as_str().unwrap().to_owned();
    assert_ne!(first, second);

    // Answer the SECOND request: only ticket 42 resolves.
    verdict(&host, "capable", &second, "deny");
    // Duplicate (and contradicting) verdicts for it are ignored.
    verdict(&host, "capable", &second, "allow");
    verdict(&host, "capable", &second, "deny");
    let got = dump(&host).await;
    assert_eq!(got["resolved"], json!([{"ticket": 42, "behavior": "deny"}]));

    // The other request is still open and independent.
    verdict(&host, "capable", &first, "allow");
    let got = dump(&host).await;
    assert_eq!(
        got["resolved"],
        json!([{"ticket": 42, "behavior": "deny"}, {"ticket": 41, "behavior": "allow"}])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_stale_malformed_and_foreign_verdicts_are_ignored() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    ready(&host, "bystander", true, true);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    let id = dump(&host).await["sent"][0]["params"]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Unknown id.
    verdict(&host, "capable", "zzzzz", "allow");
    // Right id, bad behavior.
    verdict(&host, "capable", &id, "maybe");
    host.fire_hook(
        "channel_permission",
        json!({"server": "capable", "request_id": 7, "behavior": "allow"}),
    );
    host.fire_hook("channel_permission", json!({"server": "capable"}));
    host.fire_hook("channel_permission", json!("junk"));
    assert!(dump(&host).await["resolved"].as_array().unwrap().is_empty());

    // A request closed by the engine (answered locally) is gone: a late
    // verdict for it is ignored, whatever it says.
    close(&host, 1);
    verdict(&host, "capable", &id, "allow");
    assert!(dump(&host).await["resolved"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_verdict_from_a_server_that_was_not_asked_is_ignored() {
    let host = start("").await;
    ready(&host, "asked", true, true);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    // This server qualifies only after the request opened and then LOSES the
    // capability again before answering; its verdict must not count.
    ready(&host, "late", true, true);
    ready(&host, "late", true, false);
    let id = dump(&host).await["sent"][0]["params"]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    verdict(&host, "late", &id, "allow");
    verdict(&host, "stranger", &id, "allow");
    assert!(dump(&host).await["resolved"].as_array().unwrap().is_empty());
    verdict(&host, "asked", &id, "allow");
    assert_eq!(dump(&host).await["resolved"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn ids_are_unique_in_the_alphabet_and_never_reused() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    for ticket in 1..=300u64 {
        open(&host, ticket, "Bash", json!({"command": "ls"}));
        if ticket % 2 == 0 {
            close(&host, ticket);
        }
    }
    let sent = dump(&host).await["sent"].as_array().unwrap().clone();
    assert_eq!(sent.len(), 300);
    let mut ids = std::collections::HashSet::new();
    for s in &sent {
        let id = s["params"]["request_id"].as_str().unwrap();
        assert!(
            id.len() == 5 && id.bytes().all(|b| b.is_ascii_lowercase() && b != b'l'),
            "{id}"
        );
        assert!(ids.insert(id.to_owned()), "id repeated: {id}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reconnected_server_is_asked_again_with_the_same_id() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    open(&host, 2, "Bash", json!({"command": "pwd"}));
    close(&host, 2); // already answered: not repeated
    let first = dump(&host).await["sent"].as_array().unwrap().clone();
    assert_eq!(first.len(), 2);
    ready(&host, "capable", true, true); // reconnect
    let sent = dump(&host).await["sent"].as_array().unwrap().clone();
    assert_eq!(sent.len(), 3, "only the still-open request is repeated");
    assert_eq!(sent[2]["params"], first[0]["params"]);
    // The re-asked request answers normally.
    verdict(
        &host,
        "capable",
        sent[2]["params"]["request_id"].as_str().unwrap(),
        "allow",
    );
    assert_eq!(
        dump(&host).await["resolved"],
        json!([{"ticket": 1, "behavior": "allow"}])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_starts_qualifying_mid_request_joins_it_and_a_down_one_does_not_break_it() {
    let host = start("").await;
    ready(&host, "early", true, true);
    host.load("down", "DOWN.flaky = true").await.unwrap();
    ready(&host, "flaky", true, true);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    let got = dump(&host).await["sent"].as_array().unwrap().clone();
    assert_eq!(
        got.len(),
        1,
        "the unreachable server is skipped without failing the call"
    );
    assert_eq!(got[0]["server"], "early");
    host.load("up", "DOWN.flaky = nil").await.unwrap();
    ready(&host, "flaky", true, true); // it came back
    let got = dump(&host).await["sent"].as_array().unwrap().clone();
    assert_eq!(got.len(), 2);
    assert_eq!(got[1]["server"], "flaky");
    let id = got[1]["params"]["request_id"].as_str().unwrap();
    verdict(&host, "flaky", id, "deny");
    assert_eq!(
        dump(&host).await["resolved"],
        json!([{"ticket": 1, "behavior": "deny"}])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn request_text_is_sanitized_masked_and_bounded() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    let long = "x".repeat(10_000);
    let multibyte = "é".repeat(4_000);
    let args = json!({
        "command": "echo \u{202E}evil\u{200B}zero\u{2066}iso\u{FEFF}\tTAB\n\nline  ‘quoted’ “dq” ‹angle›",
        "description": "Deploy \u{202E}now\u{202C}\n  safely",
        "env": "TOKEN=sk-abcdefghijklmnopqrstuvwxyz0123 GH=ghp_abcdefghijklmnopqrstuvwxyz0123456789 AWS=AKIAABCDEFGHIJKLMNOP end",
        "long": long,
        "wide": multibyte,
        "n": 3,
        "flag": true,
        "nested": {"a": [1, 2]},
        "weird \u{202E}key": "v",
    });
    open(&host, 1, "Bash", args);
    let got = dump(&host).await;
    let params = &got["sent"][0]["params"];
    assert_eq!(params["description"], "Deploy now safely");
    let preview = params["input_preview"].as_str().unwrap();
    for bad in [
        '\u{202E}', '\u{200B}', '\u{2066}', '\u{FEFF}', '\u{2018}', '\u{201C}', '\u{2039}', '\t',
        '\n',
    ] {
        assert!(!preview.contains(bad), "{bad:?} leaked into {preview:.200}");
    }
    assert!(
        preview.contains("echo evilzeroiso TAB line 'quoted' \\\"dq\\\" <angle>"),
        "{preview:.300}"
    );
    assert!(preview.contains("[REDACTED]"));
    for secret in [
        "sk-abcdefghijklmnop",
        "ghp_abcdefghijklmnop",
        "AKIAABCDEFGHIJKLMNOP",
    ] {
        assert!(!preview.contains(secret), "{secret} not masked");
    }
    assert!(preview.contains("TOKEN=[REDACTED]") && preview.contains("end"));
    // Per-field cap of 3,500 code points with the counted marker.
    assert!(
        preview.contains("⋯ 6500 code points elided ⋯"),
        "{}",
        &preview[..200.min(preview.len())]
    );
    assert!(
        preview.contains("⋯ 500 code points elided ⋯"),
        "multibyte counts code points"
    );
    assert!(preview.contains(r#""n": 3"#) && preview.contains(r#""flag": true"#));
    assert!(
        preview.contains(r#""nested": {"a":[1,2]}"#),
        "{preview:.400}"
    );
    assert!(preview.contains(r#""weird key": "v""#));
    assert!(
        preview.chars().count() < 3 * 3_500 + 2_000,
        "bounded overall"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn description_falls_back_to_a_constant_for_bash_and_the_tool_name_otherwise() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    open(
        &host,
        2,
        "Bash",
        json!({"command": "ls", "description": "   "}),
    );
    open(
        &host,
        3,
        "Write",
        json!({"path": "/x", "description": "ignored? no: used"}),
    );
    open(&host, 4, "Edit", json!({"path": "/x"}));
    open(&host, 5, "mcp__srv__do", json!("not a table"));
    let sent = dump(&host).await["sent"].as_array().unwrap().clone();
    let d = |i: usize| {
        sent[i]["params"]["description"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(d(0), "Run shell command");
    assert_eq!(d(1), "Run shell command");
    assert_eq!(d(2), "ignored? no: used");
    assert_eq!(d(3), "Use the Edit tool");
    assert_eq!(d(4), "Use the mcp__srv__do tool");
    assert_eq!(sent[3]["params"]["tool_name"], "Edit");
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_open_and_close_events_are_harmless() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    host.fire_hook("approval_open", json!("junk"));
    host.fire_hook("approval_open", json!({"tool": "Bash"}));
    host.fire_hook("approval_close", json!({}));
    host.fire_hook("approval_close", json!("junk"));
    close(&host, 999);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(dump(&host).await["sent"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn hot_reload_keeps_open_requests_answerable() {
    let host = start("").await;
    ready(&host, "capable", true, true);
    open(&host, 1, "Bash", json!({"command": "ls"}));
    let id = dump(&host).await["sent"][0]["params"]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(host.unload("channels").await.unwrap());
    host.load("channels", PLUGIN).await.unwrap();
    verdict(&host, "capable", &id, "allow");
    assert_eq!(
        dump(&host).await["resolved"],
        json!([{"ticket": 1, "behavior": "allow"}])
    );
    // ... and the reloaded plugin does not double-handle events.
    open(&host, 2, "Bash", json!({"command": "pwd"}));
    assert_eq!(dump(&host).await["sent"].as_array().unwrap().len(), 2);
}
