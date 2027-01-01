//! [`SessionService`] — the ONLY public API frontends use (docs §3).
//!
//! Owns the store, one [`Inbox`] per live session, and the turn tasks.
//! TUI, CLI, server, and Lua all talk to sessions through this seam;
//! none of them touch logs or the turn loop directly.
//!
//! Concurrency model: all user input funnels through [`SessionService::send`],
//! which classifies via the inbox under a per-session lock. A turn "burst"
//! (initial turn + queued followups) runs as one tokio task that owns the
//! session's writer log for its whole lifetime; the end-of-burst idle
//! transition happens under the inbox lock, so a followup queued at the
//! last instant is either seen by the burst or starts a new one — never
//! lost.
//!
//! Lifecycle notifications are kernel bus events (`session/turn-started`,
//! `session/turn-ended`, `session/idle`) — frames, not log events. The
//! durable record is written by the turn loop itself.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use rness_kernel::{Context, Event, EventBus, Plugin};
use rness_protocol::events::{
    CallConfig, Compaction, ContentPart, MessageSource, ModelSelection, Prune, SessionEvent,
    SessionId, TurnOutcome, UserIntent, UserMessage,
};
use rness_protocol::frames::Frame;
use tokio_util::sync::CancellationToken;

use crate::inbox::{Disposition, Inbox, Phase};
use crate::session::branch::{BranchError, SessionStore};
use crate::session::log::LogError;
use crate::session::projection::{transcript, Transcript};
use crate::session::replay::{replay, ReplayError, Replayed};
use crate::tools::ToolRegistry;
use crate::turn::provider::Provider;
use crate::turn::{run_turn, TurnConfig};

/// How long an async-admitted send queues for the per-session operation lock
/// (held only for the duration of another admission) before reporting `Busy`.
const SEND_QUEUE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error(transparent)]
    Branch(#[from] BranchError),
    #[error(transparent)]
    Log(#[from] LogError),
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error("session is busy — wait for the active operation to finish and retry")]
    Busy,
    #[error("nothing to compact")]
    NothingToCompact,
    #[error("summarizer failed: {0}")]
    Summarizer(String),
    #[error("no provider resolver configured for selection {route}/{model}")]
    NoProviderResolver { route: String, model: String },
    #[error("provider resolver failed for {route}/{model}: {message}")]
    ProviderResolution {
        route: String,
        model: String,
        message: String,
    },
    #[error("invalid request config: {0}")]
    InvalidConfig(String),
    /// See [`crate::turn::TurnError::NewerEvents`]: refused before the
    /// prompt is accepted, so nothing is logged.
    #[error(
        "session contains events from a newer rness ({}); upgrade rness to continue it",
        .types.join(", ")
    )]
    NewerEvents { types: Vec<String> },
}

impl From<crate::session::replay::NewerEvents> for ServiceError {
    fn from(newer: crate::session::replay::NewerEvents) -> Self {
        ServiceError::NewerEvents { types: newer.0 }
    }
}

// -- bus events (live notifications, invariant #9: never persisted) --------

#[derive(Debug, Clone)]
pub struct TurnNotice {
    pub session: SessionId,
    pub turn: u32,
}

#[derive(Debug, Clone)]
pub struct TurnEndNotice {
    pub session: SessionId,
    pub turn: u32,
    pub outcome: TurnOutcome,
}

pub struct TurnStartedEv;
impl Event for TurnStartedEv {
    const NAME: &'static str = "session/turn-started";
    type Payload = TurnNotice;
}

pub struct TurnEndedEv;
impl Event for TurnEndedEv {
    const NAME: &'static str = "session/turn-ended";
    type Payload = TurnEndNotice;
}

pub struct SessionIdleEv;
impl Event for SessionIdleEv {
    const NAME: &'static str = "session/idle";
    type Payload = SessionId;
}

/// A session's title changed (durably appended).
#[derive(Debug, Clone)]
pub struct TitleNotice {
    pub session: SessionId,
    pub title: String,
    pub source: rness_protocol::events::TitleSource,
}
pub struct TitleChangedEv;
impl Event for TitleChangedEv {
    const NAME: &'static str = "session/title";
    type Payload = TitleNotice;
}

/// A human-typed prompt was committed (not injected context, hook or job
/// messages). `index` is its 1-based position among the human prompts in
/// the session's own log (a fork counts from its own first prompt, as
/// titles are leaf-local). Steers are announced when their step starts.
#[derive(Debug, Clone)]
pub struct PromptNotice {
    pub session: SessionId,
    pub text: String,
    pub index: usize,
}
pub struct PromptCommittedEv;
impl Event for PromptCommittedEv {
    const NAME: &'static str = "session/prompt";
    type Payload = PromptNotice;
}

fn human_prompts<'a>(events: impl Iterator<Item = &'a rness_protocol::events::Envelope>) -> usize {
    events
        .filter(|e| crate::titles::human_text(&e.event).is_some())
        .count()
}

/// Announce human prompts just committed at the end of `events`.
fn announce_prompts(
    bus: &EventBus,
    session: &SessionId,
    events: &[rness_protocol::events::Envelope],
    committed: usize,
) {
    let tail = &events[events.len().saturating_sub(committed)..];
    let mut index = human_prompts(events[..events.len() - tail.len()].iter());
    for e in tail {
        if let Some(text) = crate::titles::human_text(&e.event) {
            index += 1;
            bus.emit::<PromptCommittedEv>(&PromptNotice {
                session: session.clone(),
                text,
                index,
            });
        }
    }
}

/// Fired when a brand-new session is created (not resumed).
#[derive(Debug, Clone)]
pub struct SessionCreatedNotice {
    pub session: SessionId,
    pub workspace: Option<String>,
    pub delegation: Option<rness_protocol::branch::Delegation>,
}
pub struct SessionCreatedEv;
impl Event for SessionCreatedEv {
    const NAME: &'static str = "session/created";
    type Payload = SessionCreatedNotice;
}

/// Fired when a session's first turn begins. Delegation info is included so
/// listeners can distinguish root sessions from subagent children.
#[derive(Debug, Clone)]
pub struct SessionStartNotice {
    pub session: SessionId,
    pub workspace: Option<String>,
    pub delegation: Option<rness_protocol::branch::Delegation>,
    /// `"startup"` (first run, turns_so_far==0), `"resume"` (subsequent),
    /// or `"compact"` (first burst after a compaction).
    pub source: String,
}
pub struct SessionStartEv;
impl Event for SessionStartEv {
    const NAME: &'static str = "session/start";
    type Payload = SessionStartNotice;
}

/// Fired when a subagent child is created (before its first turn).
#[derive(Debug, Clone)]
pub struct SubagentStartNotice {
    pub parent: SessionId,
    pub child: SessionId,
    pub agent: Option<String>,
    pub mode: rness_protocol::branch::DelegationMode,
    pub depth: u32,
}
pub struct SubagentStartEv;
impl Event for SubagentStartEv {
    const NAME: &'static str = "subagent/start";
    type Payload = SubagentStartNotice;
}

/// Fired when a subagent settles: a one-shot child once, when its run ends
/// (it never runs again); a continuable child on every idle after a turn.
#[derive(Debug, Clone)]
pub struct SubagentStopNotice {
    pub parent: SessionId,
    pub child: SessionId,
    pub outcome: String,
    pub mode: rness_protocol::branch::DelegationMode,
}
pub struct SubagentStopEv;
impl Event for SubagentStopEv {
    const NAME: &'static str = "subagent/stop";
    type Payload = SubagentStopNotice;
}

/// Fired by [`SessionService::begin_teardown`] after it cancelled the
/// session tree, so owners of per-session work (background jobs) can stop
/// it too. `descendants` are the delegated descendants of `root`.
#[derive(Debug, Clone)]
pub struct SessionTeardownNotice {
    pub root: SessionId,
    pub descendants: Vec<SessionId>,
}
pub struct SessionTeardownEv;
impl Event for SessionTeardownEv {
    const NAME: &'static str = "session/teardown";
    type Payload = SessionTeardownNotice;
}

/// Emitted by the hook host to durably record hook invocations/results.
/// The burst loop subscribes and appends to the session log.
/// `session` allows filtering when multiple sessions share a bus.
#[derive(Debug, Clone)]
pub struct HookAuditNotice {
    pub session: String,
    pub event: HookAuditEvent,
}

#[derive(Debug, Clone)]
pub enum HookAuditEvent {
    Invoked(rness_protocol::events::HookInvoked),
    Result(rness_protocol::events::HookResult),
}
pub struct HookAuditEv;
impl Event for HookAuditEv {
    const NAME: &'static str = "hook/audit";
    type Payload = HookAuditNotice;
}

/// Live streaming frames (deltas, tool progress, commits) for attached
/// frontends. Ephemeral by contract — reconcile on `StepCommitted`.
pub struct FrameEv;
impl Event for FrameEv {
    const NAME: &'static str = "session/frame";
    type Payload = rness_protocol::frames::Frame;
}

// -- live session state ----------------------------------------------------

struct Live {
    operation: Arc<tokio::sync::Mutex<()>>,
    command: Mutex<Option<CancellationToken>>,
    inbox: Mutex<Inbox>,
    job_pending: Mutex<std::collections::HashSet<String>>,
    /// Token of the current (or last) burst. Replaced on each new burst.
    cancel: Mutex<CancellationToken>,
    /// Handle of the current burst task, for [`SessionService::join`].
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Titles set while a burst owns the log; it appends them at its next
    /// boundary (under the inbox lock, so none is stranded at idle).
    titles: Mutex<Vec<rness_protocol::events::SessionTitle>>,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            operation: Arc::new(tokio::sync::Mutex::new(())),
            command: Mutex::new(None),
            inbox: Mutex::new(Inbox::default()),
            job_pending: Default::default(),
            cancel: Mutex::new(CancellationToken::new()),
            handle: Mutex::new(None),
            titles: Mutex::new(Vec::new()),
        }
    }
}

/// Pin rules: may `title` replace `current`? A user title pins against
/// automatic ones; the fallback only fills an untitled session. Explicit
/// titles (rename, `/title unpin`, `/title auto`) always apply.
fn title_admitted(
    current: Option<&(String, rness_protocol::events::TitleSource)>,
    title: &rness_protocol::events::SessionTitle,
    explicit: bool,
) -> bool {
    use rness_protocol::events::TitleSource;
    match (current, title.source) {
        (Some((text, source)), _) if *text == title.title && *source == title.source => false,
        _ if explicit => true,
        (Some((_, TitleSource::User)), TitleSource::Model | TitleSource::Fallback) => false,
        (Some(_), TitleSource::Fallback) => false,
        _ => true,
    }
}

/// Latest title including ones queued for the running burst.
fn effective_title(
    store: &SessionStore,
    live: &Live,
    session: &SessionId,
) -> Result<Option<(String, rness_protocol::events::TitleSource)>, ServiceError> {
    if let Some(t) = live.titles.lock().unwrap().last() {
        return Ok(Some((t.title.clone(), t.source)));
    }
    // Own log only, via an incremental byte cursor: never parse (or pin in
    // the reader cache) a whole history just to show its title.
    Ok(store.latest_title(session)?)
}

fn announce_title(
    bus: &EventBus,
    session: &SessionId,
    title: &rness_protocol::events::SessionTitle,
) {
    bus.emit::<TitleChangedEv>(&TitleNotice {
        session: session.clone(),
        title: title.title.clone(),
        source: title.source,
    });
    bus.emit::<FrameEv>(&rness_protocol::frames::Frame::TitleChanged {
        session: session.clone(),
        title: title.title.clone(),
    });
}

/// Commit a title (pin rules applied), or queue it for the running burst,
/// which persists it at its next boundary. Readers see queued titles at
/// once. Returns whether the title was accepted.
fn commit_title(
    store: &SessionStore,
    live: &Live,
    bus: &EventBus,
    session: &SessionId,
    title: rness_protocol::events::SessionTitle,
    explicit: bool,
) -> Result<bool, ServiceError> {
    let inbox = live.inbox.lock().unwrap();
    if !title_admitted(
        effective_title(store, live, session)?.as_ref(),
        &title,
        explicit,
    ) {
        return Ok(false);
    }
    if inbox.phase() == Phase::Running {
        live.titles.lock().unwrap().push(title.clone());
        drop(inbox);
    } else {
        // Hold the inbox across the append: a concurrent send() must see
        // us as busy rather than hit the writer lock.
        match store.open(session) {
            Ok(mut log) => {
                // Anything a burst left queued goes first, keeping order.
                drain_titles(&mut log, live);
                log.append(&SessionEvent::Title(title.clone()))?;
            }
            // An idle compaction/prune holds the writer: queue the title;
            // it is persisted with the next writer's first drain.
            Err(BranchError::Log(crate::session::log::LogError::Locked(_))) => {
                live.titles.lock().unwrap().push(title.clone());
            }
            Err(e) => return Err(e.into()),
        }
        drop(inbox);
    }
    // Announce outside the inbox lock: subscribers may call back in.
    announce_title(bus, session, &title);
    Ok(true)
}

/// Persist titles queued while the burst owned the log (already admitted
/// and announced). Callers hold the inbox lock, so `commit_title` cannot
/// judge a new title against a half-drained queue; each title leaves the
/// queue only once it is durable.
fn drain_titles(log: &mut crate::session::log::SessionLog, live: &Live) {
    loop {
        let Some(title) = live.titles.lock().unwrap().first().cloned() else {
            return;
        };
        if let Err(e) = log.append(&SessionEvent::Title(title)) {
            tracing::warn!(session = %log.session(), "title append failed: {e}");
        }
        live.titles.lock().unwrap().remove(0);
    }
}

