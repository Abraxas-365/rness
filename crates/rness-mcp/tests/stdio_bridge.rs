//! End-to-end against a REAL child process speaking MCP over stdio: a
//! tiny python server. Handshake, tools/list pagination, tools/call
//! (success + isError), and disconnect unregistering.

use std::sync::Arc;
use std::time::Duration;

use rness_engine::tools::ToolRegistry;
use rness_mcp::{McpConnection, StdioServer};

const FAKE_SERVER: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        cursor = msg.get("params", {}).get("cursor")
        if cursor is None:
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "greet", "description": "say hello", "inputSchema": {"type": "object", "properties": {"who": {"type": "string"}}}}], "nextCursor": "page2"}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "fail", "description": "always errors", "inputSchema": {"type": "object"}}]}})
    elif method == "tools/call":
        name = msg["params"]["name"]
        if name == "greet":
            who = msg["params"].get("arguments", {}).get("who", "?")
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "hola " + who}], "structuredContent": {"who": who}}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "boom"}], "isError": True}})
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no such method"}})
"#;

fn fake_server(dir: &std::path::Path) -> StdioServer {
    let script = dir.join("server.py");
    std::fs::write(&script, FAKE_SERVER).unwrap();
    StdioServer {
        name: "fake".into(),
        command: "python3".into(),
        args: vec![script.to_string_lossy().into_owned()],
        env: vec![],
        cwd: None,
        timeout: Duration::from_secs(5),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bridges_paginated_tools_and_calls_through() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Arc::new(ToolRegistry::default());
    let conn = McpConnection::connect(fake_server(dir.path()))
        .await
        .unwrap();

    let names = conn.bridge_tools(&registry).await.unwrap();
    assert_eq!(names, vec!["mcp__fake__greet", "mcp__fake__fail"]);
    assert!(registry.names().contains(&"mcp__fake__greet".to_string()));

    // Success path through the registry (as the dispatcher would).
    let tool = registry.get("mcp__fake__greet").unwrap();
    let out = tool
        .execute(serde_json::json!({ "who": "rness" }))
        .await
        .unwrap();
    assert_eq!(out, "hola rness");
    for who in ["rness".to_string(), "x".repeat(50 * 1024)] {
        let results = registry
            .dispatch(
                &"s".into(),
                &[rness_engine::tools::ToolCall {
                    call: "c".into(),
                    name: "mcp__fake__greet".into(),
                    args: serde_json::json!({"who":who}),
                }],
                1,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let metadata = results[0].presentation.as_ref().unwrap();
        assert_eq!(results[0].output, format!("hola {who}"));
        assert_eq!(metadata["kind"], "mcp");
        assert_eq!(metadata["truncated"], who.len() > 48 * 1024);
        if who.len() < 48 * 1024 {
            assert_eq!(metadata["structured_content"]["who"], who);
        } else {
            assert!(metadata.get("structured_content").is_none());
        }
    }

    // isError path: an Err result, not a panic.
    let tool = registry.get("mcp__fake__fail").unwrap();
    let err = tool.execute(serde_json::json!({})).await.unwrap_err();
    assert_eq!(err, "boom");

    // Disconnect unregisters everything it registered.
    conn.disconnect(&registry).await;
    assert!(!registry
        .names()
        .iter()
        .any(|n| n.starts_with("mcp__fake__")));
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_failure_is_a_loud_typed_error() {
    let result = McpConnection::connect(StdioServer {
        name: "ghost".into(),
        command: "/nonexistent/binary".into(),
        args: vec![],
        env: vec![],
        cwd: None,
        timeout: Duration::from_secs(1),
    })
    .await;
    let err = match result {
        Ok(_) => panic!("spawn should fail"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("ghost"));
}

/// A server that sends its own requests (ping, sampling) before answering a
/// call, answers with resource links/audio, and reports a configurable
/// protocol version. Replies to its requests are written to `replies.jsonl`.
const CHATTY_SERVER: &str = r#"
import json, sys
version = sys.argv[1]
replies = open(sys.argv[2], "a")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

pending = None
for line in sys.stdin:
    msg = json.loads(line)
    if "method" not in msg:
        replies.write(json.dumps(msg) + "\n"); replies.flush()
        if msg.get("id") == "s2" and pending is not None:
            send({"jsonrpc": "2.0", "id": pending, "result": {"content": [
                {"type": "text", "text": "x" * 60000},
                {"type": "resource_link", "uri": "file:///r.md", "name": "r.md"},
                {"type": "audio", "mimeType": "audio/wav", "data": "AAAA"}]}})
        continue
    mid, method = msg.get("id"), msg["method"]
    if method == "initialize":
        assert msg["params"]["protocolVersion"] == "2025-06-18", msg
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "chatty", "version": "0"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "look", "inputSchema": {"type": "object"}}]}})
    elif method == "tools/call":
        # Reuse id 1 on purpose: server request ids must not hit our pending table.
        pending = mid
        send({"jsonrpc": "2.0", "id": 1, "method": "ping"})
        send({"jsonrpc": "2.0", "id": "s2", "method": "sampling/createMessage", "params": {}})
"#;

fn chatty_server(dir: &std::path::Path, version: &str) -> StdioServer {
    let script = dir.join("chatty.py");
    std::fs::write(&script, CHATTY_SERVER).unwrap();
    StdioServer {
        name: "chatty".into(),
        command: "python3".into(),
        args: vec![
            script.to_string_lossy().into_owned(),
            version.into(),
            dir.join("replies.jsonl").to_string_lossy().into_owned(),
        ],
        env: vec![],
        cwd: None,
        timeout: Duration::from_secs(5),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_server_requests_are_answered_and_rich_content_is_described() {
    let dir = tempfile::tempdir().unwrap();
    let spill = tempfile::tempdir().unwrap();
    let registry = Arc::new(ToolRegistry::default());
    registry.set_spill_root(spill.path().to_path_buf());
    let conn = McpConnection::connect(chatty_server(dir.path(), "2025-11-25"))
        .await
        .unwrap();
    conn.bridge_tools(&registry).await.unwrap();
    let results = registry
        .dispatch(
            &"s".into(),
            &[rness_engine::tools::ToolCall {
                call: "c1".into(),
                name: "mcp__chatty__look".into(),
                args: serde_json::json!({}),
            }],
            1,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
    let result = &results[0];
    assert!(!result.is_error, "{}", result.output);
    // The server only answered after both of its requests were replied to.
    let replies: Vec<serde_json::Value> = std::fs::read_to_string(dir.path().join("replies.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Replies are written from independent tasks: order is not guaranteed.
    let reply = |id: serde_json::Value| {
        replies
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no reply for {id}: {replies:?}"))
    };
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(
        reply(serde_json::json!(1)),
        serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}})
    );
    assert_eq!(reply(serde_json::json!("s2"))["error"]["code"], -32601);
    // Oversized text is spilled by the registry; the tail keeps the descriptions.
    assert!(result.output.len() < 30_000, "{}", result.output.len());
    assert!(result.output.contains("spill"), "{}", &result.output[..200]);
    assert!(result
        .output
        .contains("[MCP resource link: uri=file:///r.md name=r.md]"));
    assert!(result
        .output
        .contains("[MCP audio omitted: mimeType=audio/wav"));
    conn.disconnect(&registry).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_rejects_an_unsupported_protocol_version() {
    let dir = tempfile::tempdir().unwrap();
    let err = match McpConnection::connect(chatty_server(dir.path(), "1999-01-01")).await {
        Ok(_) => panic!("unsupported version must fail the handshake"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("unsupported MCP protocol version"), "{err}");
}
