//! rness.approval — answer an open tool-approval question from Lua.
//!
//! The engine races an optional [`Relay`] against the local answerer (TUI,
//! ACP, HTTP) while a sensitive call waits for approval: both stay live, the
//! first verdict wins and the loser is dropped. This module mounts the relay
//! that hands each open question to Lua, so a plugin (the default
//! `plugins/channels.lua`, for MCP permission relay) decides who else is
//! asked.
//!
//!   hook `approval_open  {ticket, session, call, tool, args, reason?}`
//!       a question just opened (fires only while a handler is registered)
//!   hook `approval_close {ticket, session, call}`
//!       the question ended: answered (by Lua or locally), cancelled, or
//!       withdrawn. Always follows an `approval_open` exactly once.
//!   rness.approval.resolve(ticket, "allow" | "deny") -> bool
//!       answer the open question; `false` when it already ended (a late,
//!       duplicate or unknown ticket is ignored, never an error).
//!
//! A verdict applies to that one call only. `args` is bounded: strings and
//! other top-level values over 16 KiB keep their start and end around an
//! elision marker, so a huge write cannot blow up the VM.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{Lua, Table};
use rness_engine::approval::{ApprovalRequest, Decision, Relay, RelayFuture};
use rness_engine::tools::ToolRegistry;
use serde_json::{json, Value};

use crate::api::mcp::HookSink;

/// Longest top-level argument value handed to Lua, in bytes.
const MAX_ARG_BYTES: usize = 16 * 1024;

/// Process-wide so a hot reload (fresh relay) never reuses a live ticket.
static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);

type Pending = Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Decision>>>>;

/// Open questions, process-wide like the tickets: a hot reload builds a fresh
/// relay, and a question opened before it must stay answerable after.
fn open_questions() -> Pending {
    static OPEN: std::sync::OnceLock<Pending> = std::sync::OnceLock::new();
    Arc::clone(OPEN.get_or_init(Default::default))
}

/// Keep the start and end of `text` (on char boundaries) around a marker.
fn shorten(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let half = max / 2;
    let mut head = half;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - half;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}⋯ {} bytes elided ⋯{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

/// The arguments as handed to Lua: bounded per top-level field.
fn bounded_args(args: &Value) -> Value {
    let bound = |value: &Value| match value {
        Value::String(text) => Value::String(shorten(text, MAX_ARG_BYTES)),
        other => {
            let text = other.to_string();
            if text.len() <= MAX_ARG_BYTES {
                other.clone()
            } else {
                Value::String(shorten(&text, MAX_ARG_BYTES))
            }
        }
    };
    match args {
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), bound(v))).collect())
        }
        other => json!({ "input": bound(other) }),
    }
}

/// Tells Lua the question ended, however it ended.
struct CloseGuard {
    ticket: u64,
    session: String,
    call: String,
    pending: Pending,
    hooks: HookSink,
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .expect("relay lock")
            .remove(&self.ticket);
        (self.hooks)(
            "approval_close",
            json!({"ticket": self.ticket, "session": self.session, "call": self.call}),
        );
    }
}

pub struct ApprovalRelay {
    pending: Pending,
    hooks: HookSink,
    counts: crate::runtime::HookCounts,
}

impl ApprovalRelay {
    fn new(hooks: HookSink, counts: crate::runtime::HookCounts) -> Self {
        Self {
            pending: open_questions(),
            hooks,
            counts,
        }
    }

