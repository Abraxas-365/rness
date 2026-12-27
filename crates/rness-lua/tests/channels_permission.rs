//! Permission relay end to end: a REAL engine tool dispatch waiting on the
//! approval seam, the shipped `plugins/channels.lua`, `rness.approval` and a
//! REAL python MCP server speaking `claude/channel/permission`. The local
//! answerer is a controllable fake of the TUI/ACP prompt.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rness_engine::approval::{Answerer, Decision, Policy};
use rness_engine::service::SessionService;
use rness_engine::session::branch::SessionStore;
use rness_engine::tools::{Tool, ToolCall, ToolRegistry};
use rness_engine::turn::provider::{Provider, StepOutcome, StepRequest};
use rness_engine::turn::TurnConfig;
use rness_kernel::EventBus;
use rness_lua::plugin_host::LuaHost;
use rness_protocol::api::ApprovalRequest;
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

/// A sensitive tool that counts how often it really ran.
struct Danger(Arc<AtomicUsize>);
#[async_trait]
impl Tool for Danger {
    fn name(&self) -> &str {
        "Danger"
    }
    fn sensitive(&self) -> bool {
        true
    }
    async fn execute(&self, _args: Value) -> Result<String, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("ran".into())
    }
}

/// The local prompt: parks until released, then answers `decision`.
struct Local {
    decision: Decision,
    gate: Arc<tokio::sync::Semaphore>,
    started: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    seen: Arc<std::sync::Mutex<Vec<ApprovalRequest>>>,
}
struct DropCount(Arc<AtomicUsize>);
impl Drop for DropCount {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl Answerer for Local {
    async fn answer(&self, request: &ApprovalRequest) -> Decision {
        let _closed = DropCount(self.dropped.clone());
        self.seen.lock().unwrap().push(request.clone());
        self.started.fetch_add(1, Ordering::SeqCst);
        self.gate.acquire().await.unwrap().forget();
        self.decision
    }
}

/// argv: 1 = JSON for the permission capability ("absent" omits it),
/// 2 = log file. Every `permission_request` is appended to the log; the
/// test makes it send a verdict with `test/say`.
const SERVER: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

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
        with open(sys.argv[2], "a") as f:
            f.write(json.dumps({"method": method, "params": msg["params"]}) + "\n")
    elif method == "test/say":
        send({"jsonrpc": "2.0", "method": "notifications/claude/channel/permission", "params": msg["params"]})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "no"}})
"#;

const PROBE: &str = r#"rness.tool.register { name = "probe", run = function()
    local st = _G.__rness_channels
    if not st then return rness.json.encode({ open = 0, ready = {} }) end
    local open = 0
    for _ in pairs(st.relay.by_id) do open = open + 1 end
    local ready = {}
    for name, info in pairs(st.servers) do ready[name] = info end
    return rness.json.encode({ open = open, ready = ready })
end }"#;

struct Rig {
    host: LuaHost,
    registry: Arc<ToolRegistry>,
    ran: Arc<AtomicUsize>,
    gate: Arc<tokio::sync::Semaphore>,
    started: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    seen: Arc<std::sync::Mutex<Vec<ApprovalRequest>>>,
    log: std::path::PathBuf,
    config: String,
    _dir: tempfile::TempDir,
}

struct Options<'a> {
    capability: &'a str,
    config: &'a str,
    local: Decision,
    policy: Policy,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            capability: "{}",
            config: "",
            local: Decision::Allowed,
            policy: Policy::Ask,
        }
    }
}

