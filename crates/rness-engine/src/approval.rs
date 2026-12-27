//! Approval seam (dsh user-approval pattern, fail-open composition).
//!
//! Policy decides BEFORE any answerer runs:
//! - `Allow` (rness default): every tool runs unconditionally — no
//!   questions exist, nothing to fail.
//! - `Ask`: sensitive tool calls pause for a one-shot decision from the
//!   composed answerer. WITHIN this mode the seam is fail-closed, like
//!   dsh: no answerer mounted, or an answerer that drops the question,
//!   blocks the call instead of silently allowing it.
//! - `Never`: sensitive calls are rejected deterministically (strict
//!   headless/CI stance); the answerer is never consulted.
//!
//! Grants are one-shot: a decision applies to that call only. The
//! decision's evidence lands in the durable log as the tool result.
//!
//! A [`Relay`] may be mounted next to the answerer: while a question is
//! open, a remote approver (an MCP channel server, see
//! `docs/guides/mcp-channels.md`) may answer it too. Both stay live; the
//! first verdict wins and the loser is dropped (its future cancelled, so a
//! local prompt can close itself). A relay never replaces the answerer and
//! never answers when no answerer is mounted.

use std::sync::RwLock;

use async_trait::async_trait;
/// The request shape is protocol-owned: frontends see the SAME type.
pub use rness_protocol::api::ApprovalRequest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Policy {
    #[default]
    Allow,
    Ask,
    Never,
}