    /// Answer an open question. `false` = already ended / unknown.
    pub fn resolve(&self, ticket: u64, decision: Decision) -> bool {
        match self.pending.lock().expect("relay lock").remove(&ticket) {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    /// Whether `ticket` is still waiting for an answer.
    pub fn is_open(&self, ticket: u64) -> bool {
        self.pending
            .lock()
            .expect("relay lock")
            .contains_key(&ticket)
    }
}

impl Relay for ApprovalRelay {
    fn open(&self, request: &ApprovalRequest) -> Option<RelayFuture> {
        // Nobody listening: leave the local answerer alone, cost nothing.
        if !self.counts.has("approval_open") {
            return None;
        }
        let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().expect("relay lock").insert(ticket, tx);
        let guard = CloseGuard {
            ticket,
            session: request.session.clone(),
            call: request.call.clone(),
            pending: Arc::clone(&self.pending),
            hooks: Arc::clone(&self.hooks),
        };
        let mut payload = json!({
            "ticket": ticket,
            "session": request.session,
            "call": request.call,
            "tool": request.tool,
            "args": bounded_args(&request.args),
        });
        if let Some(reason) = &request.reason {
            payload["reason"] = reason.clone().into();
        }
        (self.hooks)("approval_open", payload);
        Some(Box::pin(async move {
            let _guard = guard;
            // A dropped sender (resolve never ran) is not a verdict.
            rx.await.unwrap_or(Decision::Cancelled)
        }))
    }
}

/// Mount the relay on `registry`'s approval seam and expose
/// `rness.approval.resolve`. Needs the hook sink (set by the plugin host).
pub fn install(
    lua: &Lua,
    rness: &Table,
    registry: &Arc<ToolRegistry>,
) -> Result<Option<Arc<ApprovalRelay>>, mlua::Error> {
    let Some(hooks) = crate::api::mcp::hook_sink(lua) else {
        return Ok(None);
    };
    let counts = lua
        .app_data_ref::<crate::runtime::HookCounts>()
        .map(|c| c.clone())
        .unwrap_or_default();
    let relay = Arc::new(ApprovalRelay::new(hooks, counts));
    registry
        .approvals()
        .set_relay(Some(Arc::clone(&relay) as Arc<dyn Relay>));

    let approval = lua.create_table()?;
    let handle = Arc::clone(&relay);
    approval.set(
        "resolve",
        lua.create_function(move |_, (ticket, behavior): (u64, String)| {
            let decision = match behavior.as_str() {
                "allow" => Decision::Allowed,
                "deny" => Decision::Rejected,
                other => {
                    return Err(mlua::Error::runtime(format!(
                    "rness.approval.resolve: behavior must be \"allow\" or \"deny\", got {other:?}"
                )))
                }
            };
            Ok(handle.resolve(ticket, decision))
        })?,
    )?;
    rness.set("approval", approval)?;
    Ok(Some(relay))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorten_keeps_both_ends_on_char_boundaries() {
        assert_eq!(shorten("short", 100), "short");
        let text = format!("{}{}{}", "é".repeat(100), "m".repeat(50), "ü".repeat(100));
        let cut = shorten(&text, 40);
        assert!(cut.starts_with('é') && cut.ends_with('ü'), "{cut}");
        assert!(cut.contains("bytes elided"));
        assert!(cut.len() < text.len());
    }

    #[test]
    fn bounded_args_limits_each_top_level_field_and_wraps_scalars() {
        let big = "x".repeat(MAX_ARG_BYTES * 2);
        let got =
            bounded_args(&json!({"command": "ls", "content": big, "n": 3, "nested": {"a": big}}));
        assert_eq!(got["command"], "ls");
        assert_eq!(got["n"], 3);
        for key in ["content", "nested"] {
            let text = got[key].as_str().unwrap();
            assert!(text.len() < MAX_ARG_BYTES + 64, "{key}: {}", text.len());
            assert!(text.contains("bytes elided"));
        }
        assert_eq!(bounded_args(&json!("plain")), json!({"input": "plain"}));
    }

    type HookLog = Arc<Mutex<Vec<(String, Value)>>>;

    fn relay_with_listener(listening: bool) -> (Arc<ApprovalRelay>, HookLog) {
        let log: HookLog = Default::default();
        let sink = Arc::clone(&log);
        let hooks: HookSink = Arc::new(move |event, payload| {
            sink.lock().unwrap().push((event.to_owned(), payload));
        });
        let counts = crate::runtime::HookCounts::default();
        let relay = Arc::new(ApprovalRelay::new(hooks, counts.clone()));
        if listening {
            counts.bump_for_test("approval_open");
        }
        (relay, log)
    }

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            session: "s1".into(),
            call: "c1".into(),
            tool: "Bash".into(),
            args: json!({"command": "ls"}).into(),
            reason: Some("because".into()),
        }
    }

    #[test]
    fn no_listener_means_no_relay_future_and_no_hooks() {
        let (relay, log) = relay_with_listener(false);
        assert!(relay.open(&request()).is_none());
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn open_fires_hook_resolve_answers_once_and_close_follows() {
        let (relay, log) = relay_with_listener(true);
        let future = relay.open(&request()).unwrap();
        let (event, payload) = log.lock().unwrap()[0].clone();
        assert_eq!(event, "approval_open");
        assert_eq!(payload["tool"], "Bash");
        assert_eq!(payload["reason"], "because");
        let ticket = payload["ticket"].as_u64().unwrap();
        assert!(relay.is_open(ticket));
        assert!(relay.resolve(ticket, Decision::Allowed));
        assert!(
            !relay.resolve(ticket, Decision::Rejected),
            "duplicate ignored"
        );
        assert_eq!(future.await, Decision::Allowed);
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[1].0, "approval_close");
        assert_eq!(log[1].1["ticket"], ticket);
        assert!(!relay.is_open(ticket));
    }

    #[tokio::test]
    async fn dropping_the_future_closes_the_question_and_late_resolve_is_ignored() {
        let (relay, log) = relay_with_listener(true);
        let future = relay.open(&request()).unwrap();
        let ticket = log.lock().unwrap()[0].1["ticket"].as_u64().unwrap();
        drop(future);
        assert!(!relay.is_open(ticket));
        assert!(!relay.resolve(ticket, Decision::Allowed));
        assert_eq!(log.lock().unwrap().last().unwrap().0, "approval_close");
        assert!(!relay.resolve(9999, Decision::Allowed), "unknown ticket");
    }
}