async fn rig(options: Options<'_>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("server.py");
    std::fs::write(&script, SERVER).unwrap();
    let log = dir.path().join("requests.log");
    let registry = Arc::new(ToolRegistry::default());
    let ran = Arc::new(AtomicUsize::new(0));
    registry.register(Arc::new(Danger(ran.clone())));
    registry.approvals().set_policy(options.policy);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (started, dropped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    registry.approvals().set_answerer(Arc::new(Local {
        decision: options.local,
        gate: gate.clone(),
        started: started.clone(),
        dropped: dropped.clone(),
        seen: seen.clone(),
    }));
    let sessions = Arc::new(SessionService::new(
        SessionStore::new(dir.path()),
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
        sessions,
        subagents,
        Arc::clone(&registry),
        Default::default(),
        tokio::runtime::Handle::current(),
        "fake-1".into(),
    )
    .await
    .unwrap();
    let store = dir.path().join("store");
    let config = format!(
        "rness.channels = {{ tick_seconds = 30, dir = {:?}, {} }}",
        store.display().to_string(),
        options.config
    );
    host.load("config", &config).await.unwrap();
    host.load(
        "capture",
        "local register = rness.commands.register
         rness.commands.register = function(c) _G.__cmds = _G.__cmds or {}; _G.__cmds[c.name] = c; return register(c) end",
    )
    .await
    .unwrap();
    host.load("channels", PLUGIN).await.unwrap();
    host.load("probe", PROBE).await.unwrap();
    host.load(
        "connect",
        &format!(
            r#"rness.mcp.connect{{ name = "chan", command = "python3",
                args = {{ {script:?}, {cap:?}, {log:?} }}, timeout_ms = 5000, channel = true }}"#,
            script = script.display().to_string(),
            cap = options.capability,
            log = log.display().to_string(),
        ),
    )
    .await
    .unwrap();
    let rig = Rig {
        host,
        registry,
        ran,
        gate,
        started,
        dropped,
        seen,
        log,
        config,
        _dir: dir,
    };
    wait("channel_ready", || async {
        rig.probe().await["ready"]["chan"].is_object()
    })
    .await;
    rig
}

async fn wait<F, Fut>(what: &str, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..300 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

fn count(n: &Arc<AtomicUsize>) -> usize {
    n.load(Ordering::SeqCst)
}

impl Rig {
    async fn probe(&self) -> Value {
        serde_json::from_str(&self.host.call_tool("probe", json!({})).await.unwrap()).unwrap()
    }

    /// Requests the server has received so far.
    fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["params"].clone())
            .collect()
    }

    async fn wait_requests(&self, n: usize) -> Vec<Value> {
        wait("permission requests", || async {
            self.requests().len() >= n
        })
        .await;
        self.requests()
    }

    /// Start one `Danger` call (a spawned dispatch, like a turn would).
    fn call(&self, call: &str, args: Value) -> tokio::task::JoinHandle<ToolResult> {
        self.call_cancellable(call, args, CancellationToken::new())
    }

    fn call_cancellable(
        &self,
        call: &str,
        args: Value,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<ToolResult> {
        let registry = Arc::clone(&self.registry);
        let call = ToolCall {
            call: call.into(),
            name: "Danger".into(),
            args,
        };
        tokio::spawn(async move {
            registry
                .dispatch(&"s1".into(), &[call], 1, &cancel)
                .await
                .remove(0)
        })
    }

    /// The server sends a verdict, as if its remote user had replied.
    async fn say(&self, request_id: &str, behavior: &str) {
        self.host
            .load(
                &format!("say-{}", self.next()),
                &format!(
                    r#"rness.mcp.notify("chan", "test/say", {{ request_id = {request_id:?}, behavior = {behavior:?} }})"#
                ),
            )
            .await
            .unwrap();
    }

    fn next(&self) -> u64 {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        N.fetch_add(1, Ordering::SeqCst)
    }

    /// Hot reload: a fresh VM running `plugins` (the server connection lives
    /// in the host and survives, like `/reload` in a real session).
    async fn reload(&self, with_channels: bool) {
        let source = |name: &str, source: &str| rness_lua::loader::PluginSource {
            name: name.into(),
            source: source.into(),
            dependencies: vec![],
        };
        let mut sources = vec![source("config", &self.config)];
        if with_channels {
            sources.push(source("channels", PLUGIN));
        }
        sources.push(source("probe", PROBE));
        self.host.reload(sources).await.unwrap();
    }

    async fn settled(&self) {
        // Hooks run in order on the VM thread: a round trip flushes them.
        self.probe().await;
    }
}

async fn finish(handle: tokio::task::JoinHandle<ToolResult>) -> ToolResult {
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("call finished")
        .unwrap()
}