impl std::str::FromStr for Policy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "allow" => Ok(Policy::Allow),
            "ask" => Ok(Policy::Ask),
            "never" => Ok(Policy::Never),
            other => Err(format!(
                "unknown approval policy '{other}' (allow|ask|never)"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolPolicy {
    Allow,
    Ask,
    Deny,
}

/// The one-shot verdict on a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Allowed — for this call only.
    Allowed,
    /// The user said no.
    Rejected,
    /// The question was withdrawn (UI gone, turn cancelled).
    Cancelled,
    /// No answerer could decide — fail closed.
    Unavailable,
}

/// Whoever can answer: the TUI overlay, a test, an automation bridge.
#[async_trait]
pub trait Answerer: Send + Sync {
    async fn answer(&self, request: &ApprovalRequest) -> Decision;
}

/// A boxed future that resolves with a remote approver's verdict.
pub type RelayFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Decision> + Send>>;

/// A remote approver racing the [`Answerer`] for one open question.
pub trait Relay: Send + Sync {
    /// A question just opened. Return the future of the remote verdict, or
    /// `None` when nothing is listening. Dropping the future closes the
    /// remote request (the local answer won, or the call was cancelled).
    /// Only [`Decision::Allowed`] and [`Decision::Rejected`] count: any
    /// other output is ignored and the local answerer keeps the floor.
    fn open(&self, request: &ApprovalRequest) -> Option<RelayFuture>;
}

/// The composed approval service. `Default` = `Allow` with no answerer,
/// which behaves exactly like not having the seam at all.
#[derive(Default)]
pub struct Approvals {
    rules: RwLock<std::collections::BTreeMap<String, ToolPolicy>>,
    policy: RwLock<Policy>,
    answerer: RwLock<Option<std::sync::Arc<dyn Answerer>>>,
    relay: RwLock<Option<std::sync::Arc<dyn Relay>>>,
}

impl Approvals {
    pub fn with_policy(policy: Policy) -> Self {
        Self {
            policy: RwLock::new(policy),
            ..Default::default()
        }
    }

    pub fn policy(&self) -> Policy {
        *self.policy.read().expect("policy lock")
    }

    pub fn set_policy(&self, policy: Policy) {
        *self.policy.write().expect("policy lock") = policy;
    }

    /// Mount the (single, terminal) answerer.
    pub fn set_answerer(&self, answerer: std::sync::Arc<dyn Answerer>) {
        *self.answerer.write().expect("answerer lock") = Some(answerer);
    }

    /// Mount (or clear) the remote approver raced against the answerer.
    pub fn set_relay(&self, relay: Option<std::sync::Arc<dyn Relay>>) {
        *self.relay.write().expect("relay lock") = relay;
    }

    /// Decide whether `request` may run. Policy first, answerer second.
    pub fn set_rules(&self, rules: std::collections::BTreeMap<String, ToolPolicy>) {
        *self.rules.write().expect("rules lock") = rules;
    }

    pub async fn check_tool(&self, request: &ApprovalRequest, sensitive: bool) -> Decision {
        let rule = self
            .rules
            .read()
            .expect("rules lock")
            .get(&request.tool)
            .copied();
        let policy = match rule {
            Some(ToolPolicy::Allow) => Policy::Allow,
            Some(ToolPolicy::Ask) => Policy::Ask,
            Some(ToolPolicy::Deny) => Policy::Never,
            None if sensitive => self.policy(),
            None => Policy::Allow,
        };
        self.decide(request, policy).await
    }

    pub async fn check(&self, request: &ApprovalRequest) -> Decision {
        self.decide(request, self.policy()).await
    }

    /// A hook explicitly asked: prompt even under `allow`. `never` and an
    /// explicit deny rule still reject without prompting (dsh: `ask`
    /// routes to the approval service, which applies session policy).
    pub async fn ask(&self, request: &ApprovalRequest) -> Decision {
        let denied = self
            .rules
            .read()
            .expect("rules lock")
            .get(&request.tool)
            .copied()
            == Some(ToolPolicy::Deny);
        let policy = match self.policy() {
            _ if denied => Policy::Never,
            Policy::Never => Policy::Never,
            Policy::Allow | Policy::Ask => Policy::Ask,
        };
        self.decide(request, policy).await
    }

    async fn decide(&self, request: &ApprovalRequest, policy: Policy) -> Decision {
        match policy {
            Policy::Allow => Decision::Allowed,
            Policy::Never => Decision::Rejected,
            Policy::Ask => {
                let answerer = self.answerer.read().expect("answerer lock").clone();
                let Some(a) = answerer else {
                    return Decision::Unavailable; // fail closed within ask
                };
                let relay = self.relay.read().expect("relay lock").clone();
                match relay.and_then(|relay| relay.open(request)) {
                    None => a.answer(request).await,
                    Some(remote) => {
                        let remote = async {
                            match remote.await {
                                d @ (Decision::Allowed | Decision::Rejected) => d,
                                // Not a verdict: the local answerer decides.
                                _ => std::future::pending().await,
                            }
                        };
                        // Local first when both are ready; the loser is
                        // dropped, closing its prompt.
                        tokio::select! {
                            biased;
                            d = a.answer(request) => d,
                            d = remote => d,
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Always(Decision);
    #[async_trait]
    impl Answerer for Always {
        async fn answer(&self, _request: &ApprovalRequest) -> Decision {
            self.0
        }
    }

    fn req() -> ApprovalRequest {
        ApprovalRequest {
            session: "s1".into(),
            call: "c1".into(),
            tool: "Bash".into(),
            args: serde_json::json!({}).into(),
            reason: None,
        }
    }

    #[tokio::test]
    async fn explicit_rules_override_sensitivity_and_global_policy() {
        let approvals = Approvals::default();
        for sensitive in [false, true] {
            assert_eq!(
                approvals.check_tool(&req(), sensitive).await,
                Decision::Allowed
            );
        }
        approvals.set_rules([("Bash".into(), ToolPolicy::Deny)].into());
        assert_eq!(
            approvals.check_tool(&req(), false).await,
            Decision::Rejected
        );
        approvals.set_rules([("Bash".into(), ToolPolicy::Ask)].into());
        assert_eq!(
            approvals.check_tool(&req(), false).await,
            Decision::Unavailable
        );
        approvals.set_answerer(Arc::new(Always(Decision::Allowed)));
        assert_eq!(approvals.check_tool(&req(), false).await, Decision::Allowed);
        approvals.set_answerer(Arc::new(Always(Decision::Rejected)));
        assert_eq!(
            approvals.check_tool(&req(), false).await,
            Decision::Rejected
        );
        approvals.set_policy(Policy::Never);
        approvals.set_rules([("Bash".into(), ToolPolicy::Allow)].into());
        assert_eq!(approvals.check_tool(&req(), true).await, Decision::Allowed);
        approvals.set_rules(Default::default());
        assert_eq!(approvals.check_tool(&req(), true).await, Decision::Rejected);
        assert_eq!(approvals.check_tool(&req(), false).await, Decision::Allowed);
    }

    #[tokio::test]
    async fn allow_never_consults_the_answerer() {
        let approvals = Approvals::default(); // default policy = Allow
        approvals.set_answerer(Arc::new(Always(Decision::Rejected)));
        assert_eq!(approvals.check(&req()).await, Decision::Allowed);
    }

    #[tokio::test]
    async fn never_rejects_without_consulting() {
        let approvals = Approvals::with_policy(Policy::Never);
        approvals.set_answerer(Arc::new(Always(Decision::Allowed)));
        assert_eq!(approvals.check(&req()).await, Decision::Rejected);
    }

    #[tokio::test]
    async fn ask_without_answerer_fails_closed() {
        let approvals = Approvals::with_policy(Policy::Ask);
        assert_eq!(approvals.check(&req()).await, Decision::Unavailable);
    }

    /// A relay whose verdict a test releases by hand; records close.
    struct Manual {
        verdict: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Decision>>>,
        closed: Arc<std::sync::atomic::AtomicBool>,
        opened: std::sync::atomic::AtomicUsize,
    }
    struct CloseFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for CloseFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    impl Relay for Manual {
        fn open(&self, _request: &ApprovalRequest) -> Option<RelayFuture> {
            self.opened
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let rx = self.verdict.lock().unwrap().take()?;
            let flag = CloseFlag(self.closed.clone());
            Some(Box::pin(async move {
                let _flag = flag;
                rx.await.unwrap_or(Decision::Cancelled)
            }))
        }
    }
    fn manual() -> (
        Arc<Manual>,
        tokio::sync::oneshot::Sender<Decision>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let relay = Arc::new(Manual {
            verdict: std::sync::Mutex::new(Some(rx)),
            closed: closed.clone(),
            opened: Default::default(),
        });
        (relay, tx, closed)
    }

    /// An answerer that never answers but reports being dropped.
    struct Hanging(Arc<std::sync::atomic::AtomicBool>);
    #[async_trait]
    impl Answerer for Hanging {
        async fn answer(&self, _request: &ApprovalRequest) -> Decision {
            let _flag = CloseFlag(self.0.clone());
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn remote_verdict_wins_and_closes_the_local_prompt() {
        for (verdict, expected) in [
            (Decision::Allowed, Decision::Allowed),
            (Decision::Rejected, Decision::Rejected),
        ] {
            let approvals = Approvals::with_policy(Policy::Ask);
            let local_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            approvals.set_answerer(Arc::new(Hanging(local_closed.clone())));
            let (relay, tx, remote_closed) = manual();
            approvals.set_relay(Some(relay));
            tx.send(verdict).unwrap();
            assert_eq!(approvals.check(&req()).await, expected);
            assert!(local_closed.load(std::sync::atomic::Ordering::SeqCst));
            assert!(remote_closed.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn local_answer_wins_and_closes_the_remote_request() {
        let approvals = Approvals::with_policy(Policy::Ask);
        approvals.set_answerer(Arc::new(Always(Decision::Rejected)));
        let (relay, tx, remote_closed) = manual();
        approvals.set_relay(Some(relay));
        assert_eq!(approvals.check(&req()).await, Decision::Rejected);
        assert!(remote_closed.load(std::sync::atomic::Ordering::SeqCst));
        // A late remote verdict has nowhere to go.
        assert!(tx.send(Decision::Allowed).is_err());
    }

    #[tokio::test]
    async fn non_verdicts_from_the_relay_never_decide() {
        let approvals = Approvals::with_policy(Policy::Ask);
        let local_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        approvals.set_answerer(Arc::new(Hanging(local_closed)));
        let (relay, tx, _closed) = manual();
        approvals.set_relay(Some(relay));
        tx.send(Decision::Cancelled).unwrap();
        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            approvals.check(&req()),
        )
        .await;
        assert!(waited.is_err(), "still waiting for the local answerer");
    }

    #[tokio::test]
    async fn relay_is_skipped_without_ask_or_without_an_answerer() {
        let (relay, _tx, _closed) = manual();
        let opened = || relay.opened.load(std::sync::atomic::Ordering::SeqCst);
        let approvals = Approvals::default(); // allow
        approvals.set_answerer(Arc::new(Always(Decision::Rejected)));
        approvals.set_relay(Some(relay.clone()));
        assert_eq!(approvals.check(&req()).await, Decision::Allowed);
        approvals.set_policy(Policy::Never);
        assert_eq!(approvals.check(&req()).await, Decision::Rejected);
        assert_eq!(opened(), 0);

        let no_answerer = Approvals::with_policy(Policy::Ask);
        no_answerer.set_relay(Some(relay.clone()));
        assert_eq!(no_answerer.check(&req()).await, Decision::Unavailable);
        assert_eq!(opened(), 0, "a relay alone never approves");
    }

    #[tokio::test]
    async fn relay_with_nothing_listening_leaves_the_answerer_alone() {
        let approvals = Approvals::with_policy(Policy::Ask);
        approvals.set_answerer(Arc::new(Always(Decision::Allowed)));
        let (relay, _tx, _closed) = manual();
        // First open consumes the receiver; the second returns None.
        approvals.set_relay(Some(relay.clone()));
        let _ = relay.verdict.lock().unwrap().take();
        assert_eq!(approvals.check(&req()).await, Decision::Allowed);
        assert_eq!(relay.opened.load(std::sync::atomic::Ordering::SeqCst), 1);
        approvals.set_relay(None);
        assert_eq!(approvals.check(&req()).await, Decision::Allowed);
    }

    #[tokio::test]
    async fn ask_delegates_to_the_answerer() {
        let approvals = Approvals::with_policy(Policy::Ask);
        approvals.set_answerer(Arc::new(Always(Decision::Allowed)));
        assert_eq!(approvals.check(&req()).await, Decision::Allowed);
        approvals.set_answerer(Arc::new(Always(Decision::Rejected)));
        assert_eq!(approvals.check(&req()).await, Decision::Rejected);
    }
}