/// An admitted command holds session and extension reservations even before execution.
/// Dropping it (including during unwinding) releases both reservations.
struct CommandReservation {
    live: Arc<Live>,
    _operation: tokio::sync::OwnedMutexGuard<()>,
    _activity: tokio::sync::OwnedRwLockReadGuard<()>,
}

#[derive(Clone)]
pub struct CommandPermit(std::sync::Weak<CommandReservation>);

pub struct PreparedCommand {
    live: Arc<Live>,
    reservation: Arc<CommandReservation>,
    command: Arc<dyn crate::interaction::Command>,
    session: SessionId,
    raw_input: String,
    cancel: CancellationToken,
}

impl PreparedCommand {
    pub fn complete(self, service: &SessionService) -> Result<Vec<String>, ServiceError> {
        if self.cancel.is_cancelled() {
            return Err(ServiceError::InvalidConfig("completion cancelled".into()));
        }
        self.command.complete(
            service,
            crate::interaction::CommandInvocation {
                session: &self.session,
                raw_input: &self.raw_input,
                cancel: self.cancel.clone(),
                permit: CommandPermit(Arc::downgrade(&self.reservation)),
            },
        )
    }

    pub fn complete_items(
        self,
        service: &SessionService,
    ) -> Result<Vec<(String, String)>, ServiceError> {
        if self.cancel.is_cancelled() {
            return Err(ServiceError::InvalidConfig("completion cancelled".into()));
        }
        self.command.complete_items(
            service,
            crate::interaction::CommandInvocation {
                session: &self.session,
                raw_input: &self.raw_input,
                cancel: self.cancel.clone(),
                permit: CommandPermit(Arc::downgrade(&self.reservation)),
            },
        )
    }

    pub fn execute(self, service: &SessionService) -> Result<Disposition, ServiceError> {
        if self.cancel.is_cancelled() {
            return Err(ServiceError::InvalidConfig("command cancelled".into()));
        }
        self.command
            .execute(
                service,
                crate::interaction::CommandInvocation {
                    session: &self.session,
                    raw_input: &self.raw_input,
                    cancel: self.cancel.clone(),
                    permit: CommandPermit(Arc::downgrade(&self.reservation)),
                },
            )
            .map(Disposition::Command)
    }
}

