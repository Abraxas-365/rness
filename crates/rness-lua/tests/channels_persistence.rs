//! The durable channel buffer (`plugins/channels.lua`): write-through on every
//! change, restore after a restart (a brand-new VM over the same directory),
//! TTL and cap on load, exactly-once delivery, corrupt-store tolerance and
//! plugin hot reload. The session is a stub; delivery targets are observed
//! through its recorded calls.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rness_lua::plugin_host::LuaHost;
use serde_json::{json, Value};

const PLUGIN: &str = include_str!("../../../flavors/default/plugins/channels.lua");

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

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A "process": a fresh VM running the plugin over `dir`.
async fn start(dir: &Path, config: &str) -> LuaHost {
    let host = LuaHost::spawn().unwrap();
    host.load("stub", STUB).await.unwrap();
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

fn store(dir: &Path) -> PathBuf {
    dir.join("buffer.json")
}

fn stored(dir: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(store(dir)).expect("store file");
    let doc: Value = serde_json::from_str(&text).unwrap();
    doc["events"].as_array().unwrap().clone()
}

fn write_store(dir: &Path, events: Value) {
    std::fs::write(
        store(dir),
        serde_json::to_string(&json!({"version": 1, "events": events})).unwrap(),
    )
    .unwrap();
}

fn entry(server: &str, text: &str, ts: u64) -> Value {
    json!({"server": server, "text": text, "ts": ts})
}

async fn calls(host: &LuaHost) -> Vec<Value> {
    let out = host.call_tool("dump", json!({})).await.unwrap();
    serde_json::from_str::<Value>(&out)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

async fn wait_calls(host: &LuaHost, at_least: usize) -> Vec<Value> {
    for _ in 0..200 {
        let got = calls(host).await;
        if got.len() >= at_least {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out; got {:?}", calls(host).await);
}

async fn wait_for<F: FnMut() -> bool>(what: &str, mut done: F) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Let queued hooks run (they execute in order on the VM thread).
async fn settle(host: &LuaHost) {
    calls(host).await;
}

fn event(host: &LuaHost, server: &str, content: &str) {
    host.fire_hook(
        "channel",
        json!({"server": server, "content": content, "meta": {}}),
    );
}

fn focus(host: &LuaHost, session: &str) {
    host.fire_hook("session_focus", json!({"session": session}));
}

#[tokio::test(flavor = "multi_thread")]
async fn buffer_is_written_through_and_survives_a_restart_then_delivers_once() {
    let dir = tempfile::tempdir().unwrap();
    let first = start(dir.path(), "").await;
    event(&first, "ci", "build failed");
    event(&first, "chat", "ping");
    wait_for("store", || {
        store(dir.path()).exists() && stored(dir.path()).len() == 2
    })
    .await;
    let rows = stored(dir.path());
    assert_eq!(rows[0]["server"], "ci");
    assert!(rows[0]["text"]
        .as_str()
        .unwrap()
        .contains("<channel source=\"ci\">\nbuild failed\n</channel>"));
    assert!(rows[0]["ts"].as_u64().unwrap().abs_diff(now()) < 10);
    assert_eq!(rows[1]["server"], "chat");
    assert!(calls(&first).await.is_empty(), "no focus yet");
    drop(first); // the process dies

    // New process: nothing happens until a session is focused.
    let second = start(dir.path(), "").await;
    settle(&second).await;
    assert!(calls(&second).await.is_empty());
    assert_eq!(stored(dir.path()).len(), 2, "restoring does not consume");
    focus(&second, "s7");
    let got = wait_calls(&second, 1).await;
    assert_eq!(got.len(), 1, "one message for the batch");
    assert_eq!(got[0]["sid"], "s7");
    assert_eq!(got[0]["server"], "ci, chat");
    let text = got[0]["text"].as_str().unwrap();
    assert!(text.find("build failed").unwrap() < text.find("ping").unwrap());
    wait_for("store removal", || !store(dir.path()).exists()).await;
    drop(second);

    // A third start sees nothing left to deliver: exactly once.
    let third = start(dir.path(), "").await;
    focus(&third, "s7");
    settle(&third).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(calls(&third).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_events_wait_for_an_idle_session_and_a_busy_one_keeps_them_stored() {
    let dir = tempfile::tempdir().unwrap();
    write_store(dir.path(), json!([entry("ci", "kept", now())]));
    let host = start(dir.path(), "").await;
    host.load("busy", "PHASE = 'running'").await.unwrap();
    focus(&host, "s1");
    settle(&host).await;
    assert!(calls(&host).await.is_empty(), "running session: held");
    assert_eq!(stored(dir.path()).len(), 1);

    host.load("busy2", "PHASE = 'idle'; BUSY = true")
        .await
        .unwrap();
    host.fire_hook("session_idle", json!({"session": "s1"}));
    wait_calls(&host, 1).await;
    assert_eq!(
        stored(dir.path()).len(),
        1,
        "a failed (busy) delivery leaves the entry in the store"
    );
    host.load("free", "BUSY = false").await.unwrap();
    host.fire_hook("session_idle", json!({"session": "s1"}));
    wait_calls(&host, 2).await;
    wait_for("store removal", || !store(dir.path()).exists()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn entries_older_than_the_ttl_are_dropped_on_load() {
    let dir = tempfile::tempdir().unwrap();
    write_store(
        dir.path(),
        json!([
            entry("old", "stale news", now() - 3 * 3600),
            entry("new", "fresh news", now() - 60),
            entry("edge", "just inside", now() - 3500),
        ]),
    );
    let host = start(dir.path(), "ttl_seconds = 3600").await;
    settle(&host).await;
    let rows = stored(dir.path());
    assert_eq!(
        rows.iter()
            .map(|r| r["server"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["new", "edge"],
        "the expired entry is removed from the store on load"
    );
    focus(&host, "s1");
    let got = wait_calls(&host, 1).await;
    let text = got[0]["text"].as_str().unwrap();
    assert!(!text.contains("stale news"), "{text}");
    assert!(text.contains("fresh news") && text.contains("just inside"));
}

#[tokio::test(flavor = "multi_thread")]
async fn default_ttl_is_a_day_and_zero_never_expires() {
    let dir = tempfile::tempdir().unwrap();
    write_store(
        dir.path(),
        json!([
            entry("ancient", "two days", now() - 2 * 86_400),
            entry("recent", "one hour", now() - 3600),
        ]),
    );
    let host = start(dir.path(), "").await;
    focus(&host, "s1");
    let got = wait_calls(&host, 1).await;
    assert_eq!(got[0]["server"], "recent", "default TTL is 24h");

    let keep = tempfile::tempdir().unwrap();
    write_store(
        keep.path(),
        json!([entry("ancient", "never expires", now() - 400 * 86_400)]),
    );
    let host = start(keep.path(), "ttl_seconds = 0").await;
    focus(&host, "s1");
    let got = wait_calls(&host, 1).await;
    assert_eq!(got[0]["server"], "ancient");
}

#[tokio::test(flavor = "multi_thread")]
async fn buffered_events_expire_while_the_process_runs() {
    let dir = tempfile::tempdir().unwrap();
    let host = start(dir.path(), "ttl_seconds = 1, tick_seconds = 1").await;
    event(&host, "ci", "will expire");
    wait_for("store", || store(dir.path()).exists()).await;
    // The tick purges; a later focus finds nothing to deliver.
    wait_for("expiry", || !store(dir.path()).exists()).await;
    focus(&host, "s1");
    settle(&host).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(calls(&host).await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn max_buffer_applies_to_restored_entries_keeping_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let events: Vec<Value> = (1..=6)
        .map(|n| entry("ci", &format!("event {n}"), now() - 100 + n))
        .collect();
    write_store(dir.path(), json!(events));
    let host = start(dir.path(), "max_buffer = 3").await;
    settle(&host).await;
    let rows = stored(dir.path());
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["text"], "event 4");
    assert_eq!(rows[2]["text"], "event 6");
    focus(&host, "s1");
    let got = wait_calls(&host, 1).await;
    let text = got[0]["text"].as_str().unwrap();
    assert!(!text.contains("event 3") && text.contains("event 4") && text.contains("event 6"));
}

#[tokio::test(flavor = "multi_thread")]
async fn live_events_past_the_cap_drop_the_oldest_in_the_store_too() {
    let dir = tempfile::tempdir().unwrap();
    let host = start(dir.path(), "max_buffer = 2").await;
    for n in 1..=4 {
        event(&host, "ci", &format!("e{n}"));
    }
    wait_for("cap", || {
        store(dir.path()).exists()
            && stored(dir.path())
                .iter()
                .any(|r| r["text"].as_str().unwrap().contains("e4"))
    })
    .await;
    let rows = stored(dir.path());
    assert_eq!(rows.len(), 2);
    assert!(rows[0]["text"].as_str().unwrap().contains("e3"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupt_store_is_moved_aside_and_the_plugin_still_works() {
    for garbage in [
        "{ this is not json".to_string(),
        "[1, 2, 3]".to_string(),
        r#"{"events": "nope"}"#.to_string(),
        String::new(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(store(dir.path()), &garbage).unwrap();
        let host = start(dir.path(), "").await;
        settle(&host).await;
        assert!(!store(dir.path()).exists(), "{garbage:?}: moved away");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("buffer.json.corrupt")).unwrap(),
            garbage
        );
        event(&host, "ci", "after corruption");
        focus(&host, "s1");
        let got = wait_calls(&host, 1).await;
        assert!(got[0]["text"]
            .as_str()
            .unwrap()
            .contains("after corruption"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_entries_are_skipped_and_good_ones_survive() {
    let dir = tempfile::tempdir().unwrap();
    write_store(
        dir.path(),
        json!([
            "string",
            7,
            {"server": "x"},
            {"server": "x", "text": "no ts"},
            {"server": 5, "text": "bad server", "ts": now()},
            {"server": "x", "text": "", "ts": now()},
            entry("ok", "good", now()),
            // A clock that moved backwards: a future stamp counts as now.
            entry("future", "from tomorrow", now() + 86_400),
        ]),
    );
    let host = start(dir.path(), "").await;
    settle(&host).await;
    let rows = stored(dir.path());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["server"], "ok");
    assert!(rows[1]["ts"].as_u64().unwrap() <= now() + 1);
    focus(&host, "s1");
    let got = wait_calls(&host, 1).await;
    assert_eq!(got[0]["server"], "ok, future");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_directory_is_created_and_an_unwritable_one_never_breaks_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a/b/c");
    let host = start(&nested, "").await;
    event(&host, "ci", "deep");
    wait_for("nested store", || store(&nested).exists()).await;
    assert_eq!(stored(&nested).len(), 1);

    // The "directory" is a regular file: every write fails, delivery still works.
    let blocker = dir.path().join("file");
    std::fs::write(&blocker, "x").unwrap();
    let broken = start(&blocker, "").await;
    focus(&broken, "s1");
    event(&broken, "ci", "still delivered");
    let got = wait_calls(&broken, 1).await;
    assert!(got[0]["text"].as_str().unwrap().contains("still delivered"));
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_false_keeps_the_buffer_in_memory_only() {
    let dir = tempfile::tempdir().unwrap();
    write_store(dir.path(), json!([entry("ci", "ignored on disk", now())]));
    let host = start(dir.path(), "persist = false").await;
    event(&host, "ci", "memory only");
    settle(&host).await;
    focus(&host, "s1");
    let got = wait_calls(&host, 1).await;
    let text = got[0]["text"].as_str().unwrap();
    assert!(text.contains("memory only") && !text.contains("ignored on disk"));
    assert_eq!(stored(dir.path()).len(), 1, "the file is never touched");
}

#[tokio::test(flavor = "multi_thread")]
async fn steered_events_are_never_stored() {
    let dir = tempfile::tempdir().unwrap();
    let host = start(dir.path(), r#"delivery = "steer""#).await;
    focus(&host, "s1");
    host.load("busy", "PHASE = 'running'").await.unwrap();
    event(&host, "ci", "straight in");
    let got = wait_calls(&host, 1).await;
    assert_eq!(got[0]["steer"], true);
    settle(&host).await;
    assert!(!store(dir.path()).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn hot_reload_keeps_the_live_buffer_without_duplicating_the_store() {
    let dir = tempfile::tempdir().unwrap();
    write_store(dir.path(), json!([entry("ci", "from disk", now())]));
    let host = start(dir.path(), "").await;
    event(&host, "ci", "live");
    settle(&host).await;
    assert_eq!(stored(dir.path()).len(), 2);

    assert!(host.unload("channels").await.unwrap());
    host.load("channels", PLUGIN).await.unwrap();
    settle(&host).await;
    assert_eq!(stored(dir.path()).len(), 2, "no duplicates after reload");
    focus(&host, "s1");
    let got = wait_calls(&host, 1).await;
    let text = got[0]["text"].as_str().unwrap();
    assert_eq!(text.matches("from disk").count(), 1, "{text}");
    assert_eq!(text.matches("live").count(), 1, "{text}");
    wait_for("store removal", || !store(dir.path()).exists()).await;
    assert_eq!(calls(&host).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_ttl_fails_the_plugin_load() {
    let dir = tempfile::tempdir().unwrap();
    for bad in ["ttl_seconds = -1", r#"ttl_seconds = "soon""#] {
        let host = LuaHost::spawn().unwrap();
        host.load("stub", STUB).await.unwrap();
        host.load(
            "config",
            &format!(
                "rness.channels = {{ dir = {:?}, {bad} }}",
                dir.path().display().to_string()
            ),
        )
        .await
        .unwrap();
        assert!(host.load("channels", PLUGIN).await.is_err(), "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_with_a_server_still_pushing_does_not_lose_or_repeat_events() {
    let dir = tempfile::tempdir().unwrap();
    let first = start(dir.path(), "").await;
    event(&first, "ci", "one");
    wait_for("store", || store(dir.path()).exists()).await;
    drop(first);
    let second = start(dir.path(), "").await;
    event(&second, "ci", "two");
    focus(&second, "s1");
    let got = wait_calls(&second, 1).await;
    let text = got[0]["text"].as_str().unwrap();
    assert_eq!(text.matches("one").count(), 1);
    assert_eq!(text.matches("two").count(), 1);
    assert!(text.find("one").unwrap() < text.find("two").unwrap());
}