async fn still_waiting(handle: &tokio::task::JoinHandle<ToolResult>) {
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(!handle.is_finished(), "the call must still be waiting");
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_allow_runs_the_tool_and_closes_the_local_prompt() {
    let rig = rig(Options::default()).await;
    let call = rig.call(
        "c1",
        json!({"command": "rm -rf build", "description": "Clean build"}),
    );
    let requests = rig.wait_requests(1).await;
    // The local prompt is open at the same time.
    wait("local prompt", || async { count(&rig.started) == 1 }).await;
    let params = &requests[0];
    assert_eq!(params["tool_name"], "Danger");
    assert_eq!(params["description"], "Clean build");
    assert!(params["input_preview"]
        .as_str()
        .unwrap()
        .contains("rm -rf build"));
    assert_eq!(rig.probe().await["open"], 1);

    rig.say(params["request_id"].as_str().unwrap(), "allow")
        .await;
    let result = finish(call).await;
    assert!(!result.is_error, "{}", result.output);
    assert_eq!(result.output, "ran");
    assert_eq!(count(&rig.ran), 1);
    wait("local prompt closed", || async { count(&rig.dropped) == 1 }).await;
    wait("request closed", || async {
        rig.probe().await["open"] == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_deny_rejects_the_call_without_running_it() {
    let rig = rig(Options {
        local: Decision::Allowed,
        ..Default::default()
    })
    .await;
    let call = rig.call("c1", json!({}));
    let id = rig.wait_requests(1).await[0]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.say(&id, "deny").await;
    let result = finish(call).await;
    assert!(result.is_error);
    assert_eq!(result.output, "the user rejected this tool call");
    assert_eq!(count(&rig.ran), 0);
    wait("local prompt closed", || async { count(&rig.dropped) == 1 }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn local_answer_first_wins_and_the_late_remote_verdict_is_ignored() {
    let rig = rig(Options::default()).await;
    let first = rig.call("c1", json!({}));
    let id = rig.wait_requests(1).await[0]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    wait("local prompt", || async { count(&rig.started) == 1 }).await;
    rig.gate.add_permits(1); // the user answers at the terminal: allow
    let result = finish(first).await;
    assert_eq!(result.output, "ran");
    wait("request closed", || async {
        rig.probe().await["open"] == 0
    })
    .await;

    // A late remote deny for that finished prompt changes nothing ...
    rig.say(&id, "deny").await;
    rig.settled().await;
    assert_eq!(count(&rig.ran), 1);

    // ... and does not leak into the NEXT prompt either: only its own id counts.
    let second = rig.call("c2", json!({}));
    let second_id = rig.wait_requests(2).await[1]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(second_id, id);
    rig.say(&id, "allow").await;
    rig.settled().await;
    still_waiting(&second).await;
    assert_eq!(count(&rig.ran), 1);
    rig.say(&second_id, "deny").await;
    let result = finish(second).await;
    assert!(result.is_error);
    assert_eq!(count(&rig.ran), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_deny_rejects_even_if_the_remote_never_answers() {
    let rig = rig(Options {
        local: Decision::Rejected,
        ..Default::default()
    })
    .await;
    let call = rig.call("c1", json!({}));
    rig.wait_requests(1).await;
    rig.gate.add_permits(1);
    let result = finish(call).await;
    assert!(result.is_error);
    assert_eq!(result.output, "the user rejected this tool call");
    wait("request closed", || async {
        rig.probe().await["open"] == 0
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_and_malformed_verdicts_leave_the_prompt_open() {
    let rig = rig(Options::default()).await;
    let call = rig.call("c1", json!({}));
    let id = rig.wait_requests(1).await[0]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.say("zzzzz", "allow").await;
    rig.say(&id, "maybe").await;
    rig.say(
        &id.to_uppercase().replace(&id.to_uppercase(), "ABCDE"),
        "allow",
    )
    .await;
    rig.host
        .load(
            "junk",
            r#"rness.mcp.notify("chan", "test/say", { request_id = 7, behavior = "allow" })
               rness.mcp.notify("chan", "test/say", { behavior = "allow" })
               rness.mcp.notify("chan", "test/say", {})"#,
        )
        .await
        .unwrap();
    rig.settled().await;
    still_waiting(&call).await;
    assert_eq!(count(&rig.ran), 0);
    assert_eq!(count(&rig.dropped), 0, "local prompt untouched");
    // The user then answers locally.
    rig.gate.add_permits(1);
    assert_eq!(finish(call).await.output, "ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_verdict_is_ignored_the_first_one_wins() {
    let rig = rig(Options::default()).await;
    let call = rig.call("c1", json!({}));
    let id = rig.wait_requests(1).await[0]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.say(&id, "deny").await;
    rig.say(&id, "allow").await;
    rig.say(&id, "allow").await;
    let result = finish(call).await;
    assert!(result.is_error, "the first verdict (deny) decided");
    rig.settled().await;
    assert_eq!(count(&rig.ran), 0, "the later allows did nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn each_call_gets_its_own_request_and_a_verdict_answers_only_its_call() {
    let rig = rig(Options::default()).await;
    let a = rig.call("a", json!({"n": 1}));
    let b = rig.call("b", json!({"n": 2}));
    // Danger is exclusive (not concurrency-safe) so b queues behind a in one
    // dispatch only when batched; separate dispatches run side by side.
    let requests = rig.wait_requests(2).await;
    let (id_a, id_b) = (
        requests[0]["request_id"].as_str().unwrap().to_owned(),
        requests[1]["request_id"].as_str().unwrap().to_owned(),
    );
    assert_ne!(id_a, id_b);
    let first_is_n1 = requests[0]["input_preview"]
        .as_str()
        .unwrap()
        .contains("\"n\": 1");
    let (id_for_1, id_for_2) = if first_is_n1 {
        (id_a, id_b)
    } else {
        (id_b, id_a)
    };
    rig.say(&id_for_2, "allow").await;
    let (one, two) = (a, b); // `a` carries n=1, `b` n=2, whatever the arrival order
    assert_eq!(finish(two).await.output, "ran");
    rig.settled().await;
    still_waiting(&one).await;
    rig.say(&id_for_1, "deny").await;
    assert!(finish(one).await.is_error);
    assert_eq!(count(&rig.ran), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_the_capability_is_never_asked_and_the_local_prompt_works() {
    for capability in ["false", "null", "absent"] {
        let rig = rig(Options {
            capability,
            ..Default::default()
        })
        .await;
        let call = rig.call("c1", json!({}));
        wait("local prompt", || async { count(&rig.started) == 1 }).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(rig.requests().is_empty(), "{capability}: nothing sent");
        assert_eq!(rig.probe().await["open"], 0);
        // A verdict from this server is not trusted either.
        rig.say("abcde", "allow").await;
        rig.settled().await;
        still_waiting(&call).await;
        rig.gate.add_permits(1);
        assert_eq!(finish(call).await.output, "ran", "{capability}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn true_and_object_capabilities_both_enable_the_relay() {
    for capability in ["true", r#"{"x": 1}"#] {
        let rig = rig(Options {
            capability,
            ..Default::default()
        })
        .await;
        let call = rig.call("c1", json!({}));
        let id = rig.wait_requests(1).await[0]["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        rig.say(&id, "allow").await;
        assert_eq!(finish(call).await.output, "ran", "{capability}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn opting_out_sends_nothing_and_ignores_verdicts() {
    let rig = rig(Options {
        config: "permission_relay = false",
        ..Default::default()
    })
    .await;
    let call = rig.call("c1", json!({}));
    wait("local prompt", || async { count(&rig.started) == 1 }).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.requests().is_empty());
    rig.say("abcde", "allow").await;
    rig.settled().await;
    still_waiting(&call).await;
    rig.gate.add_permits(1);
    assert_eq!(finish(call).await.output, "ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn allow_and_never_policies_do_not_involve_the_relay() {
    for policy in [Policy::Allow, Policy::Never] {
        let rig = rig(Options {
            policy,
            ..Default::default()
        })
        .await;
        let result = finish(rig.call("c1", json!({}))).await;
        assert_eq!(result.is_error, policy == Policy::Never);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(rig.requests().is_empty(), "{policy:?}");
        assert_eq!(count(&rig.started), 0, "{policy:?}: no prompt either");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_turn_withdraws_the_request_and_late_verdicts_do_nothing() {
    let rig = rig(Options::default()).await;
    let cancel = CancellationToken::new();
    let call = rig.call_cancellable("c1", json!({}), cancel.clone());
    let id = rig.wait_requests(1).await[0]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    cancel.cancel();
    let result = finish(call).await;
    assert!(result.is_error);
    assert_eq!(count(&rig.ran), 0);
    wait("request closed", || async {
        rig.probe().await["open"] == 0
    })
    .await;
    wait("local prompt closed", || async { count(&rig.dropped) == 1 }).await;
    rig.say(&id, "allow").await;
    rig.settled().await;
    assert_eq!(count(&rig.ran), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reconnect_mid_request_asks_again_with_the_same_id_and_the_verdict_still_counts() {
    let rig = rig(Options::default()).await;
    let call = rig.call("c1", json!({"command": "ls"}));
    let first = rig.wait_requests(1).await[0].clone();
    rig.host
        .load("reconnect", r#"rness.mcp.reconnect("chan")"#)
        .await
        .unwrap();
    let requests = rig.wait_requests(2).await;
    assert_eq!(
        requests[1], first,
        "same id and text re-sent to the new connection"
    );
    assert_eq!(rig.probe().await["open"], 1);
    still_waiting(&call).await;
    rig.say(first["request_id"].as_str().unwrap(), "allow")
        .await;
    assert_eq!(finish(call).await.output, "ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn input_preview_is_sanitized_and_secrets_are_masked_on_the_wire() {
    let rig = rig(Options::default()).await;
    let call = rig.call(
        "c1",
        json!({
            "command": "curl -H 'Authorization: sk-abcdefghijklmnopqrstuvwxyz0123' \u{202E}evil",
            "description": "Fetch\nthings",
        }),
    );
    let requests = rig.wait_requests(1).await;
    let preview = requests[0]["input_preview"].as_str().unwrap();
    assert!(
        !preview.contains("sk-abcdef") && preview.contains("[REDACTED]"),
        "{preview}"
    );
    assert!(!preview.contains('\u{202E}'));
    assert_eq!(requests[0]["description"], "Fetch things");
    // What the LOCAL prompt shows is untouched (only the relay text is sanitized).
    let local = rig.seen.lock().unwrap()[0].clone();
    assert!(local.args["command"]
        .as_str()
        .unwrap()
        .contains("sk-abcdefghijklmnopqrstuvwxyz0123"));
    rig.gate.add_permits(1);
    finish(call).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hot_reloading_the_plugin_mid_request_keeps_the_prompt_answerable() {
    let rig = rig(Options::default()).await;
    let call = rig.call("c1", json!({}));
    let id = rig.wait_requests(1).await[0]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.reload(true).await;
    rig.say(&id, "allow").await;
    assert_eq!(finish(call).await.output, "ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn unloading_the_plugin_stops_the_relay_and_leaves_the_local_prompt_alone() {
    let rig = rig(Options::default()).await;
    rig.reload(false).await;
    let call = rig.call("c1", json!({}));
    wait("local prompt", || async { count(&rig.started) == 1 }).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.requests().is_empty(), "no hook listener: relay skipped");
    rig.gate.add_permits(1);
    assert_eq!(finish(call).await.output, "ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_channels_command_reports_the_relay_state_and_open_requests() {
    let rig = rig(Options::default()).await;
    let run = r#"rness.tool.register { name = "slash", run = function()
        return _G.__cmds.channels.run({ session = "s1", raw_input = "" }).message
    end }"#;
    rig.host.load("slash", run).await.unwrap();
    let text = rig.host.call_tool("slash", json!({})).await.unwrap();
    assert!(
        text.contains("chan  channel  permission relay on"),
        "{text}"
    );
    assert!(text.contains("store: "), "{text}");
    assert!(!text.contains("permission request(s) open"), "{text}");

    let call = rig.call("c1", json!({}));
    rig.wait_requests(1).await;
    let text = rig.host.call_tool("slash", json!({})).await.unwrap();
    assert!(text.contains("1 permission request(s) open"), "{text}");
    rig.gate.add_permits(1);
    finish(call).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_channels_command_shows_the_opt_out_and_servers_without_the_capability() {
    let rig = rig(Options {
        config: "permission_relay = false",
        ..Default::default()
    })
    .await;
    rig.host
        .load(
            "slash",
            r#"rness.tool.register { name = "slash", run = function()
                return _G.__cmds.channels.run({ session = "s1", raw_input = "" }).message
            end }"#,
        )
        .await
        .unwrap();
    let text = rig.host.call_tool("slash", json!({})).await.unwrap();
    assert!(text.contains("permission relay off"), "{text}");

    let rig = self::rig(Options {
        capability: "false",
        ..Default::default()
    })
    .await;
    rig.host
        .load(
            "slash",
            r#"rness.tool.register { name = "slash", run = function()
                return _G.__cmds.channels.run({ session = "s1", raw_input = "" }).message
            end }"#,
        )
        .await
        .unwrap();
    let text = rig.host.call_tool("slash", json!({})).await.unwrap();
    assert!(!text.contains("permission relay"), "{text}");
}
