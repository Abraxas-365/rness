//! Channel plumbing against a REAL child process: the notification sink sees
//! the initialize result and server notifications in order, keeps
//! `tools/list_changed` to itself, survives `reconnect`, and
//! `notify_server` reaches the server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rness_engine::tools::ToolRegistry;
use rness_mcp::{McpConnection, NotificationSink, Notifications, ServerInit, StdioServer};
use serde_json::{json, Value};

const SERVER: &str = r#"
import json, sys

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
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}, "experimental": {"claude/channel": {}, "claude/channel/permission": {}}},
            "instructions": "Reply with the reply tool.",
            "serverInfo": {"name": "chan", "version": "9"}}})
    elif method == "notifications/initialized":
        send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        channel("first", {"severity": "high", "bad-key": "dropped"})
        channel("second")
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": []}})
    elif mid is None and method:
        # Any other client notification is echoed back as a channel event.
        channel("echo " + method + " " + json.dumps(msg.get("params"), sort_keys=True))
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no such method"}})
"#;

#[derive(Default)]
struct Recorder {
    log: Mutex<Vec<String>>,
    inits: Mutex<Vec<ServerInit>>,
}

impl Notifications for Recorder {
    fn initialized(&self, init: &ServerInit) {
        self.log.lock().unwrap().push("init".into());
        self.inits.lock().unwrap().push(init.clone());
    }
    fn notification(&self, method: &str, params: &Value) {
        self.log.lock().unwrap().push(format!(
            "{method} {}",
            params.get("content").and_then(Value::as_str).unwrap_or("")
        ));
    }
}

fn spec(dir: &std::path::Path) -> StdioServer {
    let script = dir.join("server.py");
    std::fs::write(&script, SERVER).unwrap();
    StdioServer {
        name: "chan".into(),
        command: "python3".into(),
        args: vec![script.to_string_lossy().into_owned()],
        env: vec![],
        cwd: None,
        timeout: Duration::from_secs(5),
    }
}

async fn wait_for(recorder: &Recorder, count: usize) -> Vec<String> {
    for _ in 0..200 {
        {
            let log = recorder.log.lock().unwrap();
            if log.len() >= count {
                return log.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out; got {:?}", recorder.log.lock().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_sees_init_then_channel_events_in_order_without_list_changed() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder::default());
    let sink: NotificationSink = recorder.clone();
    let conn = McpConnection::connect_with(spec(dir.path()), Some(sink))
        .await
        .unwrap();

    let log = wait_for(&recorder, 3).await;
    assert_eq!(
        log,
        vec![
            "init",
            "notifications/claude/channel first",
            "notifications/claude/channel second",
        ]
    );
    // The meta object reaches the sink untouched (validation is the host's job).
    let init = recorder.inits.lock().unwrap()[0].clone();
    assert!(init.experimental("claude/channel"));
    assert!(init.experimental("claude/channel/permission"));
    assert!(!init.experimental("claude/other"));
    assert_eq!(
        init.instructions.as_deref(),
        Some("Reply with the reply tool.")
    );
    assert_eq!(init.server_info["name"], "chan");
    assert!(conn.server_init().experimental("claude/channel"));
    // tools/list_changed stayed internal.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!recorder
        .log
        .lock()
        .unwrap()
        .iter()
        .any(|entry| entry.contains("list_changed")));
}

#[tokio::test(flavor = "multi_thread")]
async fn notify_server_reaches_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder::default());
    let conn = McpConnection::connect_with(spec(dir.path()), Some(recorder.clone()))
        .await
        .unwrap();
    wait_for(&recorder, 3).await;
    conn.notify_server(
        "notifications/claude/channel/permission",
        json!({"request_id": "abcde", "behavior": "allow"}),
    )
    .await
    .unwrap();
    let log = wait_for(&recorder, 4).await;
    assert_eq!(
        log[3],
        r#"notifications/claude/channel echo notifications/claude/channel/permission {"behavior": "allow", "request_id": "abcde"}"#
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_survives_reconnect_and_sees_a_fresh_init() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(ToolRegistry::default());
    let recorder = Arc::new(Recorder::default());
    let conn = McpConnection::connect_with(spec(dir.path()), Some(recorder.clone()))
        .await
        .unwrap();
    wait_for(&recorder, 3).await;

    let fresh = conn.reconnect(&registry).await.unwrap();
    let log = wait_for(&recorder, 6).await;
    assert_eq!(log[3], "init");
    assert_eq!(log[4], "notifications/claude/channel first");
    assert_eq!(log[5], "notifications/claude/channel second");
    assert_eq!(recorder.inits.lock().unwrap().len(), 2);
    // The old connection is closed; the new one still reaches the server.
    fresh
        .notify_server("notifications/x", json!({"n": 1}))
        .await
        .unwrap();
    assert!(wait_for(&recorder, 7).await[6].contains("echo notifications/x"));
    assert!(conn
        .notify_server("notifications/x", json!({}))
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_without_a_sink_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let conn = McpConnection::connect(spec(dir.path())).await.unwrap();
    assert!(conn.server_init().experimental("claude/channel"));
}

/// Permission-relay peer: argv[1] is the JSON value declared for
/// `claude/channel/permission` (or "absent"). A `permission_request` is
/// answered with the verdict named by the request's `tool_name` (`allow` /
/// `deny`), plus a stale id and a duplicate, like a chatty real bridge.
const PERMISSION_SERVER: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def verdict(request_id, behavior):
    send({"jsonrpc": "2.0", "method": "notifications/claude/channel/permission",
          "params": {"request_id": request_id, "behavior": behavior}})

experimental = {"claude/channel": {}}
if sys.argv[1] != "absent":
    experimental["claude/channel/permission"] = json.loads(sys.argv[1])

for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}, "experimental": experimental},
            "serverInfo": {"name": "perm", "version": "1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": []}})
    elif method == "notifications/claude/channel/permission_request":
        p = msg["params"]
        send({"jsonrpc": "2.0", "method": "notifications/claude/channel",
              "params": {"content": "got " + json.dumps(p, sort_keys=True)}})
        verdict("zzzzz", "allow")
        verdict(p["request_id"], p["tool_name"])
        verdict(p["request_id"], "deny")
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no such method"}})
"#;