impl Drop for PreparedCommand {
    fn drop(&mut self) {
        *self.live.command.lock().unwrap() = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Notice {
    None,
    Job,
    Subagent,
}

// -- the service -----------------------------------------------------------

pub type ProviderResolver =
    dyn Fn(&ModelSelection) -> Result<Arc<dyn Provider>, String> + Send + Sync;

pub type InputResolver = dyn Fn(Option<&std::path::Path>, Vec<ContentPart>) -> Result<Vec<ContentPart>, String>
    + Send
    + Sync;

pub struct SessionService {
    images: Arc<std::sync::OnceLock<Arc<crate::images::ImageStore>>>,
    store: Arc<SessionStore>,
    /// Legacy/default provider retained for direct construction in tests and
    /// embeddings that deliberately do not resolve durable selections.
    provider: Arc<dyn Provider>,
    resolver: Option<Arc<ProviderResolver>>,
    creation_seed: CallConfig,
    agents: std::collections::BTreeMap<String, crate::config::AgentDefinition>,
    sandbox: crate::sandbox::SandboxConfig,
    models: crate::config::ModelRegistry,
    tools: Arc<ToolRegistry>,
    config: TurnConfig,
    bus: Arc<EventBus>,
    live: Mutex<HashMap<SessionId, Arc<Live>>>,
    lifecycle: Arc<tokio::sync::RwLock<()>>,
    /// Serializes teardown marking with automatic child-result admission.
    closing: Mutex<std::collections::HashSet<SessionId>>,
    default_workspace: Mutex<Option<String>>,
    commands: crate::interaction::CommandRegistry,
    input_resolver: Mutex<Option<Arc<InputResolver>>>,
    /// Workspace instruction policy (None = feature off). Mechanism in
    /// [`crate::instructions`]; this only holds the caller's choices.
    instructions: Mutex<Option<crate::instructions::InstructionsConfig>>,
    loop_hooks: RwLock<Option<Arc<dyn crate::turn::hooks::LoopHooks>>>,
    /// Counts a session's outstanding background work (installed by the
    /// job owner). None = no job system: nothing is ever pending.
    pending_jobs: RwLock<Option<Arc<PendingJobs>>>,
}

/// Background jobs owned by a session that are still running, or settled
/// with a completion notice not yet delivered to it.
pub type PendingJobs = dyn Fn(&SessionId) -> usize + Send + Sync;

impl SessionService {
    /// Install the probe behind [`Self::pending_jobs`].
    pub fn set_pending_jobs(&self, probe: Arc<PendingJobs>) {
        *self.pending_jobs.write().expect("pending jobs lock") = Some(probe);
    }

    /// Background jobs `session` still waits on (see [`PendingJobs`]).
    /// A delegated child that goes idle with pending jobs has not settled:
    /// their completions wake it again.
    pub fn pending_jobs(&self, session: &SessionId) -> usize {
        let probe = self.pending_jobs.read().expect("pending jobs lock").clone();
        probe.map_or(0, |probe| probe(session))
    }

    /// True while `session` or one of its delegation ancestors is being
    /// torn down: automatic wakes are suppressed in that tree.
    pub fn is_closing(&self, session: &SessionId) -> bool {
        self.tearing_down(&self.closing.lock().unwrap(), session)
    }

    pub fn plan(
        &self,
        session: &SessionId,
    ) -> Result<rness_protocol::events::PlanState, ServiceError> {
        let mut state =
            rness_protocol::events::PlanState::from_history(&self.store.history(session)?);
        if let Some(active) = self.tools.plan_selections.pending(session) {
            state.pending = Some(active);
        }
        Ok(state)
    }

    pub fn select_plan(&self, session: &SessionId, active: bool) -> Result<(), ServiceError> {
        let _activity = self
            .lifecycle
            .clone()
            .try_read_owned()
            .map_err(|_| ServiceError::Busy)?;
        self.store.history(session)?;
        if self
            .tools
            .get("exit_plan_mode")
            .and_then(|tool| tool.plan_config())
            .is_none()
        {
            return Err(ServiceError::InvalidConfig(
                "plan plugin is not enabled".into(),
            ));
        }
        self.tools.plan_selections.select(session, active);
        Ok(())
    }

    pub fn plan_store(&self) -> Arc<SessionStore> {
        self.store.clone()
    }

    pub fn file_references(
        &self,
        session: &SessionId,
        query: &crate::file_references::Query,
        cancel: &CancellationToken,
    ) -> Result<Vec<crate::file_references::Candidate>, ServiceError> {
        let workspace = self
            .store
            .workspace(session)?
            .ok_or_else(|| ServiceError::InvalidConfig("session has no workspace".into()))?;
        self.tools
            .file_references
            .list(std::path::Path::new(&workspace), query, cancel)
            .map_err(ServiceError::InvalidConfig)
    }

    pub fn reference_service(&self) -> &Arc<crate::file_references::FileReferences> {
        &self.tools.file_references
    }

    /// Layer `tools` over `session`'s own turns (not its delegated
    /// children's), shadowing same-name process tools. In memory only;
    /// read at each turn start, so changes apply from the next turn.
    /// Build it with [`ToolRegistry::scoped_empty`] on [`Self::tool_registry`].
    pub fn set_session_tools(&self, session: &SessionId, tools: Arc<ToolRegistry>) {
        self.tools.session_tools.set(session, Some(tools));
    }

    pub fn clear_session_tools(&self, session: &SessionId) {
        self.tools.session_tools.set(session, None);
    }

    /// The process-wide tool registry (for building session overlays).
    pub fn tool_registry(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    /// In-memory structured-output attachments (child-scoped capture).
    pub fn structured_outputs(&self) -> &Arc<crate::structured::StructuredOutputs> {
        &self.tools.structured
    }

    pub fn tasks(
        &self,
        session: &SessionId,
    ) -> Result<rness_protocol::events::TaskSnapshot, ServiceError> {
        Ok(rness_protocol::events::TaskSnapshot::from_history(
            &self.store.history(session)?,
        ))
    }

    pub fn commands(&self) -> &crate::interaction::CommandRegistry {
        &self.commands
    }

    pub fn set_default_workspace(&self, workspace: String) -> Result<(), ServiceError> {
        *self.default_workspace.lock().unwrap() = Self::normalize_workspace(Some(workspace))?;
        Ok(())
    }

    pub fn set_input_resolver(&self, resolver: Arc<InputResolver>) {
        *self.input_resolver.lock().unwrap() = Some(resolver);
    }
    pub fn with_agents(
        mut self,
        agents: std::collections::BTreeMap<String, crate::config::AgentDefinition>,
        models: crate::config::ModelRegistry,
    ) -> Self {
        self.agents = agents;
        self.models = models;
        self
    }

    pub fn with_sandbox(mut self, sandbox: crate::sandbox::SandboxConfig) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn agents(&self) -> &std::collections::BTreeMap<String, crate::config::AgentDefinition> {
        &self.agents
    }

    pub fn select_agent(&self, session: &SessionId, name: &str) -> Result<(), ServiceError> {
        let _activity = self
            .lifecycle
            .clone()
            .try_read_owned()
            .map_err(|_| ServiceError::Busy)?;
        let live = self.live(session);
        let _operation = live
            .operation
            .clone()
            .try_lock_owned()
            .map_err(|_| ServiceError::Busy)?;
        self.select_agent_reserved(session, name)
    }

    pub(crate) fn select_agent_reserved(
        &self,
        session: &SessionId,
        name: &str,
    ) -> Result<(), ServiceError> {
        let live = self.live(session);
        let inbox = live.inbox.lock().unwrap();
        if inbox.phase() != Phase::Idle {
            return Err(ServiceError::Busy);
        }
        let config = self.agent_config(self.config(session)?, name)?;
        self.require_workspace_for_sandbox(
            &self.store.workspace(session)?,
            self.effective_sandbox(&config),
        )?;
        if self.config(session)? != config {
            self.store
                .open(session)?
                .append(&SessionEvent::RequestConfig(config))?;
        }
        Ok(())
    }

    pub(crate) fn agent_config(
        &self,
        mut config: CallConfig,
        name: &str,
    ) -> Result<CallConfig, ServiceError> {
        let agent = self
            .agents
            .get(name)
            .ok_or_else(|| ServiceError::InvalidConfig(format!("unknown agent: {name}")))?;
        // Resolve before a profile replaces request options: neither a role
        // nor its profile may discard the session's (or parent's) restriction.
        let inherited_sandbox = config.sandbox;
        let sandbox = self
            .effective_sandbox(&config)
            .min(agent.sandbox.unwrap_or(self.sandbox.default));
        if let Some(profile) = &agent.profile {
            let ceiling = config.tool_ceiling;
            config = self
                .models
                .resolve_profile_for(profile, config.selection.as_ref().map(|s| s.route.as_str()))
                .map_err(ServiceError::InvalidConfig)?;
            config.tool_ceiling = ceiling;
        }
        if let Some(names) = &agent.tools {
            for name in names {
                if self.tools.get(name).is_none() {
                    return Err(ServiceError::InvalidConfig(format!("unknown tool: {name}")));
                }
            }
        }
        config.agent = Some(rness_protocol::events::AgentSnapshot {
            name: name.into(),
            instructions: agent.instructions.clone(),
            tools: agent.tools.clone(),
        });
        config.sandbox = (inherited_sandbox.is_some()
            || sandbox != crate::sandbox::SandboxMode::DangerFullAccess)
            .then_some(sandbox);
        self.provider_for(&config)?;
        Self::validate_config(&config)?;
        self.models
            .validate(&config)
            .map_err(ServiceError::InvalidConfig)?;
        Ok(config)
    }

    pub(crate) fn delegated_config(
        &self,
        parent: &SessionId,
        agent: Option<&str>,
    ) -> Result<CallConfig, ServiceError> {
        let mut config = self.config(parent)?;
        let mut allowed = self.tools.names();
        if let Some(ceiling) = &config.tool_ceiling {
            allowed.retain(|name| ceiling.contains(name));
        }
        if let Some(tools) = config.agent.as_ref().and_then(|agent| agent.tools.as_ref()) {
            allowed.retain(|name| tools.contains(name));
        }
        config.tool_ceiling = Some(allowed);
        // Both unnamed and named children retain the parent's restriction;
        // role resolution may only tighten it, including through a profile.
        config.agent = None;
        if let Some(name) = agent {
            if !self.agents.get(name).is_some_and(|agent| agent.subagent) {
                return Err(ServiceError::InvalidConfig(format!(
                    "agent is not enabled for delegation: {name}"
                )));
            }
            config = self.agent_config(config, name)?;
        }
        Ok(config)
    }

    pub fn new(
        store: SessionStore,
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        config: TurnConfig,
        bus: Arc<EventBus>,
    ) -> Self {
        Self {
            images: tools.images.clone(),
            store: Arc::new(store),
            provider,
            resolver: None,
            creation_seed: CallConfig::default(),
            agents: Default::default(),
            sandbox: Default::default(),
            models: Default::default(),
            tools,
            config,
            bus,
            live: Mutex::new(HashMap::new()),
            default_workspace: Mutex::new(None),
            commands: {
                let commands = crate::interaction::CommandRegistry::default();
                commands
                    .register(Arc::new(crate::interaction::HelpCommand))
                    .expect("built-in command");
                commands
                    .register(Arc::new(crate::interaction::AgentCommand))
                    .expect("built-in command");
                commands
            },
            input_resolver: Mutex::new(None),
            lifecycle: Arc::new(tokio::sync::RwLock::new(())),
            closing: Mutex::new(std::collections::HashSet::new()),
            instructions: Mutex::new(None),
            loop_hooks: RwLock::new(None),
            pending_jobs: RwLock::new(None),
        }
    }

    /// Install (or clear) the loop-level hooks used by `run_turn`.
    pub fn set_loop_hooks(&self, hooks: Option<Arc<dyn crate::turn::hooks::LoopHooks>>) {
        *self.loop_hooks.write().expect("loop hooks lock") = hooks;
    }

    fn loop_hooks(&self) -> Option<Arc<dyn crate::turn::hooks::LoopHooks>> {
        self.loop_hooks.read().expect("loop hooks lock").clone()
    }

    pub fn set_images(&self, images: Arc<crate::images::ImageStore>) -> Result<(), ServiceError> {
        self.images
            .set(images)
            .map_err(|_| ServiceError::InvalidConfig("image store already configured".into()))
    }

    pub fn set_image_processor(
        &self,
        processor: Option<(String, Arc<crate::images::ImageProcessor>)>,
    ) -> Result<(), ServiceError> {
        self.images
            .get()
            .ok_or_else(|| ServiceError::InvalidConfig("image storage is not configured".into()))?
            .set_processor(processor)
            .map_err(ServiceError::InvalidConfig)
    }

    pub fn image_policy(
        &self,
        update: Option<serde_json::Value>,
    ) -> Result<crate::images::ImagePolicy, ServiceError> {
        let store = self
            .images
            .get()
            .ok_or_else(|| ServiceError::InvalidConfig("image storage is not configured".into()))?;
        if let Some(update) = update {
            let mut value = serde_json::to_value(store.effective_request_policy(store.policy()))
                .map_err(|e| ServiceError::InvalidConfig(e.to_string()))?;
            let fields = update.as_object().ok_or_else(|| {
                ServiceError::InvalidConfig("image policy must be an object".into())
            })?;
            for (key, field) in fields {
                value[key] = field.clone();
            }
            let policy = serde_json::from_value(value)
                .map_err(|e| ServiceError::InvalidConfig(e.to_string()))?;
            store
                .set_request_policy(Some(policy))
                .map_err(ServiceError::InvalidConfig)?;
        }
        Ok(store.effective_request_policy(store.policy()))
    }

    pub fn admit_image(
        &self,
        session: &SessionId,
        data: &[u8],
        media_type: &str,
    ) -> Result<rness_protocol::events::ImageRef, ServiceError> {
        self.store.history(session)?;
        self.images
            .get()
            .ok_or_else(|| ServiceError::InvalidConfig("image storage is not configured".into()))?
            .admit_for_session(session, data, media_type)
            .map_err(ServiceError::InvalidConfig)
    }

    /// Only session-referenced images may be retrieved through this boundary.
    pub fn read_image(
        &self,
        session: &SessionId,
        id: &str,
    ) -> Result<(String, Vec<u8>), ServiceError> {
        let history = self.store.history(session)?;
        for envelope in history {
            if let SessionEvent::ToolResult(result) = &envelope.event {
                for part in &result.content {
                    if let rness_protocol::events::ToolResultContentPart::Image { attachment } =
                        part
                    {
                        if attachment.id == id {
                            let data = self
                                .images
                                .get()
                                .ok_or_else(|| {
                                    ServiceError::InvalidConfig(
                                        "image storage is not configured".into(),
                                    )
                                })?
                                .read(attachment)
                                .map_err(ServiceError::InvalidConfig)?;
                            return Ok((attachment.media_type.clone(), data));
                        }
                    }
                }
            }
            let content = match &envelope.event {
                SessionEvent::UserMessage(message) => &message.content,
                SessionEvent::AssistantMessage(message) => &message.content,
                _ => continue,
            };
            for part in content {
                if let ContentPart::Image { attachment } = part {
                    if attachment.id == id {
                        let data = self
                            .images
                            .get()
                            .ok_or_else(|| {
                                ServiceError::InvalidConfig(
                                    "image storage is not configured".into(),
                                )
                            })?
                            .read(attachment)
                            .map_err(ServiceError::InvalidConfig)?;
                        return Ok((attachment.media_type.clone(), data));
                    }
                }
            }
        }
        Err(ServiceError::InvalidConfig(
            "image is not referenced by this session".into(),
        ))
    }

    /// Configure the composition-root resolver for durable model selections.
    /// The resolver owns route tables and credentials; neither enters logs.
    pub fn with_provider_resolver(
        mut self,
        creation_seed: CallConfig,
        resolver: Arc<ProviderResolver>,
    ) -> Self {
        self.creation_seed = creation_seed;
        self.resolver = Some(resolver);
        self
    }

    fn provider_for(&self, config: &CallConfig) -> Result<Arc<dyn Provider>, ServiceError> {
        let Some(selection) = &config.selection else {
            return Ok(Arc::clone(&self.provider));
        };
        let resolver = self
            .resolver
            .as_ref()
            .ok_or_else(|| ServiceError::NoProviderResolver {
                route: selection.route.clone(),
                model: selection.model.clone(),
            })?;
        let mut provider =
            resolver(selection).map_err(|message| ServiceError::ProviderResolution {
                route: selection.route.clone(),
                model: selection.model.clone(),
                message,
            })?;
        let caps = self.models.capabilities(selection);
        // The declared model limit is the default output cap; a profile,
        // session or CLI `max_output_tokens` still wins per request.
        if let Some(limit) = caps.and_then(|caps| caps.max_output_tokens) {
            if let Some(provider) = Arc::get_mut(&mut provider) {
                provider.configure_output_limit(limit);
            }
        }
        if caps.is_some_and(|caps| caps.image_input == Some(false)) {
            Ok(Arc::new(crate::turn::provider::ImageCapabilityProvider {
                inner: provider,
            }))
        } else {
            Ok(provider)
        }
    }

    /// Resolve once for both automatic and manual policy-based compaction.
    fn compaction_provider(
        &self,
        current: &CallConfig,
        policy: &crate::turn::compaction::Policy,
    ) -> Result<Arc<dyn Provider>, ServiceError> {
        policy.validate().map_err(ServiceError::InvalidConfig)?;
        let main = self.provider_for(current)?;
        let mut config = match &policy.summary_profile {
            Some(name) => self
                .models
                .resolve_profile_for(name, current.selection.as_ref().map(|s| s.route.as_str()))
                .map_err(ServiceError::InvalidConfig)?,
            None => current.clone(),
        };
        let summary = if policy.summary_profile.is_some() {
            self.provider_for(&config)?
        } else {
            main.clone()
        };
        config.max_output_tokens = summary
            .supports_max_output_tokens()
            .then_some(policy.summary_tokens);
        Self::validate_config(&config)?;
        self.models
            .validate(&config)
            .map_err(ServiceError::InvalidConfig)?;
        if let (Some(rness_protocol::events::Reasoning::BudgetTokens { tokens }), Some(limit)) =
            (&config.reasoning, config.max_output_tokens)
        {
            if *tokens >= limit {
                return Err(ServiceError::InvalidConfig(
                    "compaction reasoning budget must be less than summary_tokens".into(),
                ));
            }
        }
        Ok(Arc::new(crate::turn::provider::SummaryProvider {
            main,
            summary,
            config,
        }))
    }

    fn validate_config(config: &CallConfig) -> Result<(), ServiceError> {
        if let Some(selection) = &config.selection {
            if selection.route.trim().is_empty() || selection.model.trim().is_empty() {
                return Err(ServiceError::InvalidConfig(
                    "selection route and model must be non-empty".into(),
                ));
            }
        }
        if let Some(rness_protocol::events::Reasoning::BudgetTokens { tokens }) = config.reasoning {
            if tokens < 1024 {
                return Err(ServiceError::InvalidConfig(
                    "reasoning budget must be at least 1024 tokens".into(),
                ));
            }
        }
        if let Some(temperature) = config.temperature {
            if !temperature.is_finite() {
                return Err(ServiceError::InvalidConfig(
                    "temperature must be finite".into(),
                ));
            }
        }
        Ok(())
    }

    /// Enable workspace instructions (AGENTS.md chain). The caller owns
    /// the policy — candidates and budget are explicit, never defaulted.
    pub fn set_instructions(&self, config: crate::instructions::InstructionsConfig) {
        *self.instructions.lock().unwrap() = Some(config);
    }

    /// Turn-start baseline check ([`crate::instructions::ensure`]); the
    /// turn loop repeats it after any mid-turn compaction.
    fn ensure_instructions(
        &self,
        log: &mut crate::session::log::SessionLog,
    ) -> Result<(), ServiceError> {
        let Some(config) = self.instructions.lock().unwrap().clone() else {
            return Ok(());
        };
        crate::instructions::ensure(&self.store, log, &config).map_err(|e| match e {
            crate::instructions::EnsureError::Replay(e) => ServiceError::Replay(e),
            crate::instructions::EnsureError::Log(e) => ServiceError::Log(e),
        })?;
        Ok(())
    }

    /// The underlying store, for read-side queries not wrapped here
    /// (ancestry, children, raw history).
    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// The kernel bus this service emits lifecycle events on, for
    /// subscribers that need engine-adjacent wiring (subagent settle
    /// notifications).
    pub fn bus(&self) -> &Arc<EventBus> {
        &self.bus
    }

    fn live(&self, session: &SessionId) -> Arc<Live> {
        Arc::clone(
            self.live
                .lock()
                .unwrap()
                .entry(session.clone())
                .or_default(),
        )
    }

    // -- session lifecycle -------------------------------------------------

    /// Create a new root session. Returns its id; no turn starts. The
    /// explicit composition-root seed is committed once, immediately after
    /// the header, so HTTP-created sessions carry the same selection.
    fn normalize_workspace(workspace: Option<String>) -> Result<Option<String>, ServiceError> {
        workspace
            .map(|path| {
                let root = std::fs::canonicalize(&path)
                    .map_err(|e| ServiceError::InvalidConfig(format!("workspace {path}: {e}")))?;
                if !root.is_dir() {
                    return Err(ServiceError::InvalidConfig(format!(
                        "workspace {path} is not a directory"
                    )));
                }
                root.to_str().map(str::to_owned).ok_or_else(|| {
                    ServiceError::InvalidConfig("workspace must be valid UTF-8".into())
                })
            })
            .transpose()
    }

    fn require_workspace_for_sandbox(
        &self,
        workspace: &Option<String>,
        sandbox: crate::sandbox::SandboxMode,
    ) -> Result<(), ServiceError> {
        if workspace.is_none() && sandbox != crate::sandbox::SandboxMode::DangerFullAccess {
            return Err(ServiceError::InvalidConfig(
                "a session workspace is required when sandboxing is configured; set a default workspace or create the session with one".into(),
            ));
        }
        Ok(())
    }

    pub fn create(&self, workspace: Option<String>) -> Result<SessionId, ServiceError> {
        let workspace = workspace.or_else(|| self.default_workspace.lock().unwrap().clone());
        let workspace = Self::normalize_workspace(workspace)?;
        let seed = self.creation_config()?;
        self.require_workspace_for_sandbox(&workspace, self.effective_sandbox(&seed))?;
        let mut log = self.store.create(workspace)?;
        if seed != CallConfig::default() {
            log.append(&SessionEvent::RequestConfig(seed))?;
        }
        let session = log.session().clone();
        self.bus.emit::<SessionCreatedEv>(&SessionCreatedNotice {
            session: session.clone(),
            workspace: self.store.workspace(&session).ok().flatten(),
            delegation: None,
        });
        Ok(session)
    }

    /// Create a delegated fresh session with this service's explicit seed.
    /// Spawned children therefore resolve the same model selection as roots.
    pub fn create_delegated(
        &self,
        workspace: Option<String>,
        delegation: rness_protocol::branch::Delegation,
    ) -> Result<SessionId, ServiceError> {
        let workspace = match workspace {
            Some(path) => Some(path),
            None => self.store.workspace(&delegation.parent)?,
        };
        let workspace = Self::normalize_workspace(workspace)?;
        let mut seed = self.creation_config()?;
        if let Some(parent_sandbox) = self.config(&delegation.parent)?.sandbox {
            seed.sandbox = Some(self.effective_sandbox(&seed).min(parent_sandbox));
        }
        self.require_workspace_for_sandbox(&workspace, self.effective_sandbox(&seed))?;
        let mut log = self.store.create_delegated(workspace, delegation)?;
        if seed != CallConfig::default() {
            log.append(&SessionEvent::RequestConfig(seed))?;
        }
        let session = log.session().clone();
        let delegation = self.store.delegation(&session).ok().flatten();
        self.bus.emit::<SessionCreatedEv>(&SessionCreatedNotice {
            session: session.clone(),
            workspace: self.store.workspace(&session).ok().flatten(),
            delegation,
        });
        Ok(session)
    }

    fn creation_config(&self) -> Result<CallConfig, ServiceError> {
        Self::validate_config(&self.creation_seed)?;
        let mut seed = self.creation_seed.clone();
        let sandbox = self.effective_sandbox(&seed).min(self.sandbox.default);
        // Keep opt-in defaults absent, but always persist restricted policy.
        if seed.sandbox.is_some() || sandbox != crate::sandbox::SandboxMode::DangerFullAccess {
            seed.sandbox = Some(sandbox);
        }
        Ok(seed)
    }

    /// Fork `session` at `at` (or its tip). Prefix request options replay
    /// into the child, but sandbox authority cannot exceed the current parent.
    pub fn fork(&self, session: &SessionId, at: Option<String>) -> Result<SessionId, ServiceError> {
        let mut log = self.store.fork(session, at)?;
        self.tighten_fork_sandbox(&mut log, session)?;
        Ok(log.session().clone())
    }

    /// Fork a delegated child, retaining current source and delegating-parent
    /// sandbox restrictions even when the inherited prefix predates them.
    pub fn fork_delegated(
        &self,
        session: &SessionId,
        at: Option<String>,
        delegation: rness_protocol::branch::Delegation,
    ) -> Result<SessionId, ServiceError> {
        let parent = delegation.parent.clone();
        let mut log = self.store.fork_delegated(session, at, delegation)?;
        self.tighten_fork_sandbox(&mut log, session)?;
        if parent != *session {
            self.tighten_fork_sandbox(&mut log, &parent)?;
        }
        Ok(log.session().clone())
    }

    fn tighten_fork_sandbox(
        &self,
        log: &mut crate::session::log::SessionLog,
        parent: &SessionId,
    ) -> Result<(), ServiceError> {
        let parent_sandbox = self.effective_sandbox(&self.config(parent)?);
        let mut config = self.config(log.session())?;
        if parent_sandbox < self.effective_sandbox(&config) {
            config.sandbox = Some(parent_sandbox);
            log.append(&SessionEvent::RequestConfig(config))?;
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<SessionId>, ServiceError> {
        Ok(self.store.list()?)
    }

    /// List only user-created sessions (excludes subagent children).
    pub fn list_roots(&self) -> Result<Vec<SessionId>, ServiceError> {
        Ok(self.store.list_roots()?)
    }

    /// User-created sessions, most recently active first, optionally only
    /// those whose workspace is `workspace` (compared after canonicalizing,
    /// as recorded workspaces are canonical).
    pub fn recent_roots(
        &self,
        workspace: Option<&str>,
    ) -> Result<Vec<crate::session::branch::SessionSummary>, ServiceError> {
        let wanted = workspace.map(|path| {
            std::fs::canonicalize(path)
                .ok()
                .and_then(|p| p.to_str().map(str::to_owned))
                .unwrap_or_else(|| path.to_owned())
        });
        let mut all = self.store.recent_roots()?;
        if let Some(wanted) = wanted {
            all.retain(|s| s.workspace.as_deref() == Some(wanted.as_str()));
        }
        Ok(all)
    }

    pub fn phase(&self, session: &SessionId) -> Phase {
        self.live(session).inbox.lock().unwrap().phase()
    }

    /// Show `text` to whoever is viewing `session` (TUI notice, SSE frame).
    /// Ephemeral: nothing is logged and the model never sees it. Control
    /// characters are removed so a plugin cannot inject terminal codes.
    pub fn notify(&self, session: &SessionId, text: &str) -> Result<(), ServiceError> {
        /// Notices are one-line-ish status messages, not documents.
        const MAX_NOTICE_BYTES: usize = 4096;
        self.store.workspace(session)?;
        // Same deceptive/escape set as titles, but newlines and tabs stay.
        let mut text: String = text
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !crate::titles::is_control(*c))
            .collect();
        if text.len() > MAX_NOTICE_BYTES {
            let mut end = MAX_NOTICE_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            text.push('…');
        }
        if text.trim().is_empty() {
            return Err(ServiceError::InvalidConfig("notice text is empty".into()));
        }
        self.bus.emit::<FrameEv>(&Frame::Notice {
            session: session.clone(),
            text,
        });
        Ok(())
    }

    /// Get the current title for a session (last `session/title` event
    /// wins, including one queued for the running turn). Reads only the
    /// session's own log (not fork ancestors), since titles are leaf-local.
    pub fn title(&self, session: &SessionId) -> Result<Option<String>, ServiceError> {
        Ok(self.title_with_source(session)?.map(|(t, _)| t))
    }

    /// Current title and how it was produced (`user` = pinned).
    pub fn title_with_source(
        &self,
        session: &SessionId,
    ) -> Result<Option<(String, rness_protocol::events::TitleSource)>, ServiceError> {
        effective_title(&self.store, &self.live(session), session)
    }

    /// The session's human-typed prompts, oldest first — own log only, so a
    /// fork does not inherit its parent's (injected context, hook messages
    /// and job notices excluded; same filter as the `prompt` event index).
    pub fn human_prompts(&self, session: &SessionId) -> Result<Vec<String>, ServiceError> {
        Ok(self
            .store
            .read_session(session)?
            .iter()
            .filter_map(|e| crate::titles::human_text(&e.event))
            .collect())
    }

    /// Set a session title explicitly (a rename, `/title unpin`, `/title
    /// auto`): pin rules are bypassed. Normalized to one terminal-safe line
    /// within the default byte cap. A `user` title pins against
    /// [`Self::offer_title`]. During a turn the title is queued and committed
    /// at the next boundary; readers see it at once.
    pub fn set_title(
        &self,
        session: &SessionId,
        title: String,
        source: rness_protocol::events::TitleSource,
        max_bytes: usize,
    ) -> Result<(), ServiceError> {
        let title = self.title_event(title, source, max_bytes)?;
        commit_title(
            &self.store,
            &self.live(session),
            &self.bus,
            session,
            title,
            true,
        )?;
        Ok(())
    }

    /// Offer an automatic title under the pin rules: a `user` title is
    /// never replaced, and a `fallback` only fills an untitled session.
    /// Returns whether it was accepted.
    pub fn offer_title(
        &self,
        session: &SessionId,
        title: String,
        source: rness_protocol::events::TitleSource,
        max_bytes: usize,
    ) -> Result<bool, ServiceError> {
        let title = self.title_event(title, source, max_bytes)?;
        commit_title(
            &self.store,
            &self.live(session),
            &self.bus,
            session,
            title,
            false,
        )
    }

    /// Persist titles queued while an idle writer (compaction, prune) held
    /// the log (see `commit_title`).
    fn drain_queued_titles(&self, log: &mut crate::session::log::SessionLog, session: &SessionId) {
        let live = self.live(session);
        let _inbox = live.inbox.lock().unwrap();
        drain_titles(log, &live);
    }

    fn title_event(
        &self,
        title: String,
        source: rness_protocol::events::TitleSource,
        max_bytes: usize,
    ) -> Result<rness_protocol::events::SessionTitle, ServiceError> {
        crate::titles::validate_max_bytes(max_bytes).map_err(ServiceError::InvalidConfig)?;
        let title = crate::titles::normalize(&title, max_bytes);
        if title.is_empty() {
            return Err(ServiceError::InvalidConfig("title is empty".into()));
        }
        Ok(rness_protocol::events::SessionTitle { title, source })
    }

    /// Profile-aware LLM completion for plugins.
    ///
    /// Resolves `profile` (or falls back to `session`'s current model when
    /// `None`), builds a one-shot `summarize_step` call, and returns the
    /// text response.  The call is bounded by `timeout`; `max_output_tokens`
    /// caps the reply where the provider supports it.
    #[allow(clippy::too_many_arguments)]
    pub async fn llm_complete(
        &self,
        session: &SessionId,
        system: &str,
        prompt: &str,
        profile: Option<&str>,
        max_output_tokens: Option<u32>,
        timeout: std::time::Duration,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<String, ServiceError> {
        let session_config = self.config(session)?;
        let config = match profile {
            Some(name) => self
                .models
                .resolve_profile_for(
                    name,
                    session_config.selection.as_ref().map(|s| s.route.as_str()),
                )
                .map_err(ServiceError::InvalidConfig)?,
            None => session_config,
        };
        let provider = self.provider_for(&config)?;
        let context = crate::session::projection::ModelContext {
            turns: vec![crate::session::projection::ModelTurn::User {
                content: vec![ContentPart::Text {
                    text: prompt.to_string(),
                }],
            }],
            config: CallConfig {
                max_output_tokens: max_output_tokens
                    .filter(|_| provider.supports_max_output_tokens()),
                ..Default::default()
            },
            ..Default::default()
        };
        let result = tokio::time::timeout(
            timeout,
            provider.summarize_step(
                crate::turn::provider::StepRequest {
                    context: &context,
                    system,
                    tools: &[],
                    on_delta: None,
                },
                &cancel,
            ),
        )
        .await;
        match result {
            Ok(crate::turn::provider::StepOutcome::Committed(msg)) => {
                let text: String = msg
                    .content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("")
                    .trim()
                    .to_string();
                if text.is_empty() {
                    Err(ServiceError::Summarizer("empty LLM response".into()))
                } else {
                    Ok(text)
                }
            }
            Ok(crate::turn::provider::StepOutcome::Cancelled { .. }) => {
                Err(ServiceError::Summarizer("cancelled".into()))
            }
            Ok(crate::turn::provider::StepOutcome::Failed { error, .. }) => {
                Err(ServiceError::Summarizer(error.message))
            }
            Err(_elapsed) => Err(ServiceError::Summarizer(format!(
                "LLM call timed out after {}s",
                timeout.as_secs()
            ))),
        }
    }

    // -- read side ---------------------------------------------------------

    /// Frontend transcript (attempts and all), derived across forks.
    pub fn transcript(&self, session: &SessionId) -> Result<Transcript, ServiceError> {
        Ok(transcript(&self.store.history(session)?))
    }

    /// Invariant-checked replay (history + model context).
    pub fn replay(&self, session: &SessionId) -> Result<Replayed, ServiceError> {
        Ok(replay(&self.store, session)?)
    }

    // -- input -------------------------------------------------------------

    /// Reserve engine quiescence for extension lifecycle changes. Fails rather
    /// than waiting on a turn that may itself be waiting on the plugin host.
    /// Holding the returned guard rejects new sends and compactions.
    pub fn try_extension_maintenance(
        &self,
    ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, ServiceError> {
        self.lifecycle
            .clone()
            .try_write_owned()
            .map_err(|_| ServiceError::Busy)
    }

    /// Submit user input. Classification (docs §5):
    /// - idle + followup/steer → committed, a turn burst starts now
    /// - idle + inject → committed, nothing runs
    /// - running + followup → queued; runs as its own turn after this one
    /// - running + steer/inject → committed at the next step boundary
    pub fn send(
        &self,
        session: &SessionId,
        intent: UserIntent,
        content: Vec<ContentPart>,
    ) -> Result<Disposition, ServiceError> {
        self.send_or_retry(session, intent, content, false, Notice::None, None)
    }

    /// [`Self::send`] for a blocking thread (never an async worker): waits up
    /// to [`SEND_QUEUE_WAIT`] for the operation lock so concurrent sends to one
    /// session serialize (later ones queue as followups) instead of failing
    /// `Busy`. Maintenance and running commands still reject.
    fn send_blocking(
        &self,
        session: &SessionId,
        intent: UserIntent,
        content: Vec<ContentPart>,
    ) -> Result<Disposition, ServiceError> {
        self.send_admitted(
            session,
            intent,
            content,
            false,
            Notice::None,
            None,
            None,
            SEND_QUEUE_WAIT,
        )
    }

    /// Deliver an event an MCP channel server pushed (`server` names it).
    /// `Followup` queues behind a running turn; `Steer` joins it at the next
    /// step boundary. Either starts a turn on an idle session. The text is
    /// never run as a slash command or expanded into a skill.
    pub fn send_channel(
        &self,
        session: &SessionId,
        intent: UserIntent,
        text: String,
        server: String,
    ) -> Result<Disposition, ServiceError> {
        if !matches!(intent, UserIntent::Followup | UserIntent::Steer) {
            return Err(ServiceError::InvalidConfig(
                "a channel event is a followup or a steer".into(),
            ));
        }
        if text.trim().is_empty() {
            return Err(ServiceError::InvalidConfig(
                "a channel event must be nonempty text".into(),
            ));
        }
        self.send_or_retry_sourced(
            session,
            intent,
            vec![ContentPart::Text { text }],
            false,
            Notice::None,
            None,
            Some(MessageSource::Channel { server }),
        )
    }

    /// Deliver a background completion at the next step, waking an idle owner.
    pub fn notify_job(
        &self,
        session: &SessionId,
        text: String,
    ) -> Result<Disposition, ServiceError> {
        self.send_or_retry(
            session,
            UserIntent::Steer,
            vec![ContentPart::Text { text }],
            false,
            Notice::Job,
            None,
        )
    }

    /// Await reservations and retain them through admission, avoiding a retry race.
    pub async fn notify_job_wait(
        &self,
        session: &SessionId,
        text: String,
    ) -> Result<Disposition, ServiceError> {
        let activity = self.lifecycle.clone().read_owned().await;
        let operation = self.live(session).operation.clone().lock_owned().await;
        self.send_or_retry(
            session,
            UserIntent::Steer,
            vec![ContentPart::Text { text }],
            false,
            Notice::Job,
            Some((activity, operation)),
        )
    }

    /// Record user intervention without waking an idle principal. Await the
    /// invoking command's reservation and use the normal single-writer inbox.
    pub(crate) async fn notify_user_intervention(
        &self,
        session: &SessionId,
        text: String,
    ) -> Result<Disposition, ServiceError> {
        let activity = self.lifecycle.clone().read_owned().await;
        let operation = self.live(session).operation.clone().lock_owned().await;
        self.send_or_retry(
            session,
            UserIntent::Inject,
            vec![ContentPart::Text { text }],
            false,
            Notice::Subagent,
            Some((activity, operation)),
        )
    }

    /// Deliver a continuable child's closing answer. Wait out command
    /// reservations instead of dropping busy notices.
    pub async fn notify_subagent_settled(
        &self,
        session: &SessionId,
        text: String,
    ) -> Result<Disposition, ServiceError> {
        self.notify_subagent_settled_as(session, text, None).await
    }

    /// [`Self::notify_subagent_settled`] with a durable source id
    /// (`settle:<child>:<turn>`), recorded as `JobCompletion` so frontends
    /// render it as a notice (not as typed input) and recovery can dedupe it.
    pub async fn notify_subagent_settled_as(
        &self,
        session: &SessionId,
        text: String,
        id: Option<String>,
    ) -> Result<Disposition, ServiceError> {
        let source = id.map(|id| MessageSource::JobCompletion { id });
        let activity = self.lifecycle.clone().read_owned().await;
        let operation = self.live(session).operation.clone().lock_owned().await;
        let mut lineage = vec![session.clone()];
        while let Some(delegation) = self.store.delegation(lineage.last().unwrap())? {
            if lineage.contains(&delegation.parent) {
                return Err(ServiceError::InvalidConfig(
                    "cyclic subagent lineage".into(),
                ));
            }
            lineage.push(delegation.parent);
        }
        loop {
            {
                // Hold through admission: teardown cannot race the idle wake.
                let closing = self.closing.lock().unwrap();
                let teardown = lineage.iter().any(|id| closing.contains(id));
                if !teardown || self.phase(session) == Phase::Idle {
                    let intent = if teardown {
                        UserIntent::Inject
                    } else {
                        UserIntent::Steer
                    };
                    return self.send_or_retry_sourced(
                        session,
                        intent,
                        vec![ContentPart::Text { text }],
                        false,
                        Notice::Subagent,
                        Some((activity, operation)),
                        source,
                    );
                }
            }
            // Cancelled bursts park queued input. Let the writer retire before
            // logging a teardown notice, so the result remains durable.
            self.cancel(session);
            self.join(session).await;
            // Another joiner may already own the handle; do not spin while
            // waiting for that burst to publish Idle.
            tokio::task::yield_now().await;
        }
    }

    /// Teardown is distinct from interrupting a turn: suppress automatic wakes
    /// for this session and its descendants for the remainder of this host.
    ///
    /// The cancel cascades to every delegated descendant (one-shot and
    /// continuable): their current turns end `cancelled`, continuable
    /// children stay resumable, and their settle notices are only logged.
    /// [`SessionTeardownEv`] then lets job owners stop background work.
    pub fn begin_teardown(&self, session: &SessionId) {
        let descendants = self.close_tree(session);
        self.bus.emit::<SessionTeardownEv>(&SessionTeardownNotice {
            root: session.clone(),
            descendants,
        });
    }

    /// The session half of [`Self::begin_teardown`], without the job event:
    /// mark `session` closing (no more automatic wakes in its tree) and
    /// cancel its turn and its descendants' turns. Returns the descendants.
    pub fn close_tree(&self, session: &SessionId) -> Vec<SessionId> {
        {
            let mut closing = self.closing.lock().unwrap();
            closing.insert(session.clone());
            self.cancel(session);
        }
        let descendants = self.descendants(session).unwrap_or_else(|error| {
            tracing::warn!(session = %session, %error, "teardown could not list descendants");
            Vec::new()
        });
        for child in &descendants {
            self.cancel(child);
        }
        descendants
    }

    /// Delegated descendants of `root` (children, grandchildren, ...),
    /// breadth-first, from the store's in-memory delegation index (a header
    /// scan only when session directories came or went since the last one).
    pub fn descendants(&self, root: &SessionId) -> Result<Vec<SessionId>, ServiceError> {
        Ok(self.store.delegated_descendants(root)?)
    }

    /// Cancel `root`'s current turn and those of all its delegated
    /// descendants. Interrupt only: no session is closed.
    pub fn cancel_tree(&self, root: &SessionId) -> Result<(), ServiceError> {
        self.cancel(root);
        for child in self.descendants(root)? {
            self.cancel(&child);
        }
        Ok(())
    }

    /// True when `session` or one of its delegation ancestors is being torn
    /// down (callers hold the `closing` lock through admission).
    fn tearing_down(
        &self,
        closing: &std::collections::HashSet<SessionId>,
        session: &SessionId,
    ) -> bool {
        if closing.is_empty() {
            return false;
        }
        let mut node = session.clone();
        let mut seen = vec![];
        loop {
            if closing.contains(&node) {
                return true;
            }
            match self.store.delegation(&node) {
                Ok(Some(d)) if !seen.contains(&d.parent) => {
                    seen.push(node);
                    node = d.parent;
                }
                _ => return false,
            }
        }
    }

    /// Continue a failed turn from durable context without appending user content.
    pub fn retry(&self, session: &SessionId) -> Result<Disposition, ServiceError> {
        self.send_or_retry(
            session,
            UserIntent::Followup,
            vec![],
            true,
            Notice::None,
            None,
        )
    }

    /// Idle-only admission for a durable external queue. The ID is committed in
    /// the same fsynced envelope as the prompt; replay never submits it twice.
    /// false means busy: the caller must retain its durable pending record.
    pub fn deliver_external_once(
        &self,
        session: &SessionId,
        id: &str,
        text: String,
    ) -> Result<bool, ServiceError> {
        if text.trim().is_empty() || text.trim_start().starts_with('/') {
            return Err(ServiceError::InvalidConfig(
                "external prompts must be nonempty chat text, not commands".into(),
            ));
        }
        let activity = self
            .lifecycle
            .clone()
            .try_read_owned()
            .map_err(|_| ServiceError::Busy)?;
        let live = self.live(session);
        let operation = live
            .operation
            .clone()
            .try_lock_owned()
            .map_err(|_| ServiceError::Busy)?;
        if self.store.history(session)?.iter().any(|e| matches!(&e.event,
            SessionEvent::UserMessage(m) if matches!(&m.source, Some(MessageSource::ExternalPrompt { id: key }) if key == id))) {
            return Ok(true);
        }
        if self.closing.lock().unwrap().contains(session)
            || live.inbox.lock().unwrap().phase() != Phase::Idle
        {
            return Ok(false);
        }
        self.send_or_retry_sourced(
            session,
            UserIntent::Followup,
            vec![ContentPart::Text { text }],
            false,
            Notice::None,
            Some((activity, operation)),
            Some(MessageSource::ExternalPrompt { id: id.into() }),
        )?;
        Ok(true)
    }

    /// Steer a turn that is already running: the content reaches the model at
    /// its next step boundary (a steer accepted during the final step runs as
    /// its own turn in the same burst). Never starts a turn: false means the
    /// session is idle and the caller must prompt instead. Plain chat input
    /// (text and images admitted to this session), never a slash command —
    /// for external clients (ACP `_session/steering`) whose prompt is still
    /// waiting on this burst.
    pub fn steer_running(
        &self,
        session: &SessionId,
        content: Vec<ContentPart>,
    ) -> Result<bool, ServiceError> {
        let meaningful = content.iter().any(|part| match part {
            ContentPart::Text { text } => !text.trim().is_empty(),
            _ => true,
        });
        if !meaningful
            || content
                .iter()
                .any(|part| !matches!(part, ContentPart::Text { .. } | ContentPart::Image { .. }))
        {
            return Err(ServiceError::InvalidConfig(
                "a steer must be nonempty text or images".into(),
            ));
        }
        for part in &content {
            if let ContentPart::Image { attachment } = part {
                let images = self.images.get().ok_or_else(|| {
                    ServiceError::InvalidConfig("image storage is not configured".into())
                })?;
                if !images.admitted_for_session(session, &attachment.id) {
                    return Err(ServiceError::InvalidConfig(
                        "image was not uploaded to this session".into(),
                    ));
                }
            }
        }
        if self.closing.lock().unwrap().contains(session) {
            return Ok(false);
        }
        let live = self.live(session);
        // The phase check and the submit share the inbox lock, and the turn
        // loop decides to go idle under the same lock: a steer accepted here
        // is always drained by this burst.
        let mut inbox = live.inbox.lock().unwrap();
        if inbox.phase() != Phase::Running {
            return Ok(false);
        }
        let (_, disposition) = inbox.submit(UserIntent::Steer, content);
        debug_assert_eq!(disposition, Disposition::Queued);
        Ok(true)
    }

    pub async fn notify_job_once(
        &self,
        session: &SessionId,
        id: &str,
        text: String,
    ) -> Result<bool, ServiceError> {
        self.notice_once(session, id, text, UserIntent::Steer).await
    }

    /// [`Self::notify_job_once`] as a log-only Inject: it never starts a
    /// turn. An idle session gets the notice appended; a turn running here
    /// sees it at its next step boundary. Deduplicated by the same durable
    /// source id.
    pub async fn inject_job_once(
        &self,
        session: &SessionId,
        id: &str,
        text: String,
    ) -> Result<bool, ServiceError> {
        self.notice_once(session, id, text, UserIntent::Inject)
            .await
    }

    async fn notice_once(
        &self,
        session: &SessionId,
        id: &str,
        text: String,
        intent: UserIntent,
    ) -> Result<bool, ServiceError> {
        let activity = self.lifecycle.clone().read_owned().await;
        let live = self.live(session);
        let operation = live.operation.clone().lock_owned().await;
        if self.store.history(session)?.iter().any(|e| matches!(&e.event, SessionEvent::UserMessage(message) if matches!(&message.source, Some(rness_protocol::events::MessageSource::JobCompletion { id: key }) if key == id))) { return Ok(true); }
        let mut pending = live.job_pending.lock().unwrap();
        if live.inbox.lock().unwrap().phase() == Phase::Idle {
            pending.remove(id);
        }
        if pending.contains(id) {
            return Ok(false);
        }
        self.send_or_retry_sourced(
            session,
            intent,
            vec![ContentPart::Text { text }],
            false,
            Notice::Job,
            Some((activity, operation)),
            Some(rness_protocol::events::MessageSource::JobCompletion { id: id.into() }),
        )?;
        pending.insert(id.into());
        Ok(false)
    }

    fn send_or_retry(
        &self,
        session: &SessionId,
        intent: UserIntent,
        content: Vec<ContentPart>,
        retry: bool,
        notice: Notice,
        reservation: Option<(
            tokio::sync::OwnedRwLockReadGuard<()>,
            tokio::sync::OwnedMutexGuard<()>,
        )>,
    ) -> Result<Disposition, ServiceError> {
        self.send_or_retry_sourced(session, intent, content, retry, notice, reservation, None)
    }
    fn send_or_retry_sourced(
        &self,
        session: &SessionId,
        intent: UserIntent,
        content: Vec<ContentPart>,
        retry: bool,
        notice: Notice,
        reservation: Option<(
            tokio::sync::OwnedRwLockReadGuard<()>,
            tokio::sync::OwnedMutexGuard<()>,
        )>,
        source: Option<rness_protocol::events::MessageSource>,
    ) -> Result<Disposition, ServiceError> {
        self.send_admitted(
            session,
            intent,
            content,
            retry,
            notice,
            reservation,
            source,
            std::time::Duration::ZERO,
        )
    }

    /// [`Self::send_or_retry_sourced`]; `wait` bounds how long to queue for the
    /// per-session operation lock when another short operation (typically a
    /// concurrent send) holds it. Non-zero only from a blocking thread.
    #[allow(clippy::too_many_arguments)]
    fn send_admitted(
        &self,
        session: &SessionId,
        intent: UserIntent,
        content: Vec<ContentPart>,
        retry: bool,
        notice: Notice,
        reservation: Option<(
            tokio::sync::OwnedRwLockReadGuard<()>,
            tokio::sync::OwnedMutexGuard<()>,
        )>,
        source: Option<rness_protocol::events::MessageSource>,
        wait: std::time::Duration,
    ) -> Result<Disposition, ServiceError> {
        let remote = matches!(
            source,
            Some(MessageSource::ExternalPrompt { .. } | MessageSource::Channel { .. })
        );
        if notice == Notice::None && !remote {
            if let [ContentPart::Text { text }] = content.as_slice() {
                if let Some(command) = self.prepare_command(session, text)? {
                    return command.execute(self);
                }
            }
        }
        let workspace = self.store.workspace(session)?.map(std::path::PathBuf::from);
        if let Some(path) = &workspace {
            if !path.is_absolute() || !path.is_dir() {
                return Err(ServiceError::InvalidConfig(format!(
                    "session workspace is not an available absolute directory: {}",
                    path.display()
                )));
            }
        }
        // Channel events are remote text: never expanded into skills.
        let resolver = match source {
            Some(MessageSource::Channel { .. }) => None,
            _ => self.input_resolver.lock().unwrap().clone(),
        };
        let content = match resolver {
            Some(resolve) => {
                resolve(workspace.as_deref(), content).map_err(ServiceError::InvalidConfig)?
            }
            None => content,
        };
        for part in &content {
            if let ContentPart::Image { attachment } = part {
                let images = self.images.get().ok_or_else(|| {
                    ServiceError::InvalidConfig("image storage is not configured".into())
                })?;
                if !images.admitted_for_session(session, &attachment.id)
                    && self.read_image(session, &attachment.id).is_err()
                {
                    return Err(ServiceError::InvalidConfig(
                        "image was not uploaded to this session".into(),
                    ));
                }
                images
                    .read(attachment)
                    .map_err(ServiceError::InvalidConfig)?;
            }
        }
        // Job completions during teardown of this tree are only logged (no
        // wake). Checked before the command/inbox locks: `closing` is taken first.
        let intent = if notice == Notice::Job
            && intent == UserIntent::Steer
            && self.tearing_down(&self.closing.lock().unwrap(), session)
        {
            UserIntent::Inject
        } else {
            intent
        };
        let live = self.live(session);
        let (activity, _operation) = match reservation {
            Some(reservation) => reservation,
            None => {
                let activity = self
                    .lifecycle
                    .clone()
                    .try_read_owned()
                    .map_err(|_| ServiceError::Busy)?;
                let operation = match live.operation.clone().try_lock_owned() {
                    Ok(operation) => operation,
                    Err(_) if !wait.is_zero() => {
                        // Blocking thread only (`wait` is non-zero from
                        // `send_blocking`): queue FIFO behind the holder.
                        let lock = live.operation.clone().lock_owned();
                        tokio::runtime::Handle::current()
                            .block_on(tokio::time::timeout(wait, lock))
                            .map_err(|_| ServiceError::Busy)?
                    }
                    Err(_) => return Err(ServiceError::Busy),
                };
                (activity, operation)
            }
        };
        let command = live.command.lock().unwrap();
        if command.is_some() {
            return Err(ServiceError::Busy);
        }
        crate::session::replay::require_known(&self.store.history(session)?)?;
        let request_config = self.config(session)?;
        let images_forbidden = request_config
            .selection
            .as_ref()
            .and_then(|selection| self.models.capabilities(selection))
            .is_some_and(|caps| caps.image_input == Some(false));
        if images_forbidden {
            let contains_image = |parts: &[ContentPart]| {
                parts
                    .iter()
                    .any(|part| matches!(part, ContentPart::Image { .. }))
            };
            let context = crate::session::projection::model_context(&self.store.history(session)?);
            let history_has_images = context.turns.iter().any(|turn| match turn {
                crate::session::projection::ModelTurn::User { content }
                | crate::session::projection::ModelTurn::Assistant { content } => {
                    contains_image(content)
                }
                crate::session::projection::ModelTurn::ToolResults { results } => {
                    results.iter().any(|r| {
                        r.content.iter().any(|p| {
                            matches!(
                                p,
                                rness_protocol::events::ToolResultContentPart::Image { .. }
                            )
                        })
                    })
                }
            });
            if contains_image(&content) || history_has_images {
                return Err(ServiceError::InvalidConfig(
                    "selected model explicitly disables image input".into(),
                ));
            }
        }
        let mut inbox = live.inbox.lock().unwrap();
        if retry {
            if inbox.phase() != Phase::Idle {
                return Err(ServiceError::Busy);
            }
            let history = self.store.history(session)?;
            // Skip non-conversational bookkeeping that can land after a
            // turn ends: request config, hook audit pairs drained after
            // the turn (e.g. time/tmux-context pre_step hooks), titles.
            let tip = history.iter().rev().find(|e| {
                !matches!(
                    e.event,
                    SessionEvent::RequestConfig(_)
                        | SessionEvent::HookInvoked(_)
                        | SessionEvent::HookResult(_)
                        | SessionEvent::Title(_)
                )
            });
            if !matches!(
                tip.map(|e| &e.event),
                Some(SessionEvent::TurnEnded {
                    outcome: rness_protocol::events::TurnOutcome::Failed,
                    ..
                })
            ) {
                return Err(ServiceError::InvalidConfig(
                    "retry requires a failed turn at the session tip".into(),
                ));
            }
        }
        // Job completions resume idle owners just like other followups. A
        // lifetime wake count silently strands valid chains of background work;
        // duplicate completions are handled by job settlement / durable IDs.
        let (intent, disposition) = inbox.submit_sourced(intent, content.clone(), source.clone());
        match &disposition {
            Disposition::Command(_) => unreachable!("inbox does not execute commands"),
            Disposition::Queued => {}
            Disposition::LogOnly => {
                drop(inbox);
                let mut log = self.store.open(session)?;
                log.append(&SessionEvent::UserMessage(UserMessage {
                    intent,
                    content,
                    source,
                }))?;
            }
            Disposition::StartTurn => {
                // Resolve before committing the prompt or flipping phase:
                // an unavailable selected provider must not leave a session
                // running with an input it cannot process.
                let request_config = self.config(session)?;
                let policy = request_config
                    .selection
                    .as_ref()
                    .and_then(|s| {
                        self.config
                            .compaction
                            .get(&format!("{}/{}", s.route, s.model))
                    })
                    .or_else(|| self.config.compaction.get("default"));
                let provider = match policy {
                    Some(policy) => self.compaction_provider(&request_config, policy)?,
                    None => self.provider_for(&request_config)?,
                };
                let mut log = self.store.open(session)?;
                crate::turn::compaction::recover(&mut log)?;
                // Workspace instructions precede the prompt that opens
                // the turn (dsh baseline order).
                self.ensure_instructions(&mut log)?;
                if !retry {
                    // Followups parked by a cancelled/failed burst were
                    // submitted before this input: they open the turn and
                    // this one queues behind them (user intent order). The
                    // inbox changes only after the prompt is durable.
                    let parked = inbox.peek_followup().cloned();
                    let opening = parked.clone().unwrap_or_else(|| crate::inbox::Pending {
                        source: source.clone(),
                        intent,
                        content: content.clone(),
                    });
                    log.append(&SessionEvent::UserMessage(UserMessage {
                        intent: opening.intent,
                        content: opening.content,
                        source: opening.source,
                    }))?;
                    if parked.is_some() {
                        inbox.pop_followup();
                        inbox.push_followup(crate::inbox::Pending {
                            source,
                            intent,
                            content,
                        });
                    }
                }
                let all_events = log.read_all_elided()?;
                let turns_so_far = all_events
                    .iter()
                    .filter(|e| matches!(e.event, SessionEvent::TurnStarted { .. }))
                    .count() as u32;
                let has_compaction = all_events
                    .iter()
                    .rev()
                    .take_while(|e| !matches!(e.event, SessionEvent::TurnEnded { .. }))
                    .any(|e| matches!(e.event, SessionEvent::Compaction(_)));
                let start_source = if turns_so_far == 0 {
                    "startup"
                } else if has_compaction {
                    "compact"
                } else {
                    "resume"
                }
                .into();
                inbox.set_phase(Phase::Running);
                drop(inbox);
                // Announced once Running, so titles set in response queue
                // for the burst rather than racing it for the log.
                if !retry {
                    announce_prompts(&self.bus, session, &all_events, 1);
                }
                let prompts_so_far = human_prompts(all_events.iter());

                let token = CancellationToken::new();
                *live.cancel.lock().unwrap() = token.clone();
                let task = burst(
                    Arc::clone(&self.store),
                    Arc::clone(&live),
                    Arc::clone(&self.bus),
                    provider,
                    Arc::clone(&self.tools),
                    TurnConfig {
                        instructions: self.instructions.lock().unwrap().clone(),
                        ..self.config.clone()
                    },
                    log,
                    token,
                    turns_so_far,
                    start_source,
                    self.loop_hooks(),
                    prompts_so_far,
                );
                let handle = tokio::spawn(async move {
                    let _activity = activity;
                    task.await;
                });
                *live.handle.lock().unwrap() = Some(handle);
            }
        }
        Ok(disposition)
    }

    /// Resolve and reserve synchronously, before handing work to a scheduler.
    /// The lifecycle guard prevents unload between lookup and execution.
    pub fn prepare_command(
        &self,
        session: &SessionId,
        text: &str,
    ) -> Result<Option<PreparedCommand>, ServiceError> {
        let activity = self
            .lifecycle
            .clone()
            .try_read_owned()
            .map_err(|_| ServiceError::Busy)?;
        let Some((command, offset)) = self.commands.resolve(text) else {
            return Ok(None);
        };
        self.store.workspace(session)?;
        let live = self.live(session);
        let operation = live
            .operation
            .clone()
            .try_lock_owned()
            .map_err(|_| ServiceError::Busy)?;
        let mut active = live.command.lock().unwrap();
        if active.is_some() || (!command.allow_busy() && self.phase(session) != Phase::Idle) {
            return Err(ServiceError::Busy);
        }
        let cancel = CancellationToken::new();
        *active = Some(cancel.clone());
        drop(active);
        Ok(Some(PreparedCommand {
            reservation: Arc::new(CommandReservation {
                live: live.clone(),
                _operation: operation,
                _activity: activity,
            }),
            live,
            command,
            session: session.clone(),
            raw_input: text[offset..].to_owned(),
            cancel,
        }))
    }

    /// Admission happens when called, not when the returned future is polled.
    pub fn send_async(
        self: &Arc<Self>,
        session: SessionId,
        intent: UserIntent,
        content: Vec<ContentPart>,
    ) -> impl std::future::Future<Output = Result<Disposition, ServiceError>> + Send + 'static {
        let prepared = match content.as_slice() {
            [ContentPart::Text { text }] => self.prepare_command(&session, text),
            _ => Ok(None),
        };
        let service = Arc::clone(self);
        async move {
            let prepared = prepared?;
            tokio::task::spawn_blocking(move || match prepared {
                Some(command) => command.execute(&service),
                None => service.send_blocking(&session, intent, content),
            })
            .await
            .map_err(|e| ServiceError::InvalidConfig(format!("submission failed: {e}")))?
        }
    }

    pub fn command_running(&self, session: &SessionId) -> bool {
        self.live(session).command.lock().unwrap().is_some()
    }

    pub fn cancel(&self, session: &SessionId) {
        if let Some(token) = self.live(session).command.lock().unwrap().as_ref() {
            token.cancel();
        }
        self.live(session).cancel.lock().unwrap().cancel();
    }

    /// Cancel and hand back what the user typed that the running turn has
    /// not committed (queued followups, pending steers), so an interactive
    /// client can return it to the prompt instead of leaving it parked.
    /// Withdrawn before the token fires: a step boundary cannot commit it.
    pub fn cancel_withdrawing(&self, session: &SessionId) -> Vec<crate::inbox::Pending> {
        let live = self.live(session);
        let withdrawn = {
            let mut inbox = live.inbox.lock().unwrap();
            if inbox.phase() == Phase::Running {
                inbox.withdraw_user()
            } else {
                Vec::new()
            }
        };
        self.cancel(session);
        withdrawn
    }

    /// Compact the session: fold everything before the kept tail into a
    /// model-written summary and commit a `compaction/summary` checkpoint
    /// that shadows the folded span (dsh checkpoint model — the log stays
    /// append-only, projections skip shadowed events).
    ///
    /// `keep_turns`: how many trailing turns stay verbatim (dsh's
    /// stability rule — recent context survives, old context folds).
    /// Idle-only: compacting mid-turn would race the burst's writer log.
    /// Fail-loud when there is nothing to fold.
    pub async fn compact(
        &self,
        session: &SessionId,
        keep_turns: usize,
    ) -> Result<CompactReport, ServiceError> {
        let _activity = self
            .lifecycle
            .clone()
            .try_read_owned()
            .map_err(|_| ServiceError::Busy)?;
        let live = self.live(session);
        let _operation = live
            .operation
            .clone()
            .try_lock_owned()
            .map_err(|_| ServiceError::Busy)?;
        if self.phase(session) != Phase::Idle {
            return Err(ServiceError::Busy);
        }
        let replayed = replay(&self.store, session)?;
        replayed.require_known()?;
        // Idle-only, so the burst token is free: installing a fresh one makes
        // `cancel(session)` (Ctrl-C) stop the summarizer request.
        let cancel = CancellationToken::new();
        *live.cancel.lock().unwrap() = cancel.clone();
        let policy = replayed
            .context
            .config
            .selection
            .as_ref()
            .and_then(|s| {
                self.config
                    .compaction
                    .get(&format!("{}/{}", s.route, s.model))
            })
            .or_else(|| self.config.compaction.get("default"));
        let provider = match policy {
            Some(policy) => self.compaction_provider(&replayed.context.config, policy)?,
            None => self.provider_for(&replayed.context.config)?,
        };
        let history = &replayed.history;

        // The cut: index of the TurnStarted opening the keep_turns-th
        // turn from the end. keep_turns == 0 folds everything.
        let starts: Vec<usize> = history
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.event, SessionEvent::TurnStarted { .. }))
            .map(|(i, _)| i)
            .collect();
        let mut cut = if keep_turns == 0 {
            history.len()
        } else if starts.len() <= keep_turns {
            0
        } else {
            starts[starts.len() - keep_turns]
        };
        // The user message that opens a turn is logged by send() BEFORE
        // the burst writes TurnStarted — keep it with its turn.
        while cut > 0 && matches!(history[cut - 1].event, SessionEvent::UserMessage(_)) {
            cut -= 1;
        }

        // Fold span: model-visible events before the cut that the current
        // projection actually cites (already-shadowed ones are inert;
        // earlier checkpoints DO fold — their summary is model-visible).
        let cited: std::collections::HashSet<&str> = replayed
            .context
            .sources
            .iter()
            .map(|s| s.as_str())
            .collect();
        // Direct sources only: what the model saw in the span (earlier
        // checkpoints and prunes are cited by their own id). Readers expand
        // what those folded in turn via `shadowed_by_checkpoints`.
        let replaces: Vec<String> = history[..cut]
            .iter()
            .filter(|e| cited.contains(e.id.as_str()))
            .map(|e| e.id.clone())
            .collect();
        if replaces.is_empty() {
            return Err(ServiceError::NothingToCompact);
        }

        // Summarize ONLY the folding region, projected exactly as the
        // model saw it (shadowing of prior checkpoints honored).
        let mut fold_ctx = crate::session::projection::model_context(&history[..cut]);
        fold_ctx.config = provider
            .summary_config()
            .cloned()
            .unwrap_or_else(|| replayed.context.config.clone());
        let estimated_tokens = crate::turn::compaction::measure(&fold_ctx, "", &[]);
        self.bus.emit::<FrameEv>(&Frame::CompactionStarted {
            session: session.clone(),
            events: replaces.len(),
            estimated_tokens,
        });
        let summary = summarize(provider.as_ref(), fold_ctx, policy, &cancel).await;
        self.bus.emit::<FrameEv>(&Frame::CompactionFinished {
            session: session.clone(),
            changed: summary.is_ok(),
        });
        let summary = summary?;

        let mut log = self.store.open(session)?;
        let checkpoint = log.append(&SessionEvent::Compaction(Compaction {
            replaces,
            summary: summary.clone(),
            model: provider.summary_model().to_string(),
        }))?;
        self.drain_queued_titles(&mut log, session);
        drop(log);
        // Report the full shadow (what earlier checkpoints folded included),
        // the same count the transcript card shows.
        let shadowed =
            rness_protocol::events::shadowed_by_checkpoints(&self.store.history(session)?)
                .into_iter()
                .find(|shadow| shadow.checkpoint == checkpoint.id)
                .map_or(0, |shadow| shadow.shadowed.len());

        self.bus.emit::<FrameEv>(&Frame::HistoryChanged {
            session: session.clone(),
        });
        Ok(CompactReport { shadowed, summary })
    }

    /// Compact a zero-based half-open model-message region, rejecting stale snapshots.
    pub async fn compact_region(
        &self,
        session: &SessionId,
        start: usize,
        end: usize,
        expected_sources: Vec<rness_protocol::events::EventId>,
        policy: crate::turn::compaction::Policy,
    ) -> Result<bool, ServiceError> {
        self.compact_region_with_permit(
            session,
            start,
            end,
            expected_sources,
            policy,
            None,
            CancellationToken::new(),
        )
        .await
    }

    pub async fn compact_region_with_permit(
        &self,
        session: &SessionId,
        start: usize,
        end: usize,
        expected_sources: Vec<rness_protocol::events::EventId>,
        policy: crate::turn::compaction::Policy,
        permit: Option<CommandPermit>,
        cancel: CancellationToken,
    ) -> Result<bool, ServiceError> {
        policy.validate().map_err(ServiceError::InvalidConfig)?;
        let live = self.live(session);
        let reservation = match permit {
            Some(permit) => {
                let reservation = permit.0.upgrade().ok_or(ServiceError::Busy)?;
                if !Arc::ptr_eq(&reservation.live, &live) {
                    return Err(ServiceError::Busy);
                }
                Some(reservation)
            }
            None => None,
        };
        let _activity = if reservation.is_none() {
            Some(
                self.lifecycle
                    .clone()
                    .try_read_owned()
                    .map_err(|_| ServiceError::Busy)?,
            )
        } else {
            None
        };
        let _operation = if reservation.is_none() {
            Some(
                live.operation
                    .clone()
                    .try_lock_owned()
                    .map_err(|_| ServiceError::Busy)?,
            )
        } else {
            None
        };
        if cancel.is_cancelled() {
            return Err(ServiceError::InvalidConfig("command cancelled".into()));
        }
        if self.phase(session) != Phase::Idle {
            return Err(ServiceError::Busy);
        }
        let replayed = replay(&self.store, session)?;
        replayed.require_known()?;
        if replayed.context.sources != expected_sources {
            return Err(ServiceError::InvalidConfig(
                "stale compaction region".into(),
            ));
        }
        let provider = self.compaction_provider(&replayed.context.config, &policy)?;
        let mut log = self.store.open(session)?;
        crate::turn::compaction::recover(&mut log)?;
        let progress_session = session.clone();
        let progress_bus = Arc::clone(&self.bus);
        let on_compaction = move |progress: crate::turn::compaction::CompactionProgress| {
            progress_bus.emit::<FrameEv>(&progress.frame(progress_session.clone()));
        };
        let changed = crate::turn::compaction::reduce_region_with_progress(
            &self.store,
            &mut log,
            provider.as_ref(),
            "",
            &[],
            &policy,
            false,
            Some(start..end),
            &cancel,
            &on_compaction,
        )
        .await
        .map_err(|e| ServiceError::Summarizer(e.to_string()));
        self.drain_queued_titles(&mut log, session);
        drop(log);
        self.bus.emit::<FrameEv>(&Frame::CompactionFinished {
            session: session.clone(),
            changed: matches!(changed, Ok(true)),
        });
        let changed = changed?;
        if changed {
            self.bus.emit::<FrameEv>(&Frame::HistoryChanged {
                session: session.clone(),
            });
        }
        Ok(changed)
    }

    /// Deterministically prune oversized tool results (dsh
    /// tool-result-pruner): every model-visible tool result longer than
    /// `threshold` chars — except those in the last `keep_turns` turns —
    /// is replaced by head + marker + tail via a `compaction/prune`
    /// event. No model call, instant, append-only (the original stays in
    /// the log, shadowed). Idle-only. Returns how many results were
    /// pruned (0 is fine — pruning is opportunistic, unlike compact).
    pub fn prune_tool_results(
        &self,
        session: &SessionId,
        opts: PruneOptions,
    ) -> Result<usize, ServiceError> {
        let _activity = self
            .lifecycle
            .clone()
            .try_read_owned()
            .map_err(|_| ServiceError::Busy)?;
        let live = self.live(session);
        let _operation = live
            .operation
            .clone()
            .try_lock_owned()
            .map_err(|_| ServiceError::Busy)?;
        if self.phase(session) != Phase::Idle {
            return Err(ServiceError::Busy);
        }
        let replayed = replay(&self.store, session)?;
        replayed.require_known()?;
        let history = &replayed.history;

        // Protected tail: events at/after the TurnStarted of the
        // keep_turns-th turn from the end (same cut rule as compact).
        let starts: Vec<usize> = history
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.event, SessionEvent::TurnStarted { .. }))
            .map(|(i, _)| i)
            .collect();
        let cut = if opts.keep_turns == 0 {
            history.len()
        } else if starts.len() <= opts.keep_turns {
            0
        } else {
            starts[starts.len() - opts.keep_turns]
        };

        // Candidates: cited tool results before the cut over threshold.
        // `cited` skips results already shadowed by a checkpoint; the
        // projection replays PRUNED results under the prune event's id,
        // so re-pruning an already-pruned result never triggers (its
        // replayed output is already short).
        let cited: std::collections::HashSet<&str> = replayed
            .context
            .sources
            .iter()
            .map(|s| s.as_str())
            .collect();
        let mut pruned = 0usize;
        let mut log: Option<crate::session::log::SessionLog> = None;
        for env in &history[..cut] {
            let SessionEvent::ToolResult(r) = &env.event else {
                continue;
            };
            if !cited.contains(env.id.as_str()) {
                continue;
            }
            // Do not reorder mixed text/image output using the text-only pruner.
            if r.content.iter().any(|p| {
                matches!(
                    p,
                    rness_protocol::events::ToolResultContentPart::Image { .. }
                )
            }) {
                continue;
            }
            let chars = r.output.chars().count();
            if chars <= opts.threshold_chars {
                continue;
            }
            let head: String = r.output.chars().take(opts.head_chars).collect();
            let tail_start = chars.saturating_sub(opts.tail_chars).max(opts.head_chars);
            let tail: String = r.output.chars().skip(tail_start).collect();
            let removed = tail_start - opts.head_chars.min(tail_start);
            let mut result = r.clone();
            result.output = format!(
                "{head}\n\n[... tool result middle pruned: {removed} chars removed ...]\n\n{tail}"
            );
            result.content.clear();
            let log = match &mut log {
                Some(l) => l,
                None => log.insert(self.store.open(session)?),
            };
            log.append(&SessionEvent::Prune(Prune {
                replaces: env.id.clone(),
                result,
            }))?;
            pruned += 1;
        }
        if let Some(log) = log.as_mut() {
            self.drain_queued_titles(log, session);
        }
        drop(log);

        if pruned > 0 {
            self.bus.emit::<FrameEv>(&Frame::HistoryChanged {
                session: session.clone(),
            });
        }
        Ok(pruned)
    }

    /// Wait for the current burst to finish (test/CLI convenience; event
    /// consumers subscribe to `session/idle` instead).
    pub async fn join(&self, session: &SessionId) {
        let handle = self.live(session).handle.lock().unwrap().take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    /// The session's effective request controls (latest `request/config`
    /// event; default when none was ever set).
    pub fn config(&self, session: &SessionId) -> Result<CallConfig, ServiceError> {
        Ok(self
            .store
            .history(session)?
            .iter()
            .rev()
            .find_map(|entry| match &entry.event {
                SessionEvent::RequestConfig(config) => Some(config.clone()),
                _ => None,
            })
            .unwrap_or_default())
    }

    pub fn model_capabilities(
        &self,
        selection: &rness_protocol::events::ModelSelection,
    ) -> Option<&crate::config::ModelCapabilities> {
        self.models.capabilities(selection)
    }

    pub fn model_names(&self) -> Vec<String> {
        self.models.model_names()
    }

    pub fn profile_names(&self) -> Vec<String> {
        self.models.profile_names()
    }

    pub fn profile_config(
        &self,
        name: &str,
        provider: Option<&str>,
    ) -> Result<CallConfig, ServiceError> {
        self.models
            .resolve_profile_for(name, provider)
            .map_err(ServiceError::InvalidConfig)
    }

    fn effective_sandbox(&self, config: &CallConfig) -> crate::sandbox::SandboxMode {
        // Absence in durable config is the compatibility policy, not the
        // current startup default (which applies only to creation/role choice).
        config
            .sandbox
            .unwrap_or(crate::sandbox::SandboxMode::DangerFullAccess)
    }

    fn validate_sandbox_update(
        &self,
        previous: &CallConfig,
        next: &CallConfig,
    ) -> Result<(), ServiceError> {
        if self.effective_sandbox(next) > self.effective_sandbox(previous) {
            return Err(ServiceError::InvalidConfig(
                "session sandbox cannot be broadened after creation".into(),
            ));
        }
        Ok(())
    }

    /// Commit new request controls (dsh request/header model): a durable
    /// `request/config` event applied to every later model request.
    /// No-op when equal to the effective config — only real changes are
    /// logged (dsh: no silent per-call drift, no redundant snapshots).
    pub fn set_config(&self, session: &SessionId, config: CallConfig) -> Result<(), ServiceError> {
        self.set_config_with_permit(session, config, None)
    }

    pub fn set_config_with_permit(
        &self,
        session: &SessionId,
        config: CallConfig,
        permit: Option<CommandPermit>,
    ) -> Result<(), ServiceError> {
        let live = self.live(session);
        let reservation = match permit {
            Some(permit) => {
                let reservation = permit.0.upgrade().ok_or(ServiceError::Busy)?;
                if !Arc::ptr_eq(&reservation.live, &live) {
                    return Err(ServiceError::Busy);
                }
                Some(reservation)
            }
            None => None,
        };
        let _activity = if reservation.is_none() {
            Some(
                self.lifecycle
                    .clone()
                    .try_read_owned()
                    .map_err(|_| ServiceError::Busy)?,
            )
        } else {
            None
        };
        let _operation = if reservation.is_none() {
            Some(
                live.operation
                    .clone()
                    .try_lock_owned()
                    .map_err(|_| ServiceError::Busy)?,
            )
        } else {
            None
        };
        let inbox = live.inbox.lock().unwrap();
        if inbox.phase() != Phase::Idle {
            return Err(ServiceError::Busy);
        }
        let mut config = config;
        let previous = self.config(session)?;
        // Request options are replaced, but omitting sandbox is not permission
        // to erase durable policy (including when changing model profiles).
        if config.sandbox.is_none() {
            config.sandbox = previous.sandbox;
        }
        if let Some(ceiling) = previous.tool_ceiling.clone() {
            config.tool_ceiling = Some(match config.tool_ceiling {
                Some(requested) => ceiling
                    .into_iter()
                    .filter(|name| requested.contains(name))
                    .collect(),
                None => ceiling,
            });
        }
        Self::validate_config(&config)?;
        self.validate_sandbox_update(&previous, &config)?;
        self.require_workspace_for_sandbox(
            &self.store.workspace(session)?,
            self.effective_sandbox(&config),
        )?;
        self.models
            .validate(&config)
            .map_err(ServiceError::InvalidConfig)?;
        self.provider_for(&config)?;
        if self.config(session)? == config {
            return Ok(());
        }
        let mut log = self.store.open(session)?;
        log.append(&SessionEvent::RequestConfig(config))?;
        drop(log);
        drop(inbox);
        self.bus.emit::<FrameEv>(&Frame::HistoryChanged {
            session: session.clone(),
        });
        Ok(())
    }
}

/// Options for [`SessionService::prune_tool_results`]. No defaults —
/// callers state their budget (dsh reference: threshold 8192, head 4096,
/// tail 1024, keep 2).
#[derive(Debug, Clone, Copy)]
pub struct PruneOptions {
    /// Results longer than this many chars get pruned.
    pub threshold_chars: usize,
    /// Chars kept from the start of the output.
    pub head_chars: usize,
    /// Chars kept from the end.
    pub tail_chars: usize,
    /// Trailing turns never pruned (same stability rule as compact).
    pub keep_turns: usize,
}

/// Outcome of [`SessionService::compact`].
#[derive(Debug, Clone)]
pub struct CompactReport {
    /// How many events the checkpoint shadows.
    pub shadowed: usize,
    pub summary: String,
}

/// Prompt used for the summarization request (dsh compaction-basic's
/// summarizer, condensed).
const SUMMARIZE_SYSTEM: &str = "You are a conversation compactor. Summarize the \
conversation so far into a dense briefing a coding agent can resume from: \
the user's goals and constraints, decisions made, work completed (files \
touched, commands run, results), current state, and what remains. Keep \
exact identifiers (paths, names, ids) verbatim. Output only the summary.";

/// One extra model request that produces the checkpoint text: the folding
/// region is replayed as-is, plus a final user instruction to summarize.
async fn summarize(
    provider: &dyn Provider,
    mut ctx: crate::session::projection::ModelContext,
    policy: Option<&crate::turn::compaction::Policy>,
    cancel: &CancellationToken,
) -> Result<String, ServiceError> {
    ctx.turns.push(crate::session::projection::ModelTurn::User {
        content: vec![ContentPart::Text {
            text: policy
                .map_or(
                    "Summarize the conversation above now, per the system instructions.",
                    |p| p.prompt.as_str(),
                )
                .to_string(),
        }],
    });
    let request = crate::turn::provider::StepRequest {
        context: &ctx,
        system: policy.map_or(SUMMARIZE_SYSTEM, |p| p.system_prompt.as_str()),
        tools: &[],
        on_delta: None,
    };
    match provider.summarize_step(request, cancel).await {
        crate::turn::provider::StepOutcome::Committed(msg) => {
            let text: String = msg
                .content
                .iter()
                .filter_map(|p| match p {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.trim().is_empty() {
                return Err(ServiceError::Summarizer("empty summary".into()));
            }
            Ok(text)
        }
        crate::turn::provider::StepOutcome::Cancelled { .. } => {
            Err(ServiceError::Summarizer("cancelled".into()))
        }
        crate::turn::provider::StepOutcome::Failed { error, .. } => {
            Err(ServiceError::Summarizer(error.message))
        }
    }
}

/// One burst: the initial turn plus any followups queued while running.
/// Owns the writer log for its whole lifetime.
#[allow(clippy::too_many_arguments)]
async fn burst(
    store: Arc<SessionStore>,
    live: Arc<Live>,
    bus: Arc<EventBus>,
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    config: TurnConfig,
    log: crate::session::log::SessionLog,
    token: CancellationToken,
    turns_so_far: u32,
    start_source: String,
    loop_hooks: Option<Arc<dyn crate::turn::hooks::LoopHooks>>,
    prompts_so_far: usize,
) {
    let session = log.session().clone();
    let mut log = Some(log);
    let mut turn_no = turns_so_far;
    // Human-prompt ordinal for `PromptCommittedEv` across this burst.
    let prompt_count = Arc::new(std::sync::atomic::AtomicUsize::new(prompts_so_far));
    let announce = {
        let bus = Arc::clone(&bus);
        let session = session.clone();
        let count = Arc::clone(&prompt_count);
        move |pending: &crate::inbox::Pending| {
            let message = SessionEvent::UserMessage(UserMessage {
                intent: pending.intent,
                content: pending.content.clone(),
                source: pending.source.clone(),
            });
            if let Some(text) = crate::titles::human_text(&message) {
                let index = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                bus.emit::<PromptCommittedEv>(&PromptNotice {
                    session: session.clone(),
                    text,
                    index,
                });
            }
        }
    };

    // Fire session_start once per burst (i.e. when the session transitions
    // from idle to running).
    {
        let delegation = store.delegation(&session).ok().flatten();
        let workspace = store.workspace(&session).ok().flatten();
        bus.emit::<SessionStartEv>(&SessionStartNotice {
            session: session.clone(),
            workspace,
            delegation,
            source: start_source,
        });
    }

    // Collect durable hook audit events; drained into the log at step
    // boundaries so the single-writer invariant is preserved.
    let (audit_tx, audit_rx) = std::sync::mpsc::channel::<rness_protocol::events::SessionEvent>();
    let audit_session = session.clone();
    let _audit_sub = bus.on::<HookAuditEv>(move |notice| {
        if notice.session != audit_session.to_string() {
            return; // Ignore events from other sessions.
        }
        let event = match &notice.event {
            HookAuditEvent::Invoked(h) => {
                rness_protocol::events::SessionEvent::HookInvoked(h.clone())
            }
            HookAuditEvent::Result(h) => {
                rness_protocol::events::SessionEvent::HookResult(h.clone())
            }
        };
        let _ = audit_tx.send(event);
    });

    loop {
        // Flush any hook audit events collected since the last drain.
        if let Some(log_ref) = log.as_mut() {
            while let Ok(event) = audit_rx.try_recv() {
                if let Err(e) = log_ref.append(&event) {
                    tracing::warn!(session = %session, "hook audit append failed: {e}");
                }
            }
        }

        turn_no += 1;
        bus.emit::<TurnStartedEv>(&TurnNotice {
            session: session.clone(),
            turn: turn_no,
        });

        // Human steers are announced once durable: run_turn appends them
        // before emitting that step's StepStarted frame.
        let taken: Arc<Mutex<Vec<crate::inbox::Pending>>> = Arc::default();
        let steer_live = Arc::clone(&live);
        let steer_taken = Arc::clone(&taken);
        let mut steers = move || {
            let drained = steer_live.inbox.lock().unwrap().drain_steers();
            steer_taken.lock().unwrap().extend(drained.iter().cloned());
            drained
        };
        let flush = {
            let taken = Arc::clone(&taken);
            let announce = announce.clone();
            move || {
                for pending in std::mem::take(&mut *taken.lock().unwrap()) {
                    announce(&pending);
                }
            }
        };
        let frame_bus = Arc::clone(&bus);
        let frame_flush = flush;
        let frames = move |frame: rness_protocol::frames::Frame| {
            if matches!(frame, rness_protocol::frames::Frame::StepStarted { .. }) {
                frame_flush();
            }
            frame_bus.emit::<FrameEv>(&frame);
        };
        let result = run_turn(
            &store,
            log.as_mut().expect("burst owns the log"),
            provider.as_ref(),
            &tools,
            &config,
            &token,
            &mut steers,
            turn_no,
            &frames,
            loop_hooks.as_deref(),
        )
        .await;
        // Steers taken for a step that never started (pre_step reject, an
        // error after the append) may already be durable: announce exactly
        // those, keeping the prompt ordinal in step with the log.
        let taken_now = std::mem::take(&mut *taken.lock().unwrap());
        if !taken_now.is_empty() {
            let durable = store
                .read_session(&session)
                .map(|events| human_prompts(events.iter().map(|e| &**e)))
                .unwrap_or(0);
            let mut missing =
                durable.saturating_sub(prompt_count.load(std::sync::atomic::Ordering::SeqCst));
            for pending in taken_now {
                let message = SessionEvent::UserMessage(UserMessage {
                    intent: pending.intent,
                    content: pending.content.clone(),
                    source: pending.source.clone(),
                });
                if crate::titles::human_text(&message).is_some() {
                    if missing == 0 {
                        break;
                    }
                    missing -= 1;
                }
                announce(&pending);
            }
        }

        let outcome = match result {
            Ok(o) => o,
            Err(e) => {
                tracing::error!(session = %session, turn = turn_no, error = %e, "turn failed");
                TurnOutcome::Failed
            }
        };
        bus.emit::<TurnEndedEv>(&TurnEndNotice {
            session: session.clone(),
            turn: turn_no,
            outcome,
        });

        // Persist titles queued during the turn (under the inbox lock, see
        // drain_titles). The phase stays Running, so offers keep queueing.
        if let Some(log_ref) = log.as_mut() {
            let _inbox = live.inbox.lock().unwrap();
            drain_titles(log_ref, &live);
        }

        // Continuation decision under the inbox lock: a followup queued
        // at this exact moment is either popped here or submitted after
        // the phase flips to Idle (and starts its own burst).
        let mut inbox = live.inbox.lock().unwrap();
        let next = if outcome == TurnOutcome::Completed && !token.is_cancelled() {
            inbox.pop_followup()
        } else {
            None
        };
        match next {
            Some(pending) => {
                drop(inbox);
                let pending = crate::inbox::Pending {
                    intent: UserIntent::Followup,
                    ..pending
                };
                // Same pre-prompt baseline check as `send` from idle: the
                // previous turn may have compacted it away or the files changed.
                if let Some(instructions) = &config.instructions {
                    if let Err(e) = crate::instructions::ensure(
                        &store,
                        log.as_mut().expect("burst owns the log"),
                        instructions,
                    ) {
                        tracing::warn!(session = %session, error = %e, "instructions baseline check failed");
                    }
                }
                let append =
                    log.as_mut()
                        .expect("burst owns the log")
                        .append(&SessionEvent::UserMessage(UserMessage {
                            intent: UserIntent::Followup,
                            content: pending.content.clone(),
                            source: pending.source.clone(),
                        }));
                if append.is_ok() {
                    announce(&pending);
                }
                if let Err(e) = append {
                    tracing::error!(session = %session, error = %e, "followup commit failed");
                    let mut inbox = live.inbox.lock().unwrap();
                    if let Some(log_ref) = log.as_mut() {
                        drain_titles(log_ref, &live);
                    }
                    drop(log.take()); // release the writer lock first
                    inbox.set_phase(Phase::Idle);
                    drop(inbox);
                    bus.emit::<FrameEv>(&rness_protocol::frames::Frame::TurnIdle {
                        session: session.clone(),
                    });
                    bus.emit::<SessionIdleEv>(&session);
                    return;
                }
            }
            None => {
                // Late steers: accepted during the final step, after the
                // last boundary drain — without this they'd park in
                // memory invisibly. The turn is over, so idle semantics
                // apply now: injects append silently; a steer degrades
                // to a followup and gets its own turn.
                let leftovers = if outcome == TurnOutcome::Completed && !token.is_cancelled() {
                    inbox.drain_steers()
                } else {
                    // Cancelled/failed: queued input stays parked, same
                    // contract as followups.
                    Vec::new()
                };
                if !leftovers.is_empty() {
                    drop(inbox);
                    let mut start_turn = false;
                    let mut append_failed = false;
                    for pending in leftovers {
                        let intent = match pending.intent {
                            UserIntent::Steer => {
                                start_turn = true;
                                UserIntent::Followup
                            }
                            other => other,
                        };
                        let pending = crate::inbox::Pending { intent, ..pending };
                        let append = log.as_mut().expect("burst owns the log").append(
                            &SessionEvent::UserMessage(UserMessage {
                                intent,
                                content: pending.content.clone(),
                                source: pending.source.clone(),
                            }),
                        );
                        if let Err(e) = append {
                            tracing::error!(session = %session, error = %e, "late steer commit failed");
                            append_failed = true;
                            break;
                        }
                        announce(&pending);
                    }
                    if start_turn && !append_failed {
                        continue; // the degraded followup runs as its own turn
                    }
                    // Final flush of hook audit events before going idle.
                    if let Some(log_ref) = log.as_mut() {
                        while let Ok(event) = audit_rx.try_recv() {
                            let _ = log_ref.append(&event);
                        }
                    }
                    let mut inbox = live.inbox.lock().unwrap();
                    if let Some(log_ref) = log.as_mut() {
                        drain_titles(log_ref, &live);
                    }
                    drop(log.take());
                    inbox.set_phase(Phase::Idle);
                    drop(inbox);
                    bus.emit::<FrameEv>(&rness_protocol::frames::Frame::TurnIdle {
                        session: session.clone(),
                    });
                    bus.emit::<SessionIdleEv>(&session);
                    return;
                }
                // Final flush of hook audit events before going idle.
                if let Some(log_ref) = log.as_mut() {
                    while let Ok(event) = audit_rx.try_recv() {
                        let _ = log_ref.append(&event);
                    }
                }
                if let Some(log_ref) = log.as_mut() {
                    drain_titles(log_ref, &live);
                }
                drop(log.take()); // release the writer lock before going idle
                inbox.set_phase(Phase::Idle);
                drop(inbox);
                bus.emit::<FrameEv>(&rness_protocol::frames::Frame::TurnIdle {
                    session: session.clone(),
                });
                bus.emit::<SessionIdleEv>(&session);
                return;
            }
        }
    }
}

// -- kernel plugin ---------------------------------------------------------

/// Mounts the session service on a kernel: provides `"sessions"`.
/// The first seam where the kernel (M0) and the engine (M1) meet.
pub struct SessionsPlugin {
    pub root: std::path::PathBuf,
    pub provider: Arc<dyn Provider>,
    /// Optional composition-root resolver; omitted preserves the direct
    /// provider constructor used by engine tests and embeddings.
    pub resolver: Option<Arc<ProviderResolver>>,
    /// Explicit config committed into every new root/spawn session.
    pub creation_seed: CallConfig,
    pub agents: std::collections::BTreeMap<String, crate::config::AgentDefinition>,
    pub sandbox: crate::sandbox::SandboxConfig,
    pub models: crate::config::ModelRegistry,
    pub tools: Arc<ToolRegistry>,
    pub config: TurnConfig,
}

impl Plugin for SessionsPlugin {
    fn name(&self) -> &str {
        "sessions"
    }

    fn apply(&self, ctx: &mut Context<'_>) -> Result<(), String> {
        let mut service = SessionService::new(
            SessionStore::new(self.root.clone()),
            Arc::clone(&self.provider),
            Arc::clone(&self.tools),
            self.config.clone(),
            Arc::clone(ctx.bus()),
        );
        if let Some(resolver) = &self.resolver {
            service =
                service.with_provider_resolver(self.creation_seed.clone(), Arc::clone(resolver));
        }
        let service = Arc::new(
            service
                .with_agents(self.agents.clone(), self.models.clone())
                .with_sandbox(self.sandbox.clone()),
        );
        ctx.provide("sessions", service).map_err(|e| e.to_string())
    }
}