fn permission_spec(dir: &std::path::Path, capability: &str) -> StdioServer {
    let script = dir.join("perm.py");
    std::fs::write(&script, PERMISSION_SERVER).unwrap();
    StdioServer {
        name: "perm".into(),
        command: "python3".into(),
        args: vec![script.to_string_lossy().into_owned(), capability.into()],
        env: vec![],
        cwd: None,
        timeout: Duration::from_secs(5),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_capability_is_declared_by_object_or_true_but_not_false_or_absent() {
    for (declared, expected) in [
        ("{}", true),
        (r#"{"x": 1}"#, true),
        ("true", true),
        ("false", false),
        ("null", false),
        ("absent", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let conn = McpConnection::connect(permission_spec(dir.path(), declared))
            .await
            .unwrap();
        let init = conn.server_init();
        assert!(init.experimental("claude/channel"));
        assert_eq!(
            init.experimental("claude/channel/permission"),
            expected,
            "declared {declared}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_request_reaches_the_server_and_verdicts_return_through_the_sink() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = Arc::new(Recorder::default());
    let conn =
        McpConnection::connect_with(permission_spec(dir.path(), "{}"), Some(recorder.clone()))
            .await
            .unwrap();
    wait_for(&recorder, 1).await;
    let params = json!({
        "request_id": "abcde",
        "tool_name": "deny",
        "description": "Run shell command",
        "input_preview": r#"{"command": "ls"}"#,
    });
    conn.notify_server(
        "notifications/claude/channel/permission_request",
        params.clone(),
    )
    .await
    .unwrap();

    // init + echo of the exact params + three verdicts, in the server's order.
    let log = wait_for(&recorder, 5).await;
    let echoed = log[1]
        .strip_prefix("notifications/claude/channel got ")
        .expect("the server echoes the request it received");
    assert_eq!(serde_json::from_str::<Value>(echoed).unwrap(), params);
    assert!(log[2].starts_with("notifications/claude/channel/permission"));
}
