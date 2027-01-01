//! The app shell: model, actions, and the frame loop.
//!
//! Elm-ish: crossterm events + protocol frames mutate a [`Model`];
//! components render immediate-mode from it. A slow component can't
//! block input — rendering is budgeted per tick and frames coalesce.

use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{Event as TermEvent, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use rness_protocol::api::{ClientRequest, History};
use rness_protocol::events::{
    ChunkDelta, ContentPart, SessionEvent, SessionId, ToolCallId, UserIntent,
};
use rness_protocol::frames::Frame;
use tokio::sync::mpsc;

use crate::component::Ctx;
use crate::slots::Slots;
use crate::theme::Theme;

/// The engine seam. In-process today (CLI wraps SessionService), remote
/// later — the TUI only ever sees protocol types.
pub trait Backend: Send + Sync {
    fn admit_image(
        &self,
        _session: &SessionId,
        _data: &[u8],
        _media_type: &str,
    ) -> Result<rness_protocol::events::ImageRef, String> {
        Err("image uploads are not supported by this backend".into())
    }
    fn read_image(&self, _session: &SessionId, _id: &str) -> Result<Vec<u8>, String> {
        Err("image retrieval is not supported by this backend".into())
    }
    fn request(&self, request: ClientRequest);
    fn submit(&self, request: ClientRequest) -> Result<Option<String>, String> {
        self.request(request);
        Ok(None)
    }
    fn complete(&self, _session: &SessionId, _text: String) {}
    /// Cancel the running turn and return the user input it had not
    /// committed yet (queued followups, pending steers), oldest delivery
    /// first, for the prompt to offer again. Backends that cannot withdraw
    /// leave it parked in the engine.
    fn cancel(&self, session: &SessionId) -> Vec<Vec<ContentPart>> {
        self.request(ClientRequest::Cancel {
            session: session.clone(),
        });
        Vec::new()
    }
    fn command_running(&self, _session: &SessionId) -> bool {
        false
    }
    /// Work that quitting would stop (e.g. running terminal commands),
    /// one short description each. Non-empty makes the first quit ask.
    fn quit_blockers(&self) -> Vec<String> {
        Vec::new()
    }
    fn history(&self, session: &SessionId) -> History;
    /// None requests a full reload (unsupported cursor or backend).
    fn history_after(
        &self,
        _session: &SessionId,
        _after: &str,
    ) -> Option<Vec<std::sync::Arc<rness_protocol::events::Envelope>>> {
        None
    }
    fn prepare_input(
        &self,
        _session: &SessionId,
        text: &str,
    ) -> Result<Option<Vec<ContentPart>>, String> {
        Ok(Some(vec![ContentPart::Text { text: text.into() }]))
    }
}

/// One rendered conversation entry, derived from durable events.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    User {
        content: Vec<ContentPart>,
        /// Provenance of engine-injected messages (hooks, instructions,
        /// jobs, external prompts). `None` for a prompt the user typed.
        source: Option<rness_protocol::events::MessageSource>,
    },
    Assistant {
        model: String,
        content: Vec<ContentPart>,
    },
    ToolResult {
        call: ToolCallId,
        name: String,
        output: String,
        is_error: bool,
    },
    Compaction {
        summary: String,
        shadowed: usize,
    },
    Notice(String),
}

/// The in-flight step being streamed (ephemeral; replaced by durable
/// entries on StepCommitted).
#[derive(Debug, Clone, Default)]
pub struct LiveStep {
    pub text: String,
    pub thinking: String,
    /// Tool calls streaming in: (call id, accumulated args).
    pub tool_args: Vec<(ToolCallId, String)>,
    /// Tools currently executing: (call id, name).
    pub running_tools: Vec<(ToolCallId, String)>,
}

/// Input the engine accepted while a turn was running and has not committed
/// yet (a queued followup or a steer). Shown below the conversation until
/// the matching durable `user/message` arrives, so it is never drawn at a
/// position it will not occupy.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingInput {
    pub intent: UserIntent,
    pub content: Vec<ContentPart>,
    /// Last projected event id at submission (ids sort by time): the commit
    /// of this input comes after it, an identical earlier message does not.
    after: Option<String>,
}

impl PendingInput {
    fn matches(&self, id: &str, content: &[ContentPart]) -> bool {
        // Input resolution (skills) may append parts; what was typed stays
        // a prefix of the committed content.
        content.starts_with(&self.content) && self.after.as_deref().is_none_or(|after| id > after)
    }
}

pub struct CompactionStatus {
    pub events: usize,
    pub estimated_tokens: u64,
}

/// Everything components render from.
pub struct Model {
    pub session: SessionId,
    pub entries: Vec<Entry>,
    pub entry_ids: Vec<String>,
    pub history_revision: u64,
    pub history_epoch: u64,
    projected_session: Option<SessionId>,
    projected_events: usize,
    projected_tail: Option<String>,
    projected_entries: usize,
    projected_names: std::collections::HashMap<ToolCallId, String>,
    projected_failed_attempts: usize,
    #[cfg(test)]
    projection_visits: usize,
    pub assistant_ids: std::collections::HashMap<usize, usize>,
    pub tool_durations: std::collections::HashMap<ToolCallId, u64>,
    pub error_entries: std::collections::HashSet<usize>,
    pub cancelled_tools: std::collections::HashSet<ToolCallId>,
    durable_assistant_ids: std::collections::HashMap<String, usize>,
    pub next_assistant_id: usize,
    pub live_assistant_id: Option<usize>,

    pub live: Option<LiveStep>,
    /// Accepted while busy, not yet durable (see [`PendingInput`]).
    pub pending: Vec<PendingInput>,
    pub compaction: Option<CompactionStatus>,
    pub busy: bool,
    pub model_name: String,
    pub profile_name: Option<String>,
    pub agent_name: Option<String>,
    /// Scrollback offset from the bottom (0 = pinned to latest), in rows.
    /// `usize`: long sessions exceed 65 535 rows.
    pub scroll_from_bottom: usize,
    /// Largest useful `scroll_from_bottom` (total rows − viewport height),
    /// written by the chat module on each render; `usize::MAX` until the
    /// first render. `scroll_up` clamps to it so presses past the top do
    /// not pile up as dead offset.
    pub scroll_extent: std::cell::Cell<usize>,
    /// A sensitive tool call paused for a decision. The approval overlay
    /// selects itself into `overlay` while this is Some (chain pattern —
    /// no shell-driven mount/unmount).
    pub pending_approval: Option<crate::modules::approval::PendingApproval>,
    pub should_quit: bool,
    /// Latest `session/title` of the displayed session.
    pub title: Option<String>,
}

impl Model {
    pub fn new(session: SessionId, model_name: String) -> Self {
        Self {
            session,
            entries: Vec::new(),
            entry_ids: Vec::new(),
            history_revision: 0,
            history_epoch: 0,
            projected_session: None,
            projected_events: 0,
            projected_tail: None,
            projected_entries: 0,
            projected_names: Default::default(),
            projected_failed_attempts: 0,
            #[cfg(test)]
            projection_visits: 0,
            assistant_ids: Default::default(),
            tool_durations: Default::default(),
            error_entries: Default::default(),
            cancelled_tools: Default::default(),
            durable_assistant_ids: Default::default(),
            next_assistant_id: 0,
            live_assistant_id: None,

            live: None,
            pending: Vec::new(),
            compaction: None,
            busy: false,
            model_name,
            profile_name: None,
            agent_name: None,
            scroll_from_bottom: 0,
            scroll_extent: std::cell::Cell::new(usize::MAX),
            pending_approval: None,
            should_quit: false,
            title: None,
        }
    }

    /// Scroll up `n` rows, saturating and clamped to the last rendered
    /// extent (an offset past it would show the same top frame). Never
    /// lowers the offset: the chat's scroll anchor moves the view by the
    /// offset delta, so a decrease would scroll down.
    pub fn scroll_up(&mut self, n: usize) {
        self.scroll_from_bottom = self
            .scroll_from_bottom
            .saturating_add(n)
            .min(self.scroll_extent.get().max(self.scroll_from_bottom));
    }

    /// Scroll down `n` rows (towards the latest), saturating at 0.
    pub fn scroll_down(&mut self, n: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(n);
    }

    /// Project an immutable, append-only session log. Session changes, shortened
    /// histories and compaction checkpoints require a full projection.
    pub fn load_history(&mut self, history: &History) {
        let append = self.projected_session.as_ref() == Some(&history.session)
            && self.projected_events > 0
            && history.envelopes.len() >= self.projected_events
            && history.envelopes[self.projected_events - 1].id.as_str()
                == self.projected_tail.as_deref().unwrap_or_default()
            && self.entries.len() >= self.projected_entries
            && !history.envelopes[self.projected_events..]
                .iter()
                .any(|env| matches!(env.event, SessionEvent::Compaction(_)));
        if append {
            self.append_history(&history.envelopes[self.projected_events..]);
            return;
        }
        self.history_epoch = self.history_epoch.wrapping_add(1);
        // The extent was measured on the previous projection (another
        // session, or rows before a compaction): unclamped until the chat
        // renders this one.
        self.scroll_extent.set(usize::MAX);
        self.cancelled_tools.clear();
        self.title = None;
        let old_entries = std::mem::take(&mut self.entries);
        let old_ids = std::mem::take(&mut self.entry_ids);
        let old_durations = std::mem::take(&mut self.tool_durations);
        let old_errors = std::mem::take(&mut self.error_entries);
        let old_assistant_ids = std::mem::take(&mut self.assistant_ids);
        self.assistant_ids.clear();
        self.tool_durations.clear();
        self.error_entries.clear();
        // Keep all durable messages visible in the TUI. Live compaction
        // checkpoints become cards at their recorded log position, so a newly
        // completed summary is visible beside the newest conversation.
        let shadows = rness_protocol::events::shadowed_by_checkpoints(&history.envelopes);
        let checkpoints: std::collections::HashMap<&str, (usize, String)> = shadows
            .iter()
            .map(|shadow| {
                (
                    shadow.checkpoint.as_str(),
                    (shadow.shadowed.len(), shadow.summary.clone()),
                )
            })
            .collect();
        // Tool names live on the assistant ToolUse parts; map call → name.
        let mut names: std::collections::HashMap<ToolCallId, String> = Default::default();
        let mut failed_attempts = 0;
        self.project_events(
            &history.envelopes,
            &checkpoints,
            &mut names,
            &mut failed_attempts,
        );
        self.projected_names = names;
        self.projected_failed_attempts = failed_attempts;
        if self.history_revision == 0
            || self.entries != old_entries
            || self.entry_ids != old_ids
            || self.tool_durations != old_durations
            || self.error_entries != old_errors
            || self.assistant_ids != old_assistant_ids
        {
            self.history_revision = self.history_revision.wrapping_add(1);
        }
        self.remember_projection(history);
    }

    fn append_history(&mut self, events: &[std::sync::Arc<rness_protocol::events::Envelope>]) {
        let removed_local = self.entries.len() != self.projected_entries;
        self.entries.truncate(self.projected_entries);
        let mut names = std::mem::take(&mut self.projected_names);
        let mut failed_attempts = self.projected_failed_attempts;
        self.project_events(
            events,
            &Default::default(),
            &mut names,
            &mut failed_attempts,
        );
        self.projected_names = names;
        self.projected_failed_attempts = failed_attempts;
        if removed_local || self.entries.len() != self.projected_entries {
            self.history_revision = self.history_revision.wrapping_add(1);
        }
        self.projected_events += events.len();
        self.projected_entries = self.entries.len();
        if let Some(last) = events.last() {
            self.projected_tail = Some(last.id.clone());
        }
    }

    /// Show input the engine queued while busy below the conversation until
    /// its `user/message` is projected.
    pub fn push_pending(&mut self, intent: UserIntent, content: Vec<ContentPart>) {
        self.pending.push(PendingInput {
            intent,
            content,
            after: self.projected_tail.clone(),
        });
    }

    fn remember_projection(&mut self, history: &History) {
        self.projected_session = Some(history.session.clone());
        self.projected_events = history.envelopes.len();
        self.projected_tail = history.envelopes.last().map(|env| env.id.clone());
        self.projected_entries = self.entries.len();
    }

    fn project_events(
        &mut self,
        events: &[std::sync::Arc<rness_protocol::events::Envelope>],
        checkpoints: &std::collections::HashMap<&str, (usize, String)>,
        names: &mut std::collections::HashMap<ToolCallId, String>,
        failed_attempts: &mut usize,
    ) {
        for env in events {
            #[cfg(test)]
            {
                self.projection_visits += 1;
            }
            if let Some((shadowed, summary)) = checkpoints.get(env.id.as_str()) {
                self.entry_ids.push(format!("compaction:{}", env.id));
                self.entries.push(Entry::Compaction {
                    summary: summary.clone(),
                    shadowed: *shadowed,
                });
            }
            let previous_len = self.entries.len();
            match &env.event {
                SessionEvent::RequestConfig(config) => {
                    if let Some(selection) = &config.selection {
                        self.model_name = format!("{}/{}", selection.route, selection.model);
                    }
                    self.profile_name = config.profile.clone();
                    self.agent_name = config.agent.as_ref().map(|agent| agent.name.clone());
                }
                SessionEvent::UserMessage(m) => {
                    // The commit of input shown as pending: drop the
                    // placeholder (late steers commit as followups, so
                    // match on content, never on an earlier message).
                    if m.source.is_none() && m.intent != UserIntent::Inject {
                        if let Some(i) = self
                            .pending
                            .iter()
                            .position(|p| p.matches(env.id.as_str(), &m.content))
                        {
                            self.pending.remove(i);
                        }
                    }
                    self.entries.push(Entry::User {
                        content: m.content.clone(),
                        source: m.source.clone(),
                    })
                }
                SessionEvent::TurnStarted { .. } => *failed_attempts = 0,
                SessionEvent::TurnEnded {
                    outcome: rness_protocol::events::TurnOutcome::Failed,
                    ..
                } => {
                    let detail = if *failed_attempts > 0 {
                        format!(
                            " after {failed_attempts} failed provider attempt(s); no automatic retries remain"
                        )
                    } else {
                        String::new()
                    };
                    self.error_entries.insert(self.entries.len());
                    self.entries.push(Entry::Notice(format!(
                        "Turn failed{detail}. Use /retry to continue from saved context."
                    )));
                }
                SessionEvent::AssistantMessage(m) => {
                    *failed_attempts = 0;
                    for part in &m.content {
                        if let ContentPart::ToolUse { call, name, .. } = part {
                            names.insert(call.clone(), name.clone());
                        }
                    }
                    let identity = *self
                        .durable_assistant_ids
                        .entry(env.id.clone())
                        .or_insert_with(|| {
                            let id = self.next_assistant_id;
                            self.next_assistant_id += 1;
                            id
                        });
                    self.assistant_ids.insert(self.entries.len(), identity);
                    self.entries.push(Entry::Assistant {
                        model: m.model.clone(),
                        content: m.content.clone(),
                    });
                }
                SessionEvent::AssistantAttempt(attempt) => {
                    if let rness_protocol::events::AttemptOutcome::Error {
                        message,
                        code,
                        retry_in_ms,
                        ..
                    } = &attempt.outcome
                    {
                        *failed_attempts += 1;
                        let recovery = retry_in_ms
                            .map(|ms| {
                                format!("; retry {} scheduled after {ms} ms", *failed_attempts + 1)
                            })
                            .unwrap_or_default();
                        self.error_entries.insert(self.entries.len());
                        self.entries.push(Entry::Notice(format!(
                            "Provider error ({}), attempt {} [{}]: {}{}",
                            attempt.model,
                            failed_attempts,
                            code.as_deref().unwrap_or("PROVIDER"),
                            message,
                            recovery
                        )));
                    }
                }
                SessionEvent::ToolResult(r) => {
                    // A durable result replaces its live card even while the turn
                    // stays busy (for example, during context compaction).
                    if let Some(live) = &mut self.live {
                        live.running_tools.retain(|(call, _)| call != &r.call);
                        live.tool_args.retain(|(call, _)| call != &r.call);
                    }
                    if r.presentation
                        .as_ref()
                        .and_then(|p| p.get("outcome"))
                        .and_then(|v| v.as_str())
                        == Some("approval_cancelled")
                    {
                        self.cancelled_tools.insert(r.call.clone());
                    }
                    self.tool_durations.insert(r.call.clone(), r.duration_ms);
                    self.entries.push(Entry::ToolResult {
                        call: r.call.clone(),
                        name: names.get(&r.call).cloned().unwrap_or_default(),
                        output: if r.content.is_empty() {
                            r.output.clone()
                        } else {
                            r.content
                                .iter()
                                .map(|part| match part {
                                    rness_protocol::events::ToolResultContentPart::Text {
                                        text,
                                    } => text.clone(),
                                    rness_protocol::events::ToolResultContentPart::Image {
                                        attachment,
                                    } => format!(
                                        "[Image · {} × {} · {} bytes]",
                                        attachment.width, attachment.height, attachment.bytes
                                    ),
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        },
                        is_error: r.is_error,
                    });
                }
                SessionEvent::Title(t) => self.title = Some(t.title.clone()),
                _ => {}
            }
            if self.entries.len() > previous_len {
                self.entry_ids.push(env.id.clone());
            }
        }
    }

    /// Apply one live frame.
    pub fn apply_frame(&mut self, frame: &Frame) -> FrameEffect {
        match frame {
            Frame::StepStarted { .. } => {
                self.live_assistant_id = Some(self.next_assistant_id);
                self.next_assistant_id += 1;
                self.busy = true;
                self.live = Some(LiveStep::default());
                FrameEffect::None
            }
            Frame::Delta { chunk, .. } => {
                let live = self.live.get_or_insert_with(LiveStep::default);
                match chunk {
                    ChunkDelta::Text { t } => live.text.push_str(t),
                    ChunkDelta::Thinking { t } => live.thinking.push_str(t),
                    ChunkDelta::ToolArgs { call, t } => {
                        match live.tool_args.iter_mut().find(|(c, _)| c == call) {
                            Some((_, args)) => args.push_str(t),
                            None => live.tool_args.push((call.clone(), t.clone())),
                        }
                    }
                }
                FrameEffect::None
            }
            Frame::ToolStarted { call, name, .. } => {
                let live = self.live.get_or_insert_with(LiveStep::default);
                live.running_tools.push((call.clone(), name.clone()));
                FrameEffect::None
            }
            Frame::ToolOutput { .. } => FrameEffect::None,
            Frame::StepCommitted { event, .. } => {
                // Durable now — reload from the log and drop the stream state.
                if let Some(id) = self.live_assistant_id.take() {
                    self.durable_assistant_ids.insert(event.clone(), id);
                }
                self.live = None;
                FrameEffect::Reconcile
            }
            Frame::TurnIdle { .. } => {
                self.live_assistant_id = None;
                self.busy = false;
                self.live = None;
                FrameEffect::Reconcile
            }
            Frame::CompactionStarted {
                events,
                estimated_tokens,
                ..
            } => {
                self.compaction = Some(CompactionStatus {
                    events: *events,
                    estimated_tokens: *estimated_tokens,
                });
                FrameEffect::None
            }
            Frame::CompactionFinished { .. } => {
                self.compaction = None;
                FrameEffect::None
            }
            // Compaction (or any out-of-turn durable change): reload.
            Frame::HistoryChanged { .. } => FrameEffect::Reconcile,
            // Context estimates are consumed by the Lua statusline, not the transcript.
            Frame::ContextUsage { .. } => FrameEffect::None,
            // Remote-approval announcements: the in-process TUI gets its
            // questions over the answerer channel, not from frames.
            Frame::ApprovalRequested { .. } | Frame::ApprovalResolved { .. } => FrameEffect::None,
            Frame::TitleChanged { title, .. } => {
                self.title = Some(title.clone());
                FrameEffect::None
            }
            // Routed by the App into the session's command results.
            Frame::Notice { .. } => FrameEffect::None,
        }
    }
}

/// What applying a frame asks of the shell.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameEffect {
    None,
    /// Re-fetch durable history (a commit happened).
    Reconcile,
}

#[derive(Debug)]
pub enum PluginOperation {
    CloseApp(String),
    InsertPrompt(String),
    QueuePrompt,
    SteerPrompt,
}

/// Component-emitted commands, applied by the shell after input handling.
#[derive(Debug)]
pub enum Action {
    PluginBatch {
        request: PluginActionRequest,
        operations: Vec<PluginOperation>,
    },
    PluginAppClose {
        input_epoch: u64,
        session: SessionId,
        epoch: u64,
        generation: u64,
        activation: u64,
        app: String,
    },
    PluginPromptInsert {
        input_epoch: u64,
        session: SessionId,
        epoch: u64,
        generation: u64,
        text: String,
    },
    Submit(String),
    Steer(String),
    SubmitImages(String, Vec<rness_protocol::events::ImageRef>),
    SteerImages(String, Vec<rness_protocol::events::ImageRef>),
    PreviewHistoryImage,
    PasteClipboard,
    Cancel,
    Quit,
    ScrollUp(usize),
    ScrollDown(usize),
    /// The pending approval was answered with this decision.
    ResolveApproval(rness_protocol::api::ApprovalDecision),
    /// Open extension point: named action + payload, broadcast to every
    /// mounted component. How Lua/plugin components talk to each other
    /// without extending this enum.
    Custom(String, serde_json::Value),
    Complete(String),
    CompletionResult(SessionId, String, Vec<String>),
    CommandCompletionResult(SessionId, String, Vec<(String, String)>),
    CommandResult(SessionId, String),
    Notice(String),
    /// Point the TUI at another session: model resets and rehydrates
    /// from that session's durable history.
    SwitchSession(SessionId),
}

#[derive(Debug)]
pub struct PluginActionRequest {
    pub input_epoch: u64,
    pub app: Option<(String, u64)>,
    pub generation: u64,
    pub name: String,
    pub session: SessionId,
    pub epoch: u64,
}

pub struct App {
    /// Optional host observer, updated atomically with actual UI session switches.
    pub displayed_session: Option<Arc<std::sync::RwLock<SessionId>>>,
    pub input_epoch: Arc<std::sync::atomic::AtomicU64>,
    pub model: Model,
    pub slots: Slots,
    pub theme: Theme,
    pub colorschemes: std::collections::BTreeMap<String, Theme>,
    /// External app toggles (checked before the focused component so
    /// ctrl+e etc. work while typing). None = no app host connected.
    pub apps: Option<crate::modules::ext_apps::AppsState>,
    /// Rebindable host bindings (chord → named action). Lua rewrites
    /// this via rness.keymaps; the shell only reads.
    pub plugin_generation: Arc<std::sync::atomic::AtomicU64>,
    pub plugin_keymap: Arc<std::sync::RwLock<crate::keymaps::ScopedKeymap>>,
    pub plugin_actions: Option<mpsc::UnboundedSender<PluginActionRequest>>,
    pub keymap: crate::keymaps::KeymapState,
    edit_prompt: Option<serde_json::Value>,
    command_results: std::collections::HashMap<SessionId, Vec<String>>,
    background_models: std::collections::HashMap<SessionId, Model>,
    backend: Arc<dyn Backend>,
    /// When a quit was held back to confirm running work.
    quit_armed: Option<std::time::Instant>,
    /// Set the terminal window title (OSC 0) from the session title.
    pub terminal_title: bool,
    /// Where stray stderr goes while the TUI owns the terminal (see
    /// [`crate::stderr_guard`]). None = stderr stays on the terminal.
    pub stderr_sink: Option<std::fs::File>,
}

/// How long a second quit confirms the first.
const QUIT_CONFIRM: std::time::Duration = std::time::Duration::from_secs(5);

impl App {
    pub fn new(model: Model, slots: Slots, backend: Arc<dyn Backend>) -> Self {
        Self {
            displayed_session: None,
            model,
            slots,
            theme: Theme::default(),
            colorschemes: [("default".into(), Theme::default())].into(),
            apps: None,
            input_epoch: Default::default(),
            plugin_generation: Default::default(),
            plugin_keymap: Default::default(),
            plugin_actions: None,
            keymap: crate::keymaps::KeymapState::stock(),
            edit_prompt: None,
            command_results: Default::default(),
            background_models: Default::default(),
            backend,
            quit_armed: None,
            terminal_title: false,
            stderr_sink: None,
        }
    }

    /// Show an accepted submission. Idle: the engine committed it already, so
    /// it joins the conversation. Busy: the engine queued it (followup) or
    /// holds it for the next step (steer); it stays pending below the
    /// conversation until its `user/message` is projected at its real place.
    fn show_submitted(&mut self, intent: UserIntent, content: Vec<ContentPart>) {
        if self.model.busy || self.model.live.is_some() {
            self.model.push_pending(intent, content);
        } else {
            self.model.entries.push(Entry::User {
                content,
                source: None,
            });
        }
    }

    /// Return input withdrawn by a cancel to the prompt (ahead of any draft
    /// typed since, in delivery order) and drop its pending placeholders.
    fn restore_withdrawn(&mut self, withdrawn: Vec<Vec<ContentPart>>) {
        if withdrawn.is_empty() {
            return;
        }
        let mut texts = Vec::new();
        let mut images = Vec::new();
        for content in &withdrawn {
            if let Some(i) = self
                .model
                .pending
                .iter()
                .position(|p| &p.content == content)
            {
                self.model.pending.remove(i);
            }
            let text = content
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !text.trim().is_empty() {
                texts.push(text);
            }
            images.extend(content.iter().filter_map(|part| match part {
                ContentPart::Image { attachment } => Some(attachment.clone()),
                _ => None,
            }));
        }
        self.apply(Action::Custom(
            "input:restore".into(),
            serde_json::json!({"text": texts.join("\n\n"), "images": images}),
        ));
        for image in images {
            let thumbnail = self
                .backend
                .read_image(&self.model.session, &image.id)
                .and_then(|bytes| image::load_from_memory(&bytes).map_err(|e| e.to_string()))
                .map(|img| {
                    img.thumbnail(160.min(img.width()), 80.min(img.height()))
                        .to_rgba8()
                });
            if let Ok(thumb) = thumbnail {
                self.apply(Action::Custom(
                    "input:image-thumbnail".into(),
                    serde_json::json!({"id":image.id,"width":thumb.width(),"height":thumb.height(),"pixels":thumb.into_raw()}),
                ));
            }
        }
    }

    /// Load durable history into the model.
    pub fn reconcile(&mut self) {
        let delta = self
            .model
            .projected_tail
            .as_deref()
            .filter(|_| {
                self.model.projected_session.as_ref() == Some(&self.model.session)
                    && self.model.entries.len() >= self.model.projected_entries
            })
            .and_then(|after| self.backend.history_after(&self.model.session, after))
            .filter(|events| {
                !events
                    .iter()
                    .any(|env| matches!(env.event, SessionEvent::Compaction(_)))
            });
        if let Some(events) = delta {
            self.model.append_history(&events);
        } else {
            let history = self.backend.history(&self.model.session);
            self.model.load_history(&history);
        }
        if let Some(results) = self.command_results.get(&self.model.session) {
            self.model
                .entries
                .extend(results.iter().cloned().map(Entry::Notice));
        }
    }

    pub fn apply_frame(&mut self, frame: &Frame) {
        let session = match frame {
            Frame::StepStarted { session, .. }
            | Frame::ContextUsage { session, .. }
            | Frame::Delta { session, .. }
            | Frame::ToolStarted { session, .. }
            | Frame::ToolOutput { session, .. }
            | Frame::StepCommitted { session, .. }
            | Frame::TurnIdle { session }
            | Frame::CompactionStarted { session, .. }
            | Frame::CompactionFinished { session, .. }
            | Frame::HistoryChanged { session }
            | Frame::ApprovalRequested { session, .. }
            | Frame::ApprovalResolved { session, .. }
            | Frame::TitleChanged { session, .. }
            | Frame::Notice { session, .. } => session,
        };
        if let Frame::Notice { session, text } = frame {
            self.apply(Action::CommandResult(session.clone(), text.clone()));
            return;
        }
        if matches!(frame, Frame::StepStarted { .. }) {
            self.command_results.remove(session);
            if session == &self.model.session {
                self.reconcile();
            }
        }
        if session != &self.model.session {
            if !self.background_models.contains_key(session)
                && !matches!(
                    frame,
                    Frame::StepStarted { .. } | Frame::Delta { .. } | Frame::ToolStarted { .. }
                )
            {
                return;
            }
            let model = self
                .background_models
                .entry(session.clone())
                .or_insert_with(|| Model::new(session.clone(), self.model.model_name.clone()));
            model.apply_frame(frame);
            if matches!(frame, Frame::TurnIdle { .. }) {
                self.background_models.remove(session);
            }
            return;
        }
        if matches!(
            frame,
            Frame::ApprovalRequested { .. } | Frame::ApprovalResolved { .. }
        ) {
            self.input_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if self.model.apply_frame(frame) == FrameEffect::Reconcile {
            self.reconcile();
        }
    }

    /// Route a terminal event; apply resulting actions.
    pub fn on_term_event(&mut self, event: TermEvent) {
        self.input_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match event {
            TermEvent::Paste(text) => {
                let ctx = Ctx {
                    model: &self.model,
                    theme: &self.theme,
                };
                let actions = self
                    .slots
                    .focused_mut(&ctx)
                    .map(|c| c.on_paste(&ctx, &text).actions)
                    .unwrap_or_default();
                for action in actions {
                    self.apply(action);
                }
            }
            TermEvent::Key(key) => {
                let actions = self.route_key(key);
                for action in actions {
                    self.apply(action);
                }
            }
            // Wheel scroll goes to the transcript regardless of focus —
            // the editor never owns vertical scrolling.
            TermEvent::Mouse(m) => {
                let direction = match m.kind {
                    crossterm::event::MouseEventKind::ScrollUp => Some(true),
                    crossterm::event::MouseEventKind::ScrollDown => Some(false),
                    _ => None,
                };
                if let Some(up) = direction {
                    let ctx = Ctx {
                        model: &self.model,
                        theme: &self.theme,
                    };
                    if self.slots.overlay_active(&ctx) {
                        // A read-only monitor owns scrolling while open. Never
                        // move the hidden principal transcript under an overlay.
                        if let Some(component) = self.slots.focused_mut(&ctx) {
                            component.on_action(
                                &ctx,
                                "viewport:wheel",
                                &serde_json::json!({"up":up}),
                            );
                        }
                    } else {
                        self.apply(if up {
                            Action::ScrollUp(3)
                        } else {
                            Action::ScrollDown(3)
                        });
                    }
                }
            }
            _ => {}
        }
    }

    fn route_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let ctx = Ctx {
            model: &self.model,
            theme: &self.theme,
        };
        let prompt_focused = self.slots.prompt_focused(&ctx);
        if let Some(component) = self.slots.focused_mut(&ctx) {
            if component.captures_input() {
                if prompt_focused {
                    let map = self.plugin_keymap.read().unwrap();
                    let scope = crate::keymaps::Scope::Promptbox;
                    if map.generation
                        == self
                            .plugin_generation
                            .load(std::sync::atomic::Ordering::SeqCst)
                        && map.layer(&scope, &key) == Some(crate::keymaps::BindingLayer::User)
                    {
                        if let Some(action) = map
                            .lookup_exact(&scope, &key)
                            .and_then(|name| name.strip_prefix("core.promptbox."))
                        {
                            if action == "noop"
                                || ((action.starts_with("completion_")
                                    || action.starts_with("preview_")
                                    || action == "close_preview")
                                    && component
                                        .bindings()
                                        .iter()
                                        .any(|binding| binding.action == action))
                            {
                                return component.on_binding(&ctx, action).actions;
                            }
                        }
                    }
                }
                return component.on_key(&ctx, key).actions;
            }
        }
        if self.slots.prompt_focused(&ctx) {
            if let Some(sender) = &self.plugin_actions {
                let map = self.plugin_keymap.read().unwrap();
                if let Some(name) = map
                    .lookup_exact(&crate::keymaps::Scope::Promptbox, &key)
                    .filter(|_| {
                        map.generation
                            == self
                                .plugin_generation
                                .load(std::sync::atomic::Ordering::SeqCst)
                            && map.layer(&crate::keymaps::Scope::Promptbox, &key)
                                == Some(crate::keymaps::BindingLayer::User)
                    })
                {
                    if let Some(action) = name.strip_prefix("core.messagebox.") {
                        return self.slots.message_binding(&ctx, action).actions;
                    }
                    if let Some(action) = name.strip_prefix("core.promptbox.") {
                        return self
                            .slots
                            .focused_mut(&ctx)
                            .map(|component| component.on_binding(&ctx, action).actions)
                            .unwrap_or_default();
                    }
                    if let Some(action) = name
                        .strip_prefix("core.")
                        .and_then(crate::keymaps::HostAction::from_name)
                    {
                        use crate::keymaps::HostAction;
                        return vec![match action {
                            HostAction::ScrollUpLine => Action::ScrollUp(1),
                            HostAction::ScrollDownLine => Action::ScrollDown(1),
                            HostAction::ScrollUpPage => Action::ScrollUp(10),
                            HostAction::ScrollDownPage => Action::ScrollDown(10),
                            HostAction::Quit => Action::Quit,
                            HostAction::CancelOrQuit
                                if self.model.busy
                                    || self.backend.command_running(&self.model.session) =>
                            {
                                Action::Cancel
                            }
                            HostAction::CancelOrQuit => Action::Quit,
                        }];
                    }
                    if sender
                        .send(PluginActionRequest {
                            input_epoch: self.input_epoch.load(std::sync::atomic::Ordering::SeqCst),
                            app: None,
                            generation: map.generation,
                            name: name.into(),
                            session: self.model.session.clone(),
                            epoch: self.model.history_epoch,
                        })
                        .is_ok()
                    {
                        return vec![];
                    }
                }
            }
        }
        // App toggles fire globally — even while the editor is focused.
        // (Except when a modal overlay like approval holds focus.)
        if let Some(apps) = &self.apps {
            if !self.slots.modal_active(&ctx)
                && crate::modules::ext_apps::handle_global_key(apps, &key)
            {
                return vec![];
            }
        }
        // Focused component (active overlay > editor) sees the key first.
        let ctx = Ctx {
            model: &self.model,
            theme: &self.theme,
        };
        if let Some(focused) = self.slots.focused_mut(&ctx) {
            if focused.name() == "ext_apps" {
                if let (Some((Some(name), activation)), Some(sender)) = (
                    self.apps.as_ref().map(|apps| apps.activation()),
                    &self.plugin_actions,
                ) {
                    let map = self.plugin_keymap.read().unwrap();
                    if map.generation
                        == self
                            .plugin_generation
                            .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        let scope = crate::keymaps::Scope::App(name.clone());
                        let core_close = key.code == crossterm::event::KeyCode::Esc;
                        if let Some(action) = map.lookup_exact(&scope, &key).filter(|_| {
                            !core_close
                                || map.layer(&scope, &key)
                                    == Some(crate::keymaps::BindingLayer::User)
                        }) {
                            if action == "core.app.noop" {
                                return vec![];
                            }
                            if action == "core.app.close" {
                                if let Some(apps) = &self.apps {
                                    apps.close_activation(&name, activation);
                                }
                                return vec![];
                            }
                            if sender
                                .send(PluginActionRequest {
                                    input_epoch: self
                                        .input_epoch
                                        .load(std::sync::atomic::Ordering::SeqCst),
                                    app: Some((name, activation)),
                                    generation: map.generation,
                                    name: action.into(),
                                    session: self.model.session.clone(),
                                    epoch: self.model.history_epoch,
                                })
                                .is_ok()
                            {
                                return vec![];
                            }
                        }
                    }
                }
            }
            let outcome = focused.on_key(&ctx, key);
            if outcome.handled {
                return outcome.actions;
            }
        }
        if self.slots.modal_active(&ctx) {
            return vec![];
        }
        let explicit_message_binding = {
            let map = self.plugin_keymap.read().unwrap();
            map.generation
                == self
                    .plugin_generation
                    .load(std::sync::atomic::Ordering::SeqCst)
                && map
                    .lookup_exact(&crate::keymaps::Scope::Messagebox, &key)
                    .is_some()
                && map.layer(&crate::keymaps::Scope::Messagebox, &key)
                    == Some(crate::keymaps::BindingLayer::User)
        };
        let prompt_binding = {
            let map = self.plugin_keymap.read().unwrap();
            map.generation
                == self
                    .plugin_generation
                    .load(std::sync::atomic::Ordering::SeqCst)
                && map
                    .lookup_exact(&crate::keymaps::Scope::Promptbox, &key)
                    .is_some()
        };
        if !explicit_message_binding && !prompt_binding {
            let outcome = self.slots.message_key(&ctx, key);
            if outcome.handled {
                return outcome.actions;
            }
        }
        if self.slots.prompt_focused(&ctx) {
            let map = self.plugin_keymap.read().unwrap();
            if map.generation
                == self
                    .plugin_generation
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                let scope = if map
                    .lookup_exact(&crate::keymaps::Scope::Promptbox, &key)
                    .is_some()
                {
                    crate::keymaps::Scope::Promptbox
                } else {
                    crate::keymaps::Scope::Messagebox
                };
                if let Some(name) = map.lookup(&scope, &key).filter(|_| {
                    map.lookup_exact(&scope, &key).is_some()
                        || map.layer(&scope, &key) == Some(crate::keymaps::BindingLayer::User)
                        || self.keymap.lookup(&key).is_none()
                }) {
                    if let Some(action) = name.strip_prefix("core.messagebox.") {
                        return self.slots.message_binding(&ctx, action).actions;
                    }
                    if let Some(action) = name.strip_prefix("core.promptbox.") {
                        return self
                            .slots
                            .focused_mut(&ctx)
                            .map(|component| component.on_binding(&ctx, action).actions)
                            .unwrap_or_default();
                    }
                    if let Some(action) = name
                        .strip_prefix("core.")
                        .and_then(crate::keymaps::HostAction::from_name)
                    {
                        use crate::keymaps::HostAction;
                        return vec![match action {
                            HostAction::ScrollUpLine => Action::ScrollUp(1),
                            HostAction::ScrollDownLine => Action::ScrollDown(1),
                            HostAction::ScrollUpPage => Action::ScrollUp(10),
                            HostAction::ScrollDownPage => Action::ScrollDown(10),
                            HostAction::Quit => Action::Quit,
                            HostAction::CancelOrQuit
                                if self.model.busy
                                    || self.backend.command_running(&self.model.session) =>
                            {
                                Action::Cancel
                            }
                            HostAction::CancelOrQuit => Action::Quit,
                        }];
                    }
                    if let Some(sender) = &self.plugin_actions {
                        if sender
                            .send(PluginActionRequest {
                                input_epoch: self
                                    .input_epoch
                                    .load(std::sync::atomic::Ordering::SeqCst),
                                app: None,
                                generation: map.generation,
                                name: name.into(),
                                session: self.model.session.clone(),
                                epoch: self.model.history_epoch,
                            })
                            .is_ok()
                        {
                            return vec![];
                        }
                    }
                }
            }
        }
        // Host keymap: the rebindable chord→action table (stock seeded
        // in keymaps.rs, rewritten live by rness.keymaps).
        use crate::keymaps::HostAction;
        match self.keymap.lookup(&key) {
            Some(HostAction::CancelOrQuit) => {
                if self.model.busy || self.backend.command_running(&self.model.session) {
                    vec![Action::Cancel]
                } else {
                    vec![Action::Quit]
                }
            }
            Some(HostAction::Quit) => vec![Action::Quit],
            Some(HostAction::ScrollUpPage) => vec![Action::ScrollUp(10)],
            Some(HostAction::ScrollDownPage) => vec![Action::ScrollDown(10)],
            Some(HostAction::ScrollUpLine) => vec![Action::ScrollUp(1)],
            Some(HostAction::ScrollDownLine) => vec![Action::ScrollDown(1)],
            None => vec![],
        }
    }

    /// Close the approval overlay when the engine no longer waits for it:
    /// the question was answered elsewhere (a relayed channel verdict) or its
    /// turn was cancelled, so the engine dropped its end of the answer wire.
    /// Returns whether an overlay was closed.
    pub fn drop_withdrawn_approval(&mut self) -> bool {
        let withdrawn = self
            .model
            .pending_approval
            .as_ref()
            .is_some_and(|pending| pending.respond.is_closed());
        if withdrawn {
            self.model.pending_approval = None;
            self.input_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        withdrawn
    }

    pub fn apply(&mut self, action: Action) {
        if matches!(
            &action,
            Action::SwitchSession(_)
                | Action::ResolveApproval(_)
                | Action::Custom(_, _)
                | Action::PreviewHistoryImage
        ) {
            self.input_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let intent = if matches!(&action, Action::Steer(_) | Action::SteerImages(_, _)) {
            UserIntent::Steer
        } else {
            UserIntent::Followup
        };
        match action {
            Action::PluginBatch {
                request,
                operations,
            } => {
                if request.input_epoch != self.input_epoch.load(std::sync::atomic::Ordering::SeqCst)
                    || request.generation
                        != self
                            .plugin_generation
                            .load(std::sync::atomic::Ordering::SeqCst)
                    || request.session != self.model.session
                    || request.epoch != self.model.history_epoch
                {
                    return;
                }
                let ctx = Ctx {
                    model: &self.model,
                    theme: &self.theme,
                };
                if let Some((name, activation)) = &request.app {
                    if !self
                        .slots
                        .focused_mut(&ctx)
                        .is_some_and(|c| c.name() == "ext_apps")
                        || self.apps.as_ref().is_none_or(|apps| {
                            apps.activation() != (Some(name.clone()), *activation)
                        })
                    {
                        return;
                    }
                } else if !self.slots.prompt_focused(&ctx) {
                    return;
                }
                // Validate the entire batch before changing either app or prompt state.
                if operations.iter().any(|op| matches!(op, PluginOperation::CloseApp(name) if request.app.as_ref().is_none_or(|(owner, _)| owner != name))) { return; }
                if request.app.is_some()
                    && operations.iter().any(|op| {
                        matches!(
                            op,
                            PluginOperation::QueuePrompt | PluginOperation::SteerPrompt
                        )
                    })
                {
                    return;
                }
                let mut submissions = Vec::new();
                let apply_operations = || {
                    let mut close = false;
                    for operation in operations {
                        match operation {
                            PluginOperation::InsertPrompt(text) => self.slots.broadcast(
                                &ctx,
                                "input:clipboard-text",
                                &serde_json::json!(text),
                            ),
                            PluginOperation::QueuePrompt | PluginOperation::SteerPrompt => {
                                let binding = if matches!(operation, PluginOperation::SteerPrompt) {
                                    "steer"
                                } else {
                                    "queue"
                                };
                                if let Some(component) = self.slots.focused_mut(&ctx) {
                                    submissions.extend(component.on_binding(&ctx, binding).actions);
                                }
                            }
                            PluginOperation::CloseApp(_) => close = true,
                        }
                    }
                    close
                };
                if let (Some(apps), Some((name, activation))) = (&self.apps, &request.app) {
                    if apps.apply_key_if_current(*activation, name, apply_operations) {
                        // Actions can mutate plugin-local view state without host operations.
                        // Refresh only after application, and never a closed/replaced activation.
                        apps.refresh_if_current(*activation, name);
                    }
                } else {
                    let mut apply_operations = apply_operations;
                    apply_operations();
                }
                for submission in submissions {
                    self.apply(submission);
                }
            }
            Action::PluginAppClose {
                input_epoch,
                session,
                epoch,
                generation,
                activation,
                app,
            } => {
                if input_epoch != self.input_epoch.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let ctx = Ctx {
                    model: &self.model,
                    theme: &self.theme,
                };
                let focused = self
                    .slots
                    .focused_mut(&ctx)
                    .is_some_and(|component| component.name() == "ext_apps");
                if focused
                    && generation
                        == self
                            .plugin_generation
                            .load(std::sync::atomic::Ordering::SeqCst)
                    && self.model.session == session
                    && self.model.history_epoch == epoch
                {
                    if let Some(apps) = &self.apps {
                        apps.close_activation(&app, activation);
                    }
                }
            }
            Action::PluginPromptInsert {
                input_epoch,
                session,
                epoch,
                generation,
                text,
            } => {
                if input_epoch != self.input_epoch.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let ctx = Ctx {
                    model: &self.model,
                    theme: &self.theme,
                };
                if generation
                    == self
                        .plugin_generation
                        .load(std::sync::atomic::Ordering::SeqCst)
                    && self.model.session == session
                    && self.model.history_epoch == epoch
                    && self.slots.prompt_focused(&ctx)
                {
                    self.slots
                        .broadcast(&ctx, "input:clipboard-text", &serde_json::json!(text));
                }
            }
            Action::PreviewHistoryImage => {
                let history = self.backend.history(&self.model.session);
                let mut references = Vec::new();
                for envelope in &history.envelopes {
                    match &envelope.event {
                        SessionEvent::UserMessage(message) => {
                            for part in &message.content {
                                if let ContentPart::Image { attachment } = part {
                                    references.push(attachment.clone());
                                }
                            }
                        }
                        SessionEvent::AssistantMessage(message) => {
                            for part in &message.content {
                                if let ContentPart::Image { attachment } = part {
                                    references.push(attachment.clone());
                                }
                            }
                        }
                        SessionEvent::ToolResult(result) => {
                            for part in &result.content {
                                if let rness_protocol::events::ToolResultContentPart::Image {
                                    attachment,
                                } = part
                                {
                                    references.push(attachment.clone());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if references.is_empty() {
                    self.apply(Action::Notice("No images in session history".into()));
                    return;
                }
                self.apply(Action::Custom(
                    "input:history-images".into(),
                    serde_json::to_value(&references).unwrap(),
                ));
                for reference in references {
                    let thumbnail = self
                        .backend
                        .read_image(&self.model.session, &reference.id)
                        .and_then(|bytes| {
                            image::load_from_memory(&bytes).map_err(|e| e.to_string())
                        })
                        .map(|image| {
                            image
                                .thumbnail(160.min(image.width()), 80.min(image.height()))
                                .to_rgba8()
                        });
                    match thumbnail {
                        Ok(image) => self.apply(Action::Custom("input:image-thumbnail".into(), serde_json::json!({"id":reference.id,"width":image.width(),"height":image.height(),"pixels":image.into_raw()}))),
                        Err(error) => self.apply(Action::Notice(format!("Cannot preview image: {error}"))),
                    }
                }
            }
            Action::PasteClipboard => {
                let result: Result<_, String> = (|| {
                    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
                    let pixels = match clipboard.get_image() {
                        Ok(pixels) => pixels,
                        Err(arboard::Error::ContentNotAvailable) => {
                            let text = clipboard.get_text().map_err(|e| e.to_string())?;
                            self.apply(Action::Custom(
                                "input:clipboard-text".into(),
                                serde_json::json!(text),
                            ));
                            return Ok(None);
                        }
                        Err(error) => return Err(error.to_string()),
                    };
                    let width = u32::try_from(pixels.width).map_err(|e| e.to_string())?;
                    let height = u32::try_from(pixels.height).map_err(|e| e.to_string())?;
                    if u64::from(width) * u64::from(height) > 40_000_000 {
                        return Err("clipboard image exceeds pixel limit".into());
                    }
                    let image =
                        image::RgbaImage::from_raw(width, height, pixels.bytes.into_owned())
                            .ok_or("invalid clipboard pixels")?;
                    let thumbnail = image::DynamicImage::ImageRgba8(image.clone())
                        .thumbnail(160.min(width), 80.min(height))
                        .to_rgba8();
                    let mut bytes = std::io::Cursor::new(Vec::new());
                    image::DynamicImage::ImageRgba8(image)
                        .write_to(&mut bytes, image::ImageFormat::Png)
                        .map_err(|e| e.to_string())?;
                    let reference = self.backend.admit_image(
                        &self.model.session,
                        bytes.get_ref(),
                        "image/png",
                    )?;
                    Ok(Some((reference, thumbnail)))
                })();
                match result {
                    Ok(None) => {}
                    Ok(Some((image, thumbnail))) => {
                        let id = image.id.clone();
                        self.apply(Action::Custom(
                            "input:image-added".into(),
                            serde_json::to_value(image).unwrap(),
                        ));
                        self.apply(Action::Custom("input:image-thumbnail".into(), serde_json::json!({"id":id, "width":thumbnail.width(), "height":thumbnail.height(), "pixels":thumbnail.into_raw()})));
                    }
                    Err(error) => self.apply(Action::Notice(format!(
                        "Cannot paste from clipboard: {error}"
                    ))),
                }
            }
            Action::SubmitImages(text, images) | Action::SteerImages(text, images) => {
                if text.trim_start().starts_with('/') {
                    self.apply(Action::Notice(
                        "Send images with a prompt, not a slash command".into(),
                    ));
                    return;
                }
                let mut content = vec![ContentPart::Text { text }];
                content.extend(
                    images
                        .into_iter()
                        .map(|attachment| ContentPart::Image { attachment }),
                );
                match self.backend.submit(ClientRequest::Send {
                    session: self.model.session.clone(),
                    intent,
                    content: content.clone(),
                }) {
                    Ok(None) => {
                        self.show_submitted(intent, content);
                        self.apply(Action::Custom(
                            "input:images-submitted".into(),
                            serde_json::Value::Null,
                        ));
                    }
                    Ok(Some(message)) => self.apply(Action::Notice(message)),
                    Err(error) => self.apply(Action::Notice(error)),
                }
            }
            Action::Submit(text) | Action::Steer(text) => {
                if text.trim().is_empty() {
                    return;
                }
                if text.trim() == "/help bindings" {
                    let map = self.plugin_keymap.read().unwrap();
                    let mut lines = vec!["Binding declarations and routing: explicit user mappings precede the editor; plugin defaults follow it. Modal components capture input.".to_owned()];
                    let ctx = Ctx {
                        model: &self.model,
                        theme: &self.theme,
                    };
                    lines.extend(self.slots.resolved_binding_help(&ctx, &map));
                    if self.slots.modal_active(&ctx) {
                        lines.push(
                            "Host/global mappings below are inactive while this modal owns focus."
                                .into(),
                        );
                    }
                    lines.push("Host fallback bindings (after focused components decline):".into());
                    lines.extend(map.host_help(&self.keymap));
                    lines.push("Scoped declarations (component controls and focus take precedence as described above):".into());
                    lines.extend(map.effective_help());
                    if map.generation
                        != self
                            .plugin_generation
                            .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        lines.push("Mappings are awaiting refresh; listed shortcuts are temporarily inactive.".into());
                    }
                    self.model.entries.push(Entry::Notice(lines.join("\n")));
                    return;
                }
                if text.trim() == "/help retry" || text.trim() == "/retry --help" {
                    self.model.entries.push(Entry::Notice("/retry — Continue the last failed turn from saved context without another user message. Requires an idle session; configuration changes are allowed.".into()));
                    return;
                }
                if text.split_whitespace().next() == Some("/retry") && text.trim() != "/retry" {
                    self.model
                        .entries
                        .push(Entry::Notice("Usage: /retry".into()));
                    return;
                }
                if text.trim() == "/retry" {
                    match self.backend.submit(ClientRequest::Retry {
                        session: self.model.session.clone(),
                    }) {
                        Ok(_) => {
                            self.model.busy = true;
                            self.model.scroll_from_bottom = 0;
                        }
                        Err(error) => self.model.entries.push(Entry::Notice(error)),
                    }
                    return;
                }
                if text.split_whitespace().next() == Some("/colorscheme") {
                    let words = text.split_whitespace().collect::<Vec<_>>();
                    if words.len() != 2 {
                        self.model
                            .entries
                            .push(Entry::Notice("Usage: /colorscheme <name>".into()));
                    } else if let Some(theme) = self.colorschemes.get(words[1]) {
                        self.theme = theme.clone();
                        self.model
                            .entries
                            .push(Entry::Notice(format!("Colorscheme: {}", words[1])));
                    } else {
                        self.model
                            .entries
                            .push(Entry::Notice(format!("Unknown colorscheme: {}", words[1])));
                    }
                    return;
                }
                let mut words = text.split_whitespace();
                if words.next() == Some("/unload") {
                    if let (Some(name), None, Some(apps)) = (words.next(), words.next(), &self.apps)
                    {
                        apps.request_unload(name.to_owned());
                    } else {
                        self.model.entries.push(Entry::Notice(
                            "Usage: /unload <plugin> (requires the local plugin host)".into(),
                        ));
                    }
                    return;
                }
                let content = match self.backend.prepare_input(&self.model.session, &text) {
                    Ok(Some(content)) => content,
                    Ok(None) => {
                        self.model
                            .entries
                            .push(Entry::Notice("Command completed".into()));
                        return;
                    }
                    Err(error) => {
                        self.model.entries.push(Entry::Notice(error));
                        return;
                    }
                };
                match self.backend.submit(ClientRequest::Send {
                    session: self.model.session.clone(),
                    intent,
                    content: content.clone(),
                }) {
                    Ok(None) => self.show_submitted(intent, content),
                    Ok(Some(message)) => self.model.entries.push(Entry::Notice(message)),
                    Err(error) => self.model.entries.push(Entry::Notice(error)),
                }
                self.model.scroll_from_bottom = 0;
            }
            Action::Cancel => {
                self.input_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let withdrawn = self.backend.cancel(&self.model.session);
                self.restore_withdrawn(withdrawn);
            }
            Action::Quit => {
                let confirmed = self
                    .quit_armed
                    .is_some_and(|at| at.elapsed() < QUIT_CONFIRM);
                let blockers = if confirmed {
                    Vec::new()
                } else {
                    self.backend.quit_blockers()
                };
                if blockers.is_empty() {
                    self.model.should_quit = true;
                } else {
                    self.quit_armed = Some(std::time::Instant::now());
                    let shown: Vec<_> = blockers.iter().take(3).cloned().collect();
                    let more = blockers.len().saturating_sub(shown.len());
                    let noun = if blockers.len() == 1 {
                        "terminal command is"
                    } else {
                        "terminal commands are"
                    };
                    self.model.entries.push(Entry::Notice(format!(
                        "{} {noun} still running ({}{}). Quit again within {}s to stop \
                         them and exit, or /terminals to manage this session's.",
                        blockers.len(),
                        shown.join(", "),
                        if more > 0 {
                            format!(", +{more} more")
                        } else {
                            String::new()
                        },
                        QUIT_CONFIRM.as_secs()
                    )));
                }
            }
            Action::ScrollUp(n) => self.model.scroll_up(n),
            Action::ScrollDown(n) => self.model.scroll_down(n),
            Action::ResolveApproval(decision) => {
                if let Some(pending) = self.model.pending_approval.take() {
                    let _ = pending.respond.send(decision);
                }
            }
            Action::Complete(text) => self.backend.complete(&self.model.session, text),
            Action::CompletionResult(session, text, values) => {
                if session == self.model.session {
                    let ctx = Ctx {
                        model: &self.model,
                        theme: &self.theme,
                    };
                    self.slots.broadcast(
                        &ctx,
                        "input:completion",
                        &serde_json::json!({"text":text,"values":values}),
                    );
                }
            }
            Action::CommandCompletionResult(session, text, items) => {
                if session == self.model.session {
                    let ctx = Ctx {
                        model: &self.model,
                        theme: &self.theme,
                    };
                    self.slots.broadcast(
                        &ctx,
                        "input:completion",
                        &serde_json::json!({"text":text,"items":items}),
                    );
                }
            }
            Action::CommandResult(session, message) => {
                if message.is_empty() {
                    return;
                }
                let results = self.command_results.entry(session.clone()).or_default();
                results.push(message.clone());
                // Sessions that never step would otherwise grow without bound.
                const KEEP: usize = 50;
                if results.len() > KEEP {
                    results.drain(..results.len() - KEEP);
                }
                if session == self.model.session {
                    self.model.entries.push(Entry::Notice(message));
                }
            }
            Action::Notice(text) => self.model.entries.push(Entry::Notice(text)),
            Action::Custom(name, payload) => {
                if name == "app:open" {
                    if payload["session"].as_str() != Some(self.model.session.as_str()) {
                        return;
                    }
                    if let Some(name) = payload["app"].as_str() {
                        if !self.apps.as_ref().is_some_and(|apps| apps.open(name)) {
                            self.model
                                .entries
                                .push(Entry::Notice(format!("App is not registered: {name}")));
                        }
                    }
                    return;
                }
                if name == "terminal:copy-text" {
                    let result = payload["text"]
                        .as_str()
                        .ok_or_else(|| "Missing message text".to_owned())
                        .and_then(|text| {
                            arboard::Clipboard::new()
                                .and_then(|mut clipboard| clipboard.set_text(text.to_owned()))
                                .map_err(|e| e.to_string())
                        });
                    self.apply(Action::Notice(match result {
                        Ok(()) => "Message copied".into(),
                        Err(error) => format!("Cannot copy message: {error}"),
                    }));
                    return;
                }
                if name == "terminal:view-message" {
                    let mut payload = payload;
                    payload["snapshot"] = serde_json::json!(true);
                    self.edit_prompt = Some(payload);
                    return;
                }
                if name == "terminal:edit-plan" {
                    let mut payload = payload;
                    payload["plan_edit"] = serde_json::json!(true);
                    payload["input_epoch"] = serde_json::json!(self
                        .input_epoch
                        .load(std::sync::atomic::Ordering::SeqCst));
                    self.edit_prompt = Some(payload);
                    return;
                }
                if name == "terminal:edit-prompt" {
                    self.edit_prompt = Some(payload);
                    return;
                }
                let ctx = Ctx {
                    model: &self.model,
                    theme: &self.theme,
                };
                self.slots.broadcast(&ctx, &name, &payload);
            }
            Action::SwitchSession(session) => {
                let observer = self.displayed_session.clone();
                let mut displayed = observer.as_ref().map(|state| state.write().unwrap());
                if session == self.model.session {
                    return;
                }
                if let Some(apps) = &self.apps {
                    apps.set_session(session.clone());
                }
                let next = self
                    .background_models
                    .remove(&session)
                    .unwrap_or_else(|| Model::new(session, self.model.model_name.clone()));
                // A parked model keeps the extent of its last render, made
                // with another chat layout: unclamped until rendered again.
                next.scroll_extent.set(usize::MAX);
                let previous = std::mem::replace(&mut self.model, next);
                if let Some(ref mut displayed) = displayed {
                    **displayed = self.model.session.clone();
                }
                if previous.busy || previous.live.is_some() {
                    self.background_models
                        .insert(previous.session.clone(), previous);
                }
                self.reconcile();
            }
        }
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        self.render_unscrubbed(area, buf);
        // Guard: whatever a module or plugin rendered, no control
        // character leaves the process (the sources sanitize precisely;
        // this catches unlisted paths).
        crate::core::terminal_text::scrub_buffer(buf);
    }

    /// [`App::render`] without the final control-character scrub, so tests
    /// can assert that the text sources themselves are terminal-safe.
    #[doc(hidden)]
    pub fn render_unscrubbed(&mut self, area: Rect, buf: &mut Buffer) {
        let ctx = Ctx {
            model: &self.model,
            theme: &self.theme,
        };
        self.slots.render(&ctx, area, buf);
    }
}

fn edit_prompt(payload: &serde_json::Value) -> Result<String, String> {
    use std::io::Write;
    let argv = serde_json::from_value::<Vec<String>>(payload["editor"].clone())
        .ok()
        .or_else(|| {
            std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .ok()
                .map(|s| vec![s])
        });
    let argv = argv.ok_or("Configure an editor argv or set VISUAL/EDITOR to an executable")?;
    let program = argv
        .first()
        .filter(|s| !s.is_empty())
        .ok_or("Editor command is empty")?;
    let snapshot = payload["snapshot"] == true;
    let mut file = tempfile::Builder::new()
        .prefix(if payload["plan_edit"] == true {
            "rness-plan-"
        } else if snapshot {
            "rness-message-"
        } else {
            "rness-prompt-"
        })
        .suffix(if snapshot || payload["plan_edit"] == true {
            ".md"
        } else {
            ".txt"
        })
        .tempfile()
        .map_err(|e| e.to_string())?;
    file.write_all(
        payload["text"]
            .as_str()
            .ok_or("Missing prompt text")?
            .as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    file.flush().map_err(|e| e.to_string())?;
    let status = std::process::Command::new(program)
        .args(&argv[1..])
        .arg(file.path())
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("editor exited with {status}"));
    }
    if snapshot {
        return Ok(String::new());
    }
    std::fs::read_to_string(file.path()).map_err(|e| e.to_string())
}

/// Terminal window title for a session title. Titles are already
/// normalized on write; control characters are stripped again because the
/// log is a file anyone could edit.
pub fn terminal_title_text(title: Option<&str>) -> String {
    match title.map(|t| {
        t.chars()
            .filter(|c| !crate::core::terminal_text::is_terminal_unsafe(*c))
            .collect::<String>()
    }) {
        Some(t) if !t.trim().is_empty() => format!("{} — rness", t.trim()),
        _ => "rness".into(),
    }
}

/// Run the full-screen TUI until quit. Owns the terminal.
/// `host_actions`: actions injected by the composition root (e.g. a Lua
/// app driver applying "session:switch") — same apply path as key-borne
/// actions.
pub async fn run(
    mut app: App,
    mut frames: mpsc::UnboundedReceiver<Frame>,
    mut approvals: mpsc::UnboundedReceiver<crate::modules::approval::PendingApproval>,
    mut host_actions: mpsc::UnboundedReceiver<Action>,
) -> std::io::Result<()> {
    let mut terminal = ratatui::init();
    let stderr_sink = app.stderr_sink.take();
    let guard_stderr = || {
        if let Some(sink) = &stderr_sink {
            if let Err(error) = crate::stderr_guard::engage(sink) {
                tracing::warn!("stderr stays on the terminal: {error}");
            }
        }
    };
    crate::stderr_guard::release_on_panic();
    guard_stderr();
    let mut shown_title: Option<String> = None;
    // Wheel scroll for the transcript. Best-effort: a terminal without
    // mouse support just keeps keyboard scrolling.
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste
    );
    app.reconcile();

    // Crossterm events on a blocking thread → channel.
    let (tx, mut term_events) = mpsc::unbounded_channel();
    // FIFO handoff prevents the polling reader from starving editor launch.
    let terminal_input = Arc::new(tokio::sync::Mutex::new(()));
    let reader_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_stop = reader_done.clone();
    let reader_lock = terminal_input.clone();
    std::thread::spawn(move || loop {
        if reader_stop.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let _guard = reader_lock.blocking_lock();
        if reader_stop.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        match crossterm::event::poll(Duration::from_millis(20)) {
            Ok(false) => continue,
            Err(_) => return,
            Ok(true) => {}
        }
        match crossterm::event::read() {
            Ok(ev) => {
                if tx.send(ev).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    });

    // ~30fps redraw budget while something animates.
    let tick = Duration::from_millis(33);
    // Idle redraws only pick up host-published state (statusline text, cards,
    // app views) that arrives without waking the loop; 5fps is plenty.
    let idle_tick = Duration::from_millis(200);
    let mut last_activity = std::time::Instant::now();
    let mut resized: Option<(u16, u16)> = None;
    let result = loop {
        let app_active = app
            .apps
            .as_ref()
            .is_some_and(|apps| apps.active().is_some());
        let animating = app.model.busy
            || app.model.live.is_some()
            || app.model.compaction.is_some()
            || app_active
            || last_activity.elapsed() < Duration::from_secs(1);
        let tick = if animating { tick } else { idle_tick };
        // Coalesce: drain everything pending, then draw once.
        tokio::select! {
            ev = term_events.recv() => {
                let Some(ev) = ev else { break Ok(()) };
                last_activity = std::time::Instant::now();
                let mut next = Some(ev);
                while let Some(ev) = next.take().or_else(|| term_events.try_recv().ok()) {
                    if let TermEvent::Resize(width, height) = ev {
                        resized = Some((width, height));
                    }
                    app.on_term_event(ev);
                }
            }
            frame = frames.recv() => {
                if let Some(frame) = frame {
                    last_activity = std::time::Instant::now();
                    app.apply_frame(&frame);
                    while let Ok(frame) = frames.try_recv() {
                        app.apply_frame(&frame);
                    }
                }
            }
            pending = approvals.recv() => {
                if let Some(pending) = pending {
                    // Publish the question; the approval overlay selects
                    // itself into the overlay slot while this is Some.
                    app.input_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    app.model.pending_approval = Some(pending);
                }
            }
            action = host_actions.recv() => {
                if let Some(action) = action {
                    app.apply(action);
                    while let Ok(action) = host_actions.try_recv() {
                        app.apply(action);
                    }
                }
            }
            _ = tokio::time::sleep(tick) => {}
        }
        app.drop_withdrawn_approval();
        if let Some(payload) = app.edit_prompt.take() {
            // The reader must relinquish stdin before handing it to an editor.
            let _guard = terminal_input.lock().await;
            if payload["plan_edit"] == true {
                while let Ok(event) = term_events.try_recv() {
                    app.on_term_event(event);
                }
                while let Ok(action) = host_actions.try_recv() {
                    app.apply(action);
                }
                if app.model.should_quit
                    || payload["session"] != app.model.session
                    || payload["input_epoch"].as_u64()
                        != Some(app.input_epoch.load(std::sync::atomic::Ordering::SeqCst))
                {
                    let mut response = payload.clone();
                    response["error"] =
                        serde_json::json!("review interrupted before editor launch");
                    app.apply(Action::Custom("questions:plan-edited".into(), response));
                    continue;
                }
            }
            let _ = crossterm::execute!(
                std::io::stdout(),
                crossterm::event::DisableMouseCapture,
                crossterm::event::DisableBracketedPaste
            );
            ratatui::restore();
            crate::stderr_guard::release();
            let editor_epoch = app.input_epoch.load(std::sync::atomic::Ordering::SeqCst);
            let mut edited = edit_prompt(&payload);
            terminal = ratatui::init();
            guard_stderr();
            let _ = crossterm::execute!(
                std::io::stdout(),
                crossterm::event::EnableMouseCapture,
                crossterm::event::EnableBracketedPaste
            );
            if payload["plan_edit"] == true {
                // Apply queued host cancellation/session changes before auto-approval.
                while let Ok(action) = host_actions.try_recv() {
                    app.apply(action);
                }
                if app.model.should_quit
                    || payload["session"] != app.model.session
                    || editor_epoch != app.input_epoch.load(std::sync::atomic::Ordering::SeqCst)
                {
                    edited = Err("review interrupted while editor was open".into());
                }
            }
            match edited {
                result if payload["plan_edit"] == true => {
                    let mut response = payload.clone();
                    match result {
                        Ok(text) => response["text"] = serde_json::json!(text),
                        Err(error) => response["error"] = serde_json::json!(error),
                    }
                    app.apply(Action::Custom("questions:plan-edited".into(), response));
                }
                Ok(_) if payload["snapshot"] == true => {}
                Ok(text) => app.apply(Action::Custom(
                    "input:prompt-edited".into(),
                    serde_json::json!({"text":text}),
                )),
                Err(error) => app.apply(Action::Notice(format!(
                    "Editor failed; prompt unchanged: {error}"
                ))),
            }
        }
        if app.model.should_quit {
            break Ok(());
        }
        // ratatui's autoresize clears the screen inside draw() before our
        // render runs; a width change forces a full transcript rebuild, so
        // the screen would stay blank for the whole rebuild. Warm the caches
        // at the new size first so clear and flush happen back-to-back.
        // While dragging, more resizes arrive during the rebuild: fold them
        // in and rebuild again instead of drawing an already-stale size.
        while let Some((width, height)) = resized.take() {
            let area = Rect::new(0, 0, width, height);
            let mut scratch = Buffer::empty(area);
            app.render(area, &mut scratch);
            while let Ok(ev) = term_events.try_recv() {
                if let TermEvent::Resize(width, height) = ev {
                    let same = (width, height) == (area.width, area.height);
                    resized = (!same).then_some((width, height));
                }
                app.on_term_event(ev);
            }
        }
        let draw = terminal.draw(|f| {
            let area = f.area();
            app.render(area, f.buffer_mut());
        });
        if let Err(e) = draw {
            break Err(e);
        }
        if app.terminal_title {
            let wanted = terminal_title_text(app.model.title.as_deref());
            if shown_title.as_deref() != Some(wanted.as_str()) {
                let _ =
                    crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(&wanted));
                shown_title = Some(wanted);
            }
        }
    };

    reader_done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _guard = terminal_input.lock().await;
    if shown_title.is_some() {
        // No portable way to restore the previous title; clear ours.
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::SetTitle(""));
    }
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableMouseCapture
    );
    ratatui::restore();
    crate::stderr_guard::release();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use rness_protocol::events::{
        AssistantMessage, Envelope, Header, StopReason, ToolResult, Usage, UserMessage,
        FORMAT_VERSION,
    };

    #[test]
    fn titles_fold_from_history_and_frames_into_terminal_title() {
        let mut model = Model::new("s".into(), "m".into());
        assert_eq!(terminal_title_text(model.title.as_deref()), "rness");
        model.apply_frame(&Frame::TitleChanged {
            session: "s".into(),
            title: "Fix \u{1b}parser".into(),
        });
        assert_eq!(
            terminal_title_text(model.title.as_deref()),
            "Fix parser — rness"
        );
        assert_eq!(terminal_title_text(Some("  ")), "rness");
    }

    /// Backend that serves a canned history — the `-s` reopen case.
    struct FakeBackend {
        history: History,
    }

    impl Backend for FakeBackend {
        fn request(&self, _request: ClientRequest) {}
        fn history(&self, _session: &SessionId) -> History {
            self.history.clone()
        }
    }

    #[test]
    fn quit_asks_once_while_terminal_commands_run() {
        struct Busy(std::sync::Mutex<Vec<String>>);
        impl Backend for Busy {
            fn request(&self, _request: ClientRequest) {}
            fn history(&self, _session: &SessionId) -> History {
                prior_history("s")
            }
            fn quit_blockers(&self) -> Vec<String> {
                self.0.lock().unwrap().clone()
            }
        }
        let backend = Arc::new(Busy(std::sync::Mutex::new(vec![
            "term-1: cargo watch".into()
        ])));
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend.clone(),
        );
        app.apply(Action::Quit);
        assert!(!app.model.should_quit);
        let Some(Entry::Notice(notice)) = app.model.entries.last() else {
            panic!("no notice: {:?}", app.model.entries.last());
        };
        assert!(
            notice.contains("1 terminal command is still running"),
            "{notice}"
        );
        assert!(notice.contains("term-1: cargo watch"), "{notice}");
        // The second quit confirms.
        app.apply(Action::Quit);
        assert!(app.model.should_quit);

        // Nothing running: quits at once.
        backend.0.lock().unwrap().clear();
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend,
        );
        app.apply(Action::Quit);
        assert!(app.model.should_quit);
    }

    #[cfg(unix)]
    #[test]
    fn message_editor_snapshot_discards_changes() {
        let payload = serde_json::json!({"text":"original", "snapshot":true,
            "editor":["/bin/sh", "-c", "printf edited > \"$1\"", "snapshot"]});
        assert_eq!(edit_prompt(&payload).unwrap(), "");
        let mut prompt = payload;
        prompt["snapshot"] = serde_json::json!(false);
        assert_eq!(edit_prompt(&prompt).unwrap(), "edited");
    }

    #[test]
    fn message_selection_captures_keys_and_preserves_history() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let backend = Arc::new(FakeBackend {
            history: prior_history("s"),
        });
        let mut slots = Slots::default();
        crate::modules::chat::install(&mut slots);
        let mut app = App::new(Model::new("s".into(), "m".into()), slots, backend);
        app.model.entries = vec![Entry::User {
            content: vec![ContentPart::Text {
                text: "**original**\nsecond line".into(),
            }],
            source: None,
        }];
        app.model.entry_ids = vec!["message-1".into()];
        app.apply(Action::Custom(
            "chat:messagebox-config".into(),
            serde_json::json!({}),
        ));
        app.route_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT));
        let area = Rect::new(0, 0, 110, 12);
        let mut buffer = Buffer::empty(area);
        app.render(area, &mut buffer);
        let rendered = buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("original"), "{rendered}");
        assert!(rendered.contains("e editor"), "{rendered}");
        let original = app.model.entries.clone();
        app.model.entries.push(Entry::Notice("new arrival".into()));
        app.model.entry_ids.push("message-2".into());
        let actions = app.route_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(
            matches!(&actions[..], [Action::Custom(name, payload)] if name == "terminal:view-message" && payload["text"] == "**original**\nsecond line")
        );
        assert!(app
            .route_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .is_empty());
        app.route_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let actions = app.route_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(
            matches!(&actions[..], [Action::Custom(name, payload)] if name == "terminal:copy-text" && payload["text"] == "new arrival")
        );
        app.route_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.model.entries[0], original[0]);
        let ctx = Ctx {
            model: &app.model,
            theme: &app.theme,
        };
        assert!(app.slots.focused_mut(&ctx).is_none());
    }

    #[tokio::test]
    async fn editor_handoff_precedes_reader_reacquisition() {
        let input = Arc::new(tokio::sync::Mutex::new(()));
        let reader = input.clone().lock_owned().await;
        let editor = input.lock();
        tokio::pin!(editor);
        // Queue the editor while the reader still owns stdin.
        assert!(matches!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(editor.as_mut(), cx))
            })
            .await,
            std::task::Poll::Pending
        ));
        let reader_input = input.clone();
        let (acquired, mut acquisition) = tokio::sync::oneshot::channel();
        let thread = std::thread::spawn(move || {
            drop(reader);
            let _guard = reader_input.blocking_lock();
            acquired.send(()).unwrap();
        });
        let editor_guard = tokio::time::timeout(Duration::from_secs(2), editor)
            .await
            .unwrap();
        assert!(matches!(
            acquisition.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(editor_guard);
        tokio::time::timeout(Duration::from_secs(2), acquisition)
            .await
            .unwrap()
            .unwrap();
        thread.join().unwrap();
    }

    /// `scroll_extent` comes from the last render of the previous
    /// projection; a reload or a session switch must not clamp scroll-up
    /// to it before the chat has rendered the new one.
    #[test]
    fn scroll_extent_resets_on_session_switch_and_history_reload() {
        let mut model = Model::new("s1".into(), "m".into());
        model.load_history(&prior_history("s1"));
        model.scroll_extent.set(3);
        model.scroll_up(100);
        assert_eq!(model.scroll_from_bottom, 3);
        // Full reload (another session's log).
        model.scroll_from_bottom = 0;
        model.load_history(&prior_history("other"));
        assert_eq!(model.scroll_extent.get(), usize::MAX);
        model.scroll_up(100);
        assert_eq!(model.scroll_from_bottom, 100);
        // An append keeps the extent (same projection, the chat refines it).
        let mut history = prior_history("s1");
        let mut model = Model::new("s1".into(), "m".into());
        model.load_history(&history);
        model.scroll_extent.set(3);
        history
            .envelopes
            .push(env(SessionEvent::UserMessage(UserMessage {
                intent: UserIntent::Followup,
                content: vec![ContentPart::Text {
                    text: "more".into(),
                }],
                source: None,
            })));
        model.load_history(&history);
        assert_eq!(model.scroll_extent.get(), 3);

        // Switching back to a parked (busy) session.
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            Slots::default(),
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        app.reconcile();
        app.model.busy = true;
        app.model.scroll_extent.set(3);
        app.apply(Action::SwitchSession("s2".into()));
        app.model.scroll_extent.set(5);
        app.apply(Action::SwitchSession("s1".into()));
        assert_eq!(app.model.session, "s1");
        assert_eq!(app.model.scroll_extent.get(), usize::MAX);
        app.apply(Action::ScrollUp(100));
        assert_eq!(app.model.scroll_from_bottom, 100);
    }

    #[test]
    fn displayed_session_observer_tracks_actual_switch() {
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            Slots::default(),
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        let displayed = Arc::new(std::sync::RwLock::new("s1".to_string()));
        app.displayed_session = Some(displayed.clone());
        app.apply(Action::SwitchSession("s2".into()));
        assert_eq!(*displayed.read().unwrap(), app.model.session);
        app.apply(Action::SwitchSession("s1".into()));
        assert_eq!(*displayed.read().unwrap(), "s1");
    }

    #[test]
    fn lua_app_commands_are_session_scoped_and_do_not_add_empty_notices() {
        let mut slots = Slots::default();
        let apps = crate::modules::ext_apps::install(&mut slots);
        apps.set_apps(vec![crate::modules::ext_apps::AppInfo {
            name: "jobs".into(),
            slot: "overlay".into(),
            ..Default::default()
        }]);
        apps.set_session("s1".into());
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            slots,
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        app.apps = Some(apps.clone());
        let open = |session: &str, name: &str| {
            Action::Custom(
                "app:open".into(),
                serde_json::json!({"session":session,"app":name}),
            )
        };
        app.apply(open("other", "jobs"));
        assert_eq!(apps.active(), None);
        app.apply(open("s1", "jobs"));
        assert_eq!(apps.active().as_deref(), Some("jobs"));
        let count = app.model.entries.len();
        app.apply(Action::CommandResult("s1".into(), String::new()));
        assert_eq!(app.model.entries.len(), count);
        app.apply(open("s1", "unknown"));
        assert_eq!(apps.active().as_deref(), Some("jobs"));
        app.apply(Action::SwitchSession("s2".into()));
        assert_eq!(apps.active(), None);
        app.apply(open("s1", "jobs"));
        assert_eq!(apps.active(), None);
    }

    #[test]
    fn completed_card_is_not_live_and_selection_works_during_compaction() {
        use crossterm::event::{KeyCode, KeyModifiers};

        struct CompletingBackend {
            history: History,
            incremental: bool,
        }
        impl Backend for CompletingBackend {
            fn request(&self, _: ClientRequest) {}
            fn history(&self, _: &SessionId) -> History {
                self.history.clone()
            }
            fn history_after(
                &self,
                _: &SessionId,
                after: &str,
            ) -> Option<Vec<std::sync::Arc<Envelope>>> {
                if !self.incremental {
                    return None;
                }
                let index = self
                    .history
                    .envelopes
                    .iter()
                    .position(|env| env.id == after)?;
                Some(self.history.envelopes[index + 1..].to_vec())
            }
        }

        for incremental in [false, true] {
            let mut history = prior_history("s");
            history.envelopes.truncate(4);
            for (index, env) in history.envelopes.iter_mut().enumerate() {
                std::sync::Arc::make_mut(env).id = format!("event-{index}");
            }
            if let SessionEvent::AssistantMessage(message) =
                &mut std::sync::Arc::make_mut(&mut history.envelopes[2]).event
            {
                if let ContentPart::ToolUse { name, .. } = &mut message.content[0] {
                    *name = "subagent".into();
                }
            }
            let mut model = Model::new("s".into(), "m".into());
            model.load_history(&History {
                session: "s".into(),
                envelopes: history.envelopes[..3].to_vec(),
            });
            model.busy = true;
            model.live = Some(LiveStep {
                running_tools: vec![("c1".into(), "subagent".into())],
                tool_args: vec![("c1".into(), "{}".into())],
                ..Default::default()
            });
            let mut slots = Slots::default();
            crate::modules::chat::install(&mut slots);
            let mut app = App::new(
                model,
                slots,
                Arc::new(CompletingBackend {
                    history,
                    incremental,
                }),
            );
            app.apply(Action::Custom(
                "chat:messagebox-config".into(),
                serde_json::json!({"keys":{"select_message":"ctrl+n"}}),
            ));
            app.apply_frame(&Frame::HistoryChanged {
                session: "s".into(),
            });
            app.apply_frame(&Frame::CompactionStarted {
                session: "s".into(),
                events: 42,
                estimated_tokens: 183_000,
            });
            assert!(app.model.busy);
            assert!(app.model.compaction.is_some());
            let live = app.model.live.as_ref().unwrap();
            assert!(live.running_tools.is_empty());
            assert!(live.tool_args.is_empty());

            let area = Rect::new(0, 0, 110, 30);
            let mut buffer = Buffer::empty(area);
            app.render(area, &mut buffer);
            let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
            assert_eq!(text.matches("subagent").count(), 1, "{text}");
            app.route_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
            app.render(area, &mut Buffer::empty(area));
            let copy = app.route_key(KeyEvent::from(KeyCode::Char('y')));
            assert!(matches!(copy.as_slice(), [Action::Custom(name, payload)]
                if name == "terminal:copy-text" && payload["text"] == "wrote foo.txt"));
            app.route_key(KeyEvent::from(KeyCode::Up));
            let copy = app.route_key(KeyEvent::from(KeyCode::Char('y')));
            assert!(matches!(copy.as_slice(), [Action::Custom(name, payload)]
                if name == "terminal:copy-text" && payload["text"] == "crea foo.txt"));
            app.route_key(KeyEvent::from(KeyCode::Esc));
            assert!(app
                .slots
                .focused_mut(&Ctx {
                    model: &app.model,
                    theme: &app.theme
                })
                .is_none());
        }
    }

    #[test]
    fn durable_result_retires_only_its_own_live_tool() {
        let mut history = prior_history("s");
        history.envelopes.truncate(4);
        let mut model = Model::new("s".into(), "m".into());
        model.live = Some(LiveStep {
            text: "streaming text".into(),
            running_tools: vec![("c1".into(), "Write".into()), ("c2".into(), "Bash".into())],
            tool_args: vec![("c1".into(), "{}".into()), ("c2".into(), "{}".into())],
            ..Default::default()
        });
        model.apply_frame(&Frame::ToolOutput {
            session: "s".into(),
            call: "c1".into(),
            output: "partial output".into(),
        });
        assert_eq!(model.live.as_ref().unwrap().running_tools.len(), 2);
        model.load_history(&history);
        let live = model.live.as_ref().unwrap();
        assert_eq!(live.running_tools, vec![("c2".into(), "Bash".into())]);
        assert_eq!(live.tool_args, vec![("c2".into(), "{}".into())]);
        assert_eq!(live.text, "streaming text");
    }

    #[test]
    fn compaction_frames_show_and_clear_status() {
        let session = SessionId::new();
        let mut model = Model::new(session.clone(), "test".into());
        assert_eq!(
            model.apply_frame(&Frame::CompactionStarted {
                session: session.clone(),
                events: 42,
                estimated_tokens: 183_000
            }),
            FrameEffect::None
        );
        let progress = model.compaction.as_ref().unwrap();
        assert_eq!((progress.events, progress.estimated_tokens), (42, 183_000));
        assert_eq!(
            model.apply_frame(&Frame::CompactionFinished {
                session,
                changed: true
            }),
            FrameEffect::None
        );
        assert!(model.compaction.is_none());
    }

    #[test]
    fn ctrl_c_cancels_admitted_command_before_any_turn_frame() {
        struct Pending;
        impl Backend for Pending {
            fn request(&self, _: ClientRequest) {}
            fn command_running(&self, _: &SessionId) -> bool {
                true
            }
            fn history(&self, _: &SessionId) -> History {
                prior_history("s")
            }
        }
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            Arc::new(Pending),
        );
        assert!(!app.model.busy);
        let actions = app.route_key(KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        assert!(matches!(actions.as_slice(), [Action::Cancel]));
    }

    #[test]
    fn command_results_expire_when_their_session_starts_a_response() {
        let backend = Arc::new(FakeBackend {
            history: prior_history("s"),
        });
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend,
        );
        app.reconcile();
        let durable = app.model.entries.clone();
        app.apply(Action::CommandResult("s".into(), "old help".into()));
        app.apply(Action::CommandResult("other".into(), "other help".into()));
        app.reconcile();
        assert!(app
            .model
            .entries
            .contains(&Entry::Notice("old help".into())));
        app.apply_frame(&Frame::StepStarted {
            session: "s".into(),
            turn: 2,
        });
        assert_eq!(app.model.entries, durable);
        app.reconcile();
        assert_eq!(app.model.entries, durable);
        assert!(app.command_results.contains_key("other"));
        app.apply_frame(&Frame::StepStarted {
            session: "other".into(),
            turn: 2,
        });
        assert!(!app.command_results.contains_key("other"));
        app.apply(Action::SwitchSession("other".into()));
        assert!(!app
            .model
            .entries
            .contains(&Entry::Notice("other help".into())));
    }

    #[test]
    fn agent_overlay_wheel_never_scrolls_principal_transcript() {
        let mut slots = Slots::default();
        let cards = crate::modules::chat::install(&mut slots);
        let monitor = crate::modules::agents::install(&mut slots, cards);
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            slots,
            Arc::new(FakeBackend {
                history: prior_history("s"),
            }),
        );
        app.model.scroll_from_bottom = 17;
        app.apply(Action::Custom(
            "agents:open".into(),
            serde_json::json!({"session":"s"}),
        ));
        assert!(monitor.requested().is_some());
        app.on_term_event(TermEvent::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 2,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));
        assert_eq!(app.model.scroll_from_bottom, 17);
        assert_eq!(app.model.session, "s");
    }

    #[test]
    fn hidden_command_results_survive_switch_and_reconcile_without_duplicates() {
        let backend = Arc::new(FakeBackend {
            history: prior_history("s"),
        });
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend,
        );
        app.apply(Action::CommandResult("other".into(), "saved result".into()));
        assert!(app.model.entries.is_empty());
        app.apply(Action::SwitchSession("other".into()));
        app.reconcile();
        assert_eq!(
            app.model
                .entries
                .iter()
                .filter(|entry| **entry == Entry::Notice("saved result".into()))
                .count(),
            1
        );
        app.apply(Action::SwitchSession("s".into()));
        assert!(!app
            .model
            .entries
            .contains(&Entry::Notice("saved result".into())));
    }

    #[test]
    fn notice_frames_show_now_or_when_their_session_is_viewed() {
        let backend = Arc::new(FakeBackend {
            history: prior_history("s"),
        });
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend,
        );
        app.apply_frame(&Frame::Notice {
            session: "s".into(),
            text: "Title: A".into(),
        });
        assert!(app
            .model
            .entries
            .contains(&Entry::Notice("Title: A".into())));
        app.apply_frame(&Frame::Notice {
            session: "other".into(),
            text: "Title: B".into(),
        });
        assert!(!app
            .model
            .entries
            .contains(&Entry::Notice("Title: B".into())));
        app.apply(Action::SwitchSession("other".into()));
        app.reconcile();
        assert!(app
            .model
            .entries
            .contains(&Entry::Notice("Title: B".into())));
    }

    #[test]
    fn queue_and_steer_send_distinct_intents_for_text_and_images() {
        struct Capture(std::sync::Mutex<Vec<ClientRequest>>);
        impl Backend for Capture {
            fn request(&self, request: ClientRequest) {
                self.0.lock().unwrap().push(request);
            }
            fn history(&self, _: &SessionId) -> History {
                prior_history("s")
            }
        }
        let backend = Arc::new(Capture(Default::default()));
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend.clone(),
        );
        for busy in [false, true] {
            app.model.busy = busy;
            app.apply(Action::Submit("later".into()));
            app.apply(Action::Steer("correction".into()));
            app.apply(Action::SubmitImages("later image".into(), vec![]));
            app.apply(Action::SteerImages("correct image".into(), vec![]));
        }
        for (i, request) in backend.0.lock().unwrap().iter().enumerate() {
            assert!(matches!(request, ClientRequest::Send { intent, .. }
                if *intent == if i % 2 == 0 { UserIntent::Followup } else { UserIntent::Steer }));
        }
        assert_eq!(backend.0.lock().unwrap().len(), 8);
    }

    #[test]
    fn command_result_is_notice_without_user_echo() {
        struct CommandBackend;
        impl Backend for CommandBackend {
            fn request(&self, _: ClientRequest) {
                panic!("use submit");
            }
            fn submit(&self, _: ClientRequest) -> Result<Option<String>, String> {
                Ok(Some("hello world".into()))
            }
            fn history(&self, _: &SessionId) -> History {
                prior_history("s")
            }
        }
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            Arc::new(CommandBackend),
        );
        app.apply(Action::Submit("/hello world".into()));
        assert_eq!(app.model.entries, vec![Entry::Notice("hello world".into())]);
    }

    #[test]
    fn busy_submission_stays_pending_until_committed() {
        struct Backend(std::sync::Mutex<History>);
        impl super::Backend for Backend {
            fn request(&self, _: ClientRequest) {}
            fn history(&self, _: &SessionId) -> History {
                self.0.lock().unwrap().clone()
            }
        }
        let text = |t: &str| vec![ContentPart::Text { text: t.into() }];
        let user = |id: &str, t: &str, intent| {
            let mut e = env(SessionEvent::UserMessage(UserMessage {
                intent,
                content: text(t),
                source: None,
            }));
            std::sync::Arc::make_mut(&mut e).id = id.into();
            e
        };
        let mut history = prior_history("s");
        for (i, e) in history.envelopes.iter_mut().enumerate() {
            std::sync::Arc::make_mut(e).id = format!("01A{i}");
        }
        // An identical earlier prompt must not clear the pending copy.
        history
            .envelopes
            .push(user("01B0", "again", UserIntent::Followup));
        let backend = Arc::new(Backend(std::sync::Mutex::new(history.clone())));
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend.clone(),
        );
        app.reconcile();
        let durable = app.model.entries.len();
        app.model.busy = true;
        app.apply(Action::Steer("again".into()));
        app.apply(Action::Submit("later".into()));
        assert_eq!(app.model.entries.len(), durable, "not drawn in the log yet");
        assert_eq!(
            app.model
                .pending
                .iter()
                .map(|p| p.intent)
                .collect::<Vec<_>>(),
            [UserIntent::Steer, UserIntent::Followup]
        );
        app.reconcile();
        assert_eq!(app.model.pending.len(), 2);

        // The steer lands at the next step boundary.
        history
            .envelopes
            .push(user("01C0", "again", UserIntent::Steer));
        *backend.0.lock().unwrap() = history.clone();
        app.reconcile();
        assert_eq!(app.model.pending.len(), 1);
        assert_eq!(app.model.pending[0].content, text("later"));
        assert_eq!(app.model.entries.len(), durable + 1);

        // The queued followup commits after the turn, as its own prompt.
        history
            .envelopes
            .push(user("01D0", "later", UserIntent::Followup));
        *backend.0.lock().unwrap() = history;
        app.reconcile();
        assert!(app.model.pending.is_empty());
        assert_eq!(app.model.entries.len(), durable + 2);

        // Idle: committed at once, drawn in the conversation directly.
        app.model.busy = false;
        app.apply(Action::Submit("now".into()));
        assert!(app.model.pending.is_empty());
        assert!(
            matches!(app.model.entries.last(), Some(Entry::User { content, .. }) if *content == text("now"))
        );
    }

    #[test]
    fn cancel_returns_withdrawn_input_to_the_prompt() {
        struct Withdraw(std::sync::Mutex<Vec<ClientRequest>>);
        impl Backend for Withdraw {
            fn request(&self, request: ClientRequest) {
                self.0.lock().unwrap().push(request);
            }
            fn history(&self, _: &SessionId) -> History {
                prior_history("s")
            }
            fn cancel(&self, _: &SessionId) -> Vec<Vec<ContentPart>> {
                let mut withdrawn = Vec::new();
                for request in self.0.lock().unwrap().drain(..) {
                    if let ClientRequest::Send { content, .. } = request {
                        withdrawn.push(content);
                    }
                }
                withdrawn
            }
        }
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let backend = Arc::new(Withdraw(Default::default()));
        let mut app = App::new(Model::new("s".into(), "m".into()), slots, backend.clone());
        app.model.busy = true;
        app.apply(Action::Submit("first".into()));
        app.apply(Action::Steer("second".into()));
        assert_eq!(app.model.pending.len(), 2);
        app.on_term_event(TermEvent::Paste("draft".into()));

        app.apply(Action::Cancel);
        assert!(app.model.pending.is_empty(), "no stale placeholders");
        app.model.busy = false;
        let actions = app.route_key(KeyEvent::from(crossterm::event::KeyCode::Enter));
        assert!(
            matches!(actions.as_slice(), [Action::Submit(text)] if text == "first\n\nsecond\n\ndraft"),
            "{actions:?}"
        );
    }

    #[test]
    fn rejected_submission_is_notice_not_optimistic_message() {
        struct Reject;
        impl Backend for Reject {
            fn request(&self, _: ClientRequest) {
                panic!("must use acknowledged submit");
            }
            fn submit(&self, _: ClientRequest) -> Result<Option<String>, String> {
                Err("engine busy".into())
            }
            fn history(&self, _: &SessionId) -> History {
                prior_history("s")
            }
        }
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            Arc::new(Reject),
        );
        app.apply(Action::Submit("hello".into()));
        assert_eq!(app.model.entries, vec![Entry::Notice("engine busy".into())]);
    }

    #[test]
    fn unload_command_routes_locally_without_a_user_message() {
        let backend = Arc::new(FakeBackend {
            history: prior_history("s"),
        });
        let mut app = App::new(
            Model::new("s".into(), "m".into()),
            Slots::default(),
            backend,
        );
        let apps = crate::modules::ext_apps::AppsState::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        apps.connect(tx);
        app.apps = Some(apps);
        app.apply(Action::Submit("/unload spinner".into()));
        assert_eq!(
            rx.try_recv().unwrap(),
            crate::modules::ext_apps::AppEvent::Unload("spinner".into())
        );
        assert!(app.model.entries.is_empty());
        app.apply(Action::Submit("/unload".into()));
        assert!(matches!(app.model.entries.last(), Some(Entry::Notice(_))));
        assert!(rx.try_recv().is_err());
    }

    fn env(event: SessionEvent) -> std::sync::Arc<Envelope> {
        std::sync::Arc::new(Envelope {
            id: "01TEST".into(),
            at: "2026-01-01T00:00:00.000Z".into(),
            event,
        })
    }

    #[test]
    fn request_config_updates_statusline_identity() {
        use rness_protocol::events::{AgentSnapshot, ModelSelection};

        let mut model = Model::new("s".into(), "initial/model".into());
        model.load_history(&History {
            session: "s".into(),
            envelopes: vec![env(SessionEvent::RequestConfig(
                rness_protocol::events::CallConfig {
                    selection: Some(ModelSelection {
                        route: "provider".into(),
                        model: "model".into(),
                    }),
                    profile: Some("fast".into()),
                    agent: Some(AgentSnapshot {
                        name: "coder".into(),
                        instructions: String::new(),
                        tools: None,
                    }),
                    ..Default::default()
                },
            ))],
        });

        assert_eq!(model.model_name, "provider/model");
        assert_eq!(model.profile_name.as_deref(), Some("fast"));
        assert_eq!(model.agent_name.as_deref(), Some("coder"));
    }

    #[test]
    fn plan_editor_uses_markdown_and_reads_atomic_save() {
        let payload = serde_json::json!({"plan_edit":true, "text":"# Original", "editor":["/bin/sh", "-c", "case \"$1\" in *.md) ;; *) exit 8;; esac; printf '# Edited\\nNew content' > \"$1.new\"; mv \"$1.new\" \"$1\"", "rness-editor"]});
        assert_eq!(edit_prompt(&payload).unwrap(), "# Edited\nNew content");
    }

    #[test]
    fn editor_failure_preserves_original_and_success_reads_saved_file() {
        let payload = serde_json::json!({"text":"original\n", "editor":["/bin/sh", "-c", "printf 'edited\\n' > \"$1\"", "rness-editor"]});
        assert_eq!(edit_prompt(&payload).unwrap(), "edited\n");
        let failure = serde_json::json!({"text":"original", "editor":["/bin/sh", "-c", "exit 7"]});
        assert!(edit_prompt(&failure).unwrap_err().contains("7"));
        assert_eq!(failure["text"], "original");
    }

    #[test]
    fn provider_errors_are_visible_after_history_reload() {
        use rness_protocol::events::{AssistantAttempt, AttemptOutcome};
        let mut model = Model::new("s".into(), "fake".into());
        let history = History {
            session: "s".into(),
            envelopes: vec![env(SessionEvent::AssistantAttempt(AssistantAttempt {
                model: "fake".into(),
                chunks: vec![],
                outcome: AttemptOutcome::Error {
                    code: None,
                    retry_in_ms: None,
                    message: "connection closed before message_stop".into(),
                    retryable: true,
                },
            }))],
        };
        model.load_history(&history);
        assert!(
            matches!(&model.entries[0], Entry::Notice(text) if text.contains("Provider error (fake)") && text.contains("connection closed"))
        );
        model.load_history(&history);
        assert_eq!(model.entries.len(), 1);
    }

    fn prior_history(session: &str) -> History {
        History {
            session: session.into(),
            envelopes: vec![
                env(SessionEvent::Header(Header {
                    version: FORMAT_VERSION,
                    session: session.into(),
                    parent: None,
                    delegation: None,
                    workspace: None,
                })),
                env(SessionEvent::UserMessage(UserMessage {
                    intent: UserIntent::Followup,
                    content: vec![ContentPart::Text {
                        text: "crea foo.txt".into(),
                    }],
                    source: None,
                })),
                env(SessionEvent::AssistantMessage(AssistantMessage {
                    model: "claude-sonnet-4-5".into(),
                    content: vec![ContentPart::ToolUse {
                        call: "c1".into(),
                        name: "Write".into(),
                        args: serde_json::json!({"path": "foo.txt"}),
                    }],
                    stop: StopReason::ToolUse,
                    usage: Usage::default(),
                    estimated_input: 0,
                    chunks: vec![],
                })),
                env(SessionEvent::ToolResult(ToolResult {
                    content: vec![],
                    tasks: None,
                    plan_review: None,
                    presentation: None,
                    call: "c1".into(),
                    name: "Write".into(),
                    output: "wrote foo.txt".into(),
                    is_error: false,
                    duration_ms: 3,
                })),
                env(SessionEvent::AssistantMessage(AssistantMessage {
                    model: "claude-sonnet-4-5".into(),
                    content: vec![ContentPart::Text {
                        text: "listo".into(),
                    }],
                    stop: StopReason::EndTurn,
                    usage: Usage::default(),
                    estimated_input: 0,
                    chunks: vec![],
                })),
            ],
        }
    }

    #[test]
    fn retries_interruptions_and_delayed_reconcile_keep_distinct_identities() {
        let mut model = Model::new("s".into(), "fake".into());
        let start = Frame::StepStarted {
            session: "s".into(),
            turn: 1,
        };
        model.apply_frame(&start);
        let failed = model.live_assistant_id.unwrap();
        model.apply_frame(&start);
        let retried = model.live_assistant_id.unwrap();
        assert_ne!(failed, retried);
        model.apply_frame(&Frame::TurnIdle {
            session: "s".into(),
        });
        assert_eq!(model.live_assistant_id, None);
        model.apply_frame(&start);
        let committed = model.live_assistant_id.unwrap();
        assert_ne!(retried, committed);
        model.apply_frame(&Frame::StepCommitted {
            session: "s".into(),
            event: "target".into(),
        });
        model.apply_frame(&Frame::TurnIdle {
            session: "s".into(),
        });
        let mut history = prior_history("s");
        for (index, envelope) in history.envelopes.iter_mut().enumerate() {
            std::sync::Arc::make_mut(envelope).id = format!("older-{index}");
        }
        std::sync::Arc::make_mut(&mut history.envelopes[4]).id = "target".into();
        model.load_history(&history);
        assert_eq!(model.assistant_ids[&3], committed);
        assert_ne!(model.assistant_ids[&1], committed);
        model.load_history(&history);
        assert_eq!(model.assistant_ids[&3], committed);
    }

    #[test]
    fn assistant_identity_survives_removed_history_and_new_commits() {
        let mut model = Model::new("s".into(), "fake".into());
        let mut history = prior_history("s");
        for (index, envelope) in history.envelopes.iter_mut().enumerate() {
            std::sync::Arc::make_mut(envelope).id = format!("event-{index}");
        }
        model.load_history(&history);
        let retained = model.assistant_ids[&3];
        history.envelopes.remove(2);
        model.load_history(&history);
        assert_eq!(model.assistant_ids[&2], retained);
        let pending = model.next_assistant_id;
        history
            .envelopes
            .push(env(SessionEvent::AssistantMessage(AssistantMessage {
                model: "fake".into(),
                content: vec![ContentPart::Thinking {
                    text: "new".into(),
                    signature: None,
                }],
                stop: StopReason::EndTurn,
                usage: Usage::default(),
                estimated_input: 0,
                chunks: vec![],
            })));
        model.load_history(&history);
        assert_eq!(model.assistant_ids[&3], pending);
        assert_ne!(pending, retained);
        model.load_history(&history);
        assert_eq!(model.assistant_ids[&2], retained);
        assert_eq!(model.assistant_ids[&3], pending);
    }

    #[test]
    fn compaction_projection_keeps_messages_and_places_summary_at_checkpoint() {
        let mut model = Model::new("s1".into(), "fake".into());
        let mut history = prior_history("s1");
        for (i, event) in history.envelopes.iter_mut().enumerate() {
            std::sync::Arc::make_mut(event).id = format!("event-{i}");
        }
        history.envelopes.push(std::sync::Arc::new(Envelope {
            id: "checkpoint".into(),
            at: "".into(),
            event: SessionEvent::Compaction(rness_protocol::events::Compaction {
                replaces: vec!["event-1".into(), "event-2".into()],
                summary: "# Continuation\n\nKeep this decision.".into(),
                model: "fake".into(),
            }),
        }));
        model.load_history(&history);
        let checkpoint_index = model
            .entry_ids
            .iter()
            .position(|id| id == "compaction:checkpoint")
            .expect("compaction card");
        assert_eq!(model.entry_ids.len(), model.entries.len());
        assert_eq!(checkpoint_index, model.entries.len() - 1);
        let theme = Theme::default();
        let area = ratatui::layout::Rect::new(0, 0, 100, 30);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        crate::component::Component::render(
            &mut crate::modules::chat::Chat::default(),
            &crate::component::Ctx {
                model: &model,
                theme: &theme,
            },
            area,
            &mut buffer,
        );
        assert!(
            matches!(&model.entries[checkpoint_index], Entry::Compaction { summary, shadowed: 2 } if summary == "# Continuation\n\nKeep this decision.")
        );
        assert!(model.entries.iter().any(|entry| matches!(entry, Entry::User { content, .. } if matches!(&content[0], ContentPart::Text { text } if text == "crea foo.txt"))));
    }

    #[test]
    fn append_projection_visits_only_new_events_and_rebuilds_compaction() {
        let mut model = Model::new("s1".into(), "fake".into());
        let mut history = prior_history("s1");
        for (i, event) in history.envelopes.iter_mut().enumerate() {
            std::sync::Arc::make_mut(event).id = format!("event-{i}");
        }
        model.load_history(&history);
        let visits = model.projection_visits;
        model.load_history(&history);
        assert_eq!(model.projection_visits, visits);
        let mut added = history.envelopes[1].clone();
        std::sync::Arc::make_mut(&mut added).id = "appended".into();
        history.envelopes.push(added);
        model.load_history(&history);
        assert_eq!(model.projection_visits, visits + 1);
        let mut fresh = Model::new("s1".into(), "fake".into());
        fresh.load_history(&history);
        assert_eq!(model.entries, fresh.entries);
        assert_eq!(model.entry_ids, fresh.entry_ids);
        assert_eq!(model.tool_durations, fresh.tool_durations);
        let mut checkpoint = env(SessionEvent::Compaction(
            rness_protocol::events::Compaction {
                replaces: vec!["event-1".into()],
                summary: "summary".into(),
                model: "fake".into(),
            },
        ));
        std::sync::Arc::make_mut(&mut checkpoint).id = "checkpoint".into();
        history.envelopes.push(checkpoint);
        model.load_history(&history);
        assert_eq!(
            model.projection_visits,
            visits + 1 + history.envelopes.len()
        );
        fresh = Model::new("s1".into(), "fake".into());
        fresh.load_history(&history);
        assert_eq!(model.entries, fresh.entries);
        assert_eq!(model.entry_ids, fresh.entry_ids);
        history.session = "s2".into();
        let visits = model.projection_visits;
        model.load_history(&history);
        assert_eq!(model.projection_visits, visits + history.envelopes.len());
    }

    #[test]
    fn switching_back_restores_stream_including_background_deltas() {
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut app = App::new(
            Model::new("s1".into(), "fake".into()),
            Slots::default(),
            backend,
        );
        app.model.busy = true;
        app.model.live_assistant_id = Some(42);
        app.model.live = Some(LiveStep {
            text: "before ".into(),
            ..Default::default()
        });
        app.apply(Action::SwitchSession("s2".into()));
        app.apply_frame(&Frame::Delta {
            session: "s1".into(),
            chunk: ChunkDelta::Text { t: "during".into() },
        });
        assert!(app.model.live.is_none());
        app.apply(Action::SwitchSession("s1".into()));
        assert!(app.model.busy);
        assert_eq!(app.model.live_assistant_id, Some(42));
        assert_eq!(app.model.live.as_ref().unwrap().text, "before during");
        app.apply(Action::SwitchSession("s2".into()));
        app.apply_frame(&Frame::TurnIdle {
            session: "s1".into(),
        });
        app.apply(Action::SwitchSession("s1".into()));
        assert!(!app.model.busy);
        assert!(app.model.live.is_none());
    }

    #[test]
    fn reconcile_uses_delta_without_fetching_full_history() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct DeltaBackend {
            full: AtomicUsize,
            delta: AtomicUsize,
        }
        impl Backend for DeltaBackend {
            fn request(&self, _: ClientRequest) {}
            fn history(&self, _: &SessionId) -> History {
                assert_eq!(self.full.fetch_add(1, Ordering::SeqCst), 0);
                prior_history("s1")
            }
            fn history_after(
                &self,
                _: &SessionId,
                _: &str,
            ) -> Option<Vec<std::sync::Arc<rness_protocol::events::Envelope>>> {
                if self.delta.fetch_add(1, Ordering::SeqCst) == 0 {
                    let mut event = prior_history("s1").envelopes[1].clone();
                    std::sync::Arc::make_mut(&mut event).id = "new-event".into();
                    Some(vec![event])
                } else {
                    Some(vec![])
                }
            }
        }
        let backend = Arc::new(DeltaBackend {
            full: AtomicUsize::new(0),
            delta: AtomicUsize::new(0),
        });
        let mut app = App::new(
            Model::new("s1".into(), "fake".into()),
            Slots::default(),
            backend.clone(),
        );
        app.reconcile();
        let visits = app.model.projection_visits;
        app.reconcile();
        assert_eq!(app.model.projection_visits, visits + 1);
        app.reconcile();
        assert_eq!(app.model.projection_visits, visits + 1);
        assert_eq!(backend.full.load(Ordering::SeqCst), 1);
        assert_eq!(backend.delta.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn unchanged_reconcile_retains_render_revision() {
        let mut model = Model::new("s1".into(), "fake".into());
        let history = prior_history("s1");
        model.load_history(&history);
        let revision = model.history_revision;
        model.load_history(&history);
        assert_eq!(model.history_revision, revision);
        model.entries.push(Entry::Notice("temporary".into()));
        model.load_history(&history);
        assert_eq!(model.history_revision, revision + 1);
    }

    #[test]
    fn reopened_session_hydrates_entries_from_history() {
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut app = App::new(
            Model::new("s1".into(), "claude-sonnet-4-5".into()),
            Slots::default(),
            backend,
        );
        assert!(app.model.entries.is_empty());

        app.reconcile(); // what run() does on startup

        assert_eq!(app.model.entries.len(), 4);
        assert!(matches!(&app.model.entries[0], Entry::User { .. }));
        assert!(matches!(&app.model.entries[1], Entry::Assistant { .. }));
        let Entry::ToolResult { name, output, .. } = &app.model.entries[2] else {
            panic!("expected tool result: {:?}", app.model.entries[2]);
        };
        assert_eq!(name, "Write");
        assert_eq!(output, "wrote foo.txt");
        let Entry::Assistant { content, .. } = &app.model.entries[3] else {
            panic!("expected assistant: {:?}", app.model.entries[3]);
        };
        assert_eq!(
            content,
            &vec![ContentPart::Text {
                text: "listo".into()
            }]
        );
    }

    #[test]
    fn app_default_cannot_replace_escape_but_user_override_can() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut slots = Slots::default();
        let apps = crate::modules::ext_apps::install(&mut slots);
        apps.set_apps(vec![crate::modules::ext_apps::AppInfo {
            name: "review".into(),
            slot: crate::slots::SIDEBAR.into(),
            title: "Review".into(),
            keymap: Some("f6".into()),
            ..Default::default()
        }]);
        let mut app = App::new(Model::new("s1".into(), "m".into()), slots, backend);
        app.apps = Some(apps.clone());
        apps.track_input_epoch(app.input_epoch.clone());
        let before = app.input_epoch.load(std::sync::atomic::Ordering::SeqCst);
        apps.close();
        assert!(app.input_epoch.load(std::sync::atomic::Ordering::SeqCst) > before);
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        let mut binding = ScopedBinding {
            owner: "review".into(),
            scope: Scope::App("review".into()),
            chord: crate::keys::Chord::parse("esc").unwrap(),
            action: "review.inspect".into(),
            layer: BindingLayer::PluginDefault,
        };
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[binding.clone()]).unwrap();
        crate::modules::ext_apps::handle_global_key(
            &apps,
            &KeyEvent::from(crossterm::event::KeyCode::F(6)),
        );
        app.route_key(KeyEvent::from(crossterm::event::KeyCode::Esc));
        assert!(apps.active().is_none());
        assert!(rx.try_recv().is_err());
        binding.layer = BindingLayer::User;
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[binding]).unwrap();
        crate::modules::ext_apps::handle_global_key(
            &apps,
            &KeyEvent::from(crossterm::event::KeyCode::F(6)),
        );
        app.route_key(KeyEvent::from(crossterm::event::KeyCode::Esc));
        assert_eq!(apps.active().as_deref(), Some("review"));
        assert_eq!(rx.try_recv().unwrap().name, "review.inspect");
    }

    #[test]
    fn messagebox_core_precedes_plugin_default_but_not_user_override() {
        use crate::component::{Component, Ctx, KeyOutcome};
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        struct MessageControl;
        impl Component for MessageControl {
            fn name(&self) -> &str {
                "message-control"
            }
            fn height(&self, _: &Ctx<'_>, _: u16) -> Option<u16> {
                None
            }
            fn render(
                &mut self,
                _: &Ctx<'_>,
                _: ratatui::layout::Rect,
                _: &mut ratatui::buffer::Buffer,
            ) {
            }
            fn on_key(&mut self, _: &Ctx<'_>, _: KeyEvent) -> KeyOutcome {
                KeyOutcome::act(vec![Action::ScrollUp(1)])
            }
        }
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        slots.mount(crate::slots::MESSAGE_BODY, 0, Box::new(MessageControl));
        let mut app = App::new(Model::new("s1".into(), "m".into()), slots, backend);
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        let mut binding = ScopedBinding {
            owner: "review".into(),
            scope: Scope::Messagebox,
            chord: crate::keys::Chord::parse("f6").unwrap(),
            action: "review.inspect".into(),
            layer: BindingLayer::PluginDefault,
        };
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[binding.clone()]).unwrap();
        assert!(matches!(
            app.route_key(KeyEvent::from(crossterm::event::KeyCode::F(6)))
                .as_slice(),
            [Action::ScrollUp(1)]
        ));
        assert!(rx.try_recv().is_err());
        binding.layer = BindingLayer::User;
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[binding]).unwrap();
        assert!(app
            .route_key(KeyEvent::from(crossterm::event::KeyCode::F(6)))
            .is_empty());
        assert_eq!(rx.try_recv().unwrap().name, "review.inspect");
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[
            ScopedBinding {
                owner: "prompt".into(),
                scope: Scope::Promptbox,
                chord: crate::keys::Chord::parse("f6").unwrap(),
                action: "prompt.inspect".into(),
                layer: BindingLayer::PluginDefault,
            },
            ScopedBinding {
                owner: "global".into(),
                scope: Scope::Global,
                chord: crate::keys::Chord::parse("f6").unwrap(),
                action: "global.inspect".into(),
                layer: BindingLayer::User,
            },
        ])
        .unwrap();
        assert!(app
            .route_key(KeyEvent::from(crossterm::event::KeyCode::F(6)))
            .is_empty());
        assert_eq!(rx.try_recv().unwrap().name, "prompt.inspect");
    }

    #[test]
    fn scoped_completion_accept_and_app_close_support_remap_and_disable() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let apps = crate::modules::ext_apps::install(&mut slots);
        apps.set_apps(vec![crate::modules::ext_apps::AppInfo {
            name: "review".into(),
            slot: crate::slots::SIDEBAR.into(),
            title: "Review".into(),
            keymap: Some("f6".into()),
            ..Default::default()
        }]);
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            slots,
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        app.apps = Some(apps.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(
            &[
                (Scope::Promptbox, "enter", "core.promptbox.noop"),
                (Scope::Promptbox, "f8", "core.promptbox.completion_accept"),
                (Scope::App("review".into()), "esc", "core.app.noop"),
                (Scope::App("review".into()), "f9", "core.app.close"),
            ]
            .into_iter()
            .map(|(scope, key, action)| ScopedBinding {
                owner: "core".into(),
                scope,
                chord: crate::keys::Chord::parse(key).unwrap(),
                action: action.into(),
                layer: BindingLayer::User,
            })
            .collect::<Vec<_>>(),
        )
        .unwrap();
        for c in "/un".chars() {
            app.route_key(KeyEvent::from(KeyCode::Char(c)));
        }
        assert!(app.route_key(KeyEvent::from(KeyCode::Enter)).is_empty());
        assert!(
            matches!(app.route_key(KeyEvent::from(KeyCode::F(8))).as_slice(), [Action::Complete(text)] if text == "/unload ")
        );
        app.route_key(KeyEvent::from(KeyCode::F(6)));
        assert_eq!(apps.active().as_deref(), Some("review"));
        app.route_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(apps.active().as_deref(), Some("review"));
        app.route_key(KeyEvent::from(KeyCode::F(9)));
        assert!(apps.active().is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn effective_help_does_not_advertise_disabled_core_submit() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            slots,
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[ScopedBinding {
            owner: "core".into(),
            scope: Scope::Promptbox,
            chord: crate::keys::Chord::parse("enter").unwrap(),
            action: "core.promptbox.noop".into(),
            layer: BindingLayer::User,
        }])
        .unwrap();
        app.apply(Action::Submit("/help bindings".into()));
        let Some(Entry::Notice(help)) = app.model.entries.last() else {
            panic!("missing help")
        };
        assert!(help.contains("core.promptbox.noop"));
        assert!(
            !help.contains("→ submit (when applicable)"),
            "disabled submit is still advertised"
        );
    }

    #[test]
    fn queue_and_steer_core_remaps_and_plugin_batches_submit_drafts() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        struct Capture(std::sync::Mutex<Vec<ClientRequest>>);
        impl Backend for Capture {
            fn request(&self, request: ClientRequest) {
                self.0.lock().unwrap().push(request);
            }
            fn history(&self, _: &SessionId) -> History {
                prior_history("s")
            }
        }
        let backend = Arc::new(Capture(Default::default()));
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let mut app = App::new(Model::new("s".into(), "m".into()), slots, backend.clone());
        let (tx, _rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(
            &[
                ("enter", "core.promptbox.steer"),
                ("f8", "core.promptbox.queue"),
            ]
            .into_iter()
            .map(|(key, action)| ScopedBinding {
                owner: "core".into(),
                scope: Scope::Promptbox,
                chord: crate::keys::Chord::parse(key).unwrap(),
                action: action.into(),
                layer: BindingLayer::User,
            })
            .collect::<Vec<_>>(),
        )
        .unwrap();
        app.route_key(KeyEvent::from(KeyCode::Char('s')));
        assert!(
            matches!(app.route_key(KeyEvent::from(KeyCode::Enter)).as_slice(), [Action::Steer(text)] if text == "s")
        );
        app.route_key(KeyEvent::from(KeyCode::Char('q')));
        assert!(
            matches!(app.route_key(KeyEvent::from(KeyCode::F(8))).as_slice(), [Action::Submit(text)] if text == "q")
        );
        for (operation, intent) in [
            (PluginOperation::QueuePrompt, UserIntent::Followup),
            (PluginOperation::SteerPrompt, UserIntent::Steer),
        ] {
            let request = PluginActionRequest {
                input_epoch: app.input_epoch.load(std::sync::atomic::Ordering::SeqCst),
                app: None,
                generation: app
                    .plugin_generation
                    .load(std::sync::atomic::Ordering::SeqCst),
                name: "delivery".into(),
                session: "s".into(),
                epoch: app.model.history_epoch,
            };
            app.apply(Action::PluginBatch {
                request,
                operations: vec![PluginOperation::InsertPrompt("draft".into()), operation],
            });
            assert!(
                matches!(backend.0.lock().unwrap().last(), Some(ClientRequest::Send { intent: actual, content, .. })
                if *actual == intent && matches!(content.as_slice(), [ContentPart::Text { text }] if text == "draft"))
            );
        }
        let request = PluginActionRequest {
            input_epoch: app.input_epoch.load(std::sync::atomic::Ordering::SeqCst) + 1,
            app: None,
            generation: app
                .plugin_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            name: "delivery".into(),
            session: "s".into(),
            epoch: app.model.history_epoch,
        };
        app.apply(Action::PluginBatch {
            request,
            operations: vec![
                PluginOperation::InsertPrompt("stale".into()),
                PluginOperation::SteerPrompt,
            ],
        });
        assert_eq!(backend.0.lock().unwrap().len(), 2);
    }

    #[test]
    fn scoped_core_submit_and_noop_override_editor_defaults() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            slots,
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(
            &[
                ("enter", "core.promptbox.noop"),
                ("f8", "core.promptbox.submit"),
            ]
            .into_iter()
            .map(|(key, action)| ScopedBinding {
                owner: "core".into(),
                scope: Scope::Promptbox,
                chord: crate::keys::Chord::parse(key).unwrap(),
                action: action.into(),
                layer: BindingLayer::User,
            })
            .collect::<Vec<_>>(),
        )
        .unwrap();
        app.route_key(KeyEvent::from(KeyCode::Char('x')));
        assert!(app.route_key(KeyEvent::from(KeyCode::Enter)).is_empty());
        assert!(
            matches!(app.route_key(KeyEvent::from(KeyCode::F(8))).as_slice(), [Action::Submit(text)] if text == "x")
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn active_sidebar_mapping_precedes_global_app_toggle() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let apps = crate::modules::ext_apps::install(&mut slots);
        apps.set_apps(vec![crate::modules::ext_apps::AppInfo {
            name: "review".into(),
            slot: crate::slots::SIDEBAR.into(),
            title: "Review".into(),
            keymap: Some("f6".into()),
            ..Default::default()
        }]);
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            slots,
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        app.apps = Some(apps.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[ScopedBinding {
            owner: "review".into(),
            scope: Scope::App("review".into()),
            chord: crate::keys::Chord::parse("f6").unwrap(),
            action: "review.inspect".into(),
            layer: BindingLayer::User,
        }])
        .unwrap();
        app.route_key(KeyEvent::from(KeyCode::F(6)));
        let activation = apps.activation();
        app.route_key(KeyEvent::from(KeyCode::F(6)));
        assert_eq!(apps.activation(), activation);
        assert_eq!(rx.try_recv().unwrap().name, "review.inspect");
        assert!(app.route_key(KeyEvent::from(KeyCode::Enter)).is_empty());
    }

    #[test]
    fn app_scoped_plugin_batch_refreshes_only_current_open_activation() {
        use crate::modules::ext_apps::{AppEvent, AppInfo};
        use std::sync::atomic::Ordering;

        for case in [
            "empty",
            "insert",
            "close",
            "invalid",
            "input",
            "runtime",
            "session",
            "history",
            "activation",
            "reopened",
            "closed",
        ] {
            let mut slots = Slots::default();
            crate::modules::input::install(&mut slots);
            let apps = crate::modules::ext_apps::install(&mut slots);
            apps.set_apps(vec![AppInfo {
                name: "review".into(),
                slot: crate::slots::SIDEBAR.into(),
                title: "Review".into(),
                ..Default::default()
            }]);
            let mut app = App::new(
                Model::new("s1".into(), "m".into()),
                slots,
                Arc::new(FakeBackend {
                    history: prior_history("s1"),
                }),
            );
            app.apps = Some(apps.clone());
            apps.track_input_epoch(app.input_epoch.clone());
            let (tx, mut rx) = mpsc::unbounded_channel();
            apps.connect(tx);
            assert!(apps.open("review"));
            assert_eq!(rx.try_recv().unwrap(), AppEvent::Shown("review".into()));
            let mut request = PluginActionRequest {
                input_epoch: app.input_epoch.load(Ordering::SeqCst),
                app: Some(("review".into(), apps.activation().1)),
                generation: app.plugin_generation.load(Ordering::SeqCst),
                name: "review.inspect".into(),
                session: app.model.session.clone(),
                epoch: app.model.history_epoch,
            };
            let operations = match case {
                "insert" => vec![PluginOperation::InsertPrompt("updated".into())],
                "close" => vec![PluginOperation::CloseApp("review".into())],
                "invalid" => vec![PluginOperation::CloseApp("other".into())],
                "input" => {
                    request.input_epoch += 1;
                    vec![]
                }
                "runtime" => {
                    request.generation += 1;
                    vec![]
                }
                "session" => {
                    request.session = "s2".into();
                    vec![]
                }
                "history" => {
                    request.epoch += 1;
                    vec![]
                }
                "activation" => {
                    request.app.as_mut().unwrap().1 += 1;
                    vec![]
                }
                "reopened" => {
                    assert!(apps.open("review"));
                    assert_eq!(rx.try_recv().unwrap(), AppEvent::Shown("review".into()));
                    vec![]
                }
                "closed" => {
                    apps.close();
                    vec![]
                }
                _ => vec![],
            };
            app.apply(Action::PluginBatch {
                request,
                operations,
            });
            if matches!(case, "empty" | "insert") {
                assert_eq!(
                    rx.try_recv().unwrap(),
                    AppEvent::Shown("review".into()),
                    "{case}"
                );
            }
            assert!(rx.try_recv().is_err(), "unexpected refresh for {case}");
            if case == "close" {
                assert!(apps.active().is_none());
            }
            if case == "insert" {
                apps.close();
                assert!(matches!(
                    app.route_key(KeyEvent::from(crossterm::event::KeyCode::Enter)).as_slice(),
                    [Action::Submit(text)] if text == "updated"
                ));
            }
        }
    }

    #[test]
    fn plugin_batch_validates_all_operations_before_mutation() {
        use crossterm::event::KeyCode;
        for invalid in [false, true] {
            let mut slots = Slots::default();
            crate::modules::input::install(&mut slots);
            let apps = crate::modules::ext_apps::install(&mut slots);
            apps.set_apps(vec![crate::modules::ext_apps::AppInfo {
                name: "review".into(),
                slot: crate::slots::SIDEBAR.into(),
                title: "Review".into(),
                keymap: Some("f6".into()),
                ..Default::default()
            }]);
            let mut app = App::new(
                Model::new("s1".into(), "m".into()),
                slots,
                Arc::new(FakeBackend {
                    history: prior_history("s1"),
                }),
            );
            app.apps = Some(apps.clone());
            apps.track_input_epoch(app.input_epoch.clone());
            crate::modules::ext_apps::handle_global_key(&apps, &KeyEvent::from(KeyCode::F(6)));
            let request = PluginActionRequest {
                input_epoch: app.input_epoch.load(std::sync::atomic::Ordering::SeqCst),
                app: Some(("review".into(), apps.activation().1)),
                generation: 0,
                name: "review.insert".into(),
                session: "s1".into(),
                epoch: app.model.history_epoch,
            };
            app.apply(Action::PluginBatch {
                request,
                operations: vec![
                    PluginOperation::InsertPrompt("one".into()),
                    PluginOperation::CloseApp(if invalid { "other" } else { "review" }.into()),
                    PluginOperation::InsertPrompt("two".into()),
                ],
            });
            assert_eq!(apps.active().is_some(), invalid);
            if invalid {
                apps.close();
            }
            let actions = app.route_key(KeyEvent::from(KeyCode::Enter));
            if invalid {
                assert!(!actions
                    .iter()
                    .any(|a| matches!(a, Action::Submit(text) if text.contains("one"))));
            } else {
                assert!(
                    matches!(actions.as_slice(), [Action::Submit(text)] if text == "onetwo"),
                    "{actions:?}"
                );
            }
        }
    }

    #[test]
    fn binding_help_reports_resolved_actions_without_submitting() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            Slots::default(),
            backend,
        );
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[ScopedBinding {
            owner: "review".into(),
            scope: Scope::Promptbox,
            chord: crate::keys::Chord::parse("f8").unwrap(),
            action: "review.inspect".into(),
            layer: BindingLayer::User,
        }])
        .unwrap();
        app.apply(Action::Submit("/help bindings".into()));
        assert!(
            matches!(app.model.entries.last(), Some(Entry::Notice(text)) if text.contains("review.inspect") && text.contains("Promptbox"))
        );
        assert!(!app.model.busy);
    }

    #[test]
    fn plugin_defaults_preserve_editor_input_but_user_mapping_overrides() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let mut app = App::new(Model::new("s1".into(), "m".into()), slots, backend);
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        let mut binding = ScopedBinding {
            owner: "review".into(),
            scope: Scope::Promptbox,
            chord: crate::keys::Chord::parse("j").unwrap(),
            action: "review.inspect".into(),
            layer: BindingLayer::PluginDefault,
        };
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[binding.clone()]).unwrap();
        app.route_key(KeyEvent::from(KeyCode::Char('j')));
        assert!(rx.try_recv().is_err());
        binding.layer = BindingLayer::User;
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[binding]).unwrap();
        app.route_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(rx.try_recv().unwrap().name, "review.inspect");
        let actions = app.route_key(KeyEvent::from(KeyCode::Enter));
        assert!(matches!(actions.as_slice(), [Action::Submit(text)] if text == "j"));
    }

    #[test]
    fn messagebox_plugin_shortcuts_do_not_capture_prompt_text() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let mut app = App::new(Model::new("s1".into(), "m".into()), slots, backend);
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(
            &["j", "f6"]
                .into_iter()
                .map(|key| ScopedBinding {
                    owner: "review".into(),
                    scope: Scope::Messagebox,
                    chord: crate::keys::Chord::parse(key).unwrap(),
                    action: "review.inspect".into(),
                    layer: BindingLayer::User,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(app.route_key(KeyEvent::from(KeyCode::Char('j'))).is_empty());
        assert!(rx.try_recv().is_err());
        assert!(app.route_key(KeyEvent::from(KeyCode::F(6))).is_empty());
        assert_eq!(rx.try_recv().unwrap().name, "review.inspect");
        let actions = app.route_key(KeyEvent::from(KeyCode::Enter));
        assert!(matches!(actions.as_slice(), [Action::Submit(text)] if text == "j"));
    }

    #[test]
    fn plugin_prompt_action_dispatch_and_stale_result_guard() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let mut app = App::new(Model::new("s1".into(), "m".into()), slots, backend);
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[ScopedBinding {
            owner: "review".into(),
            scope: Scope::Promptbox,
            chord: crate::keys::Chord::parse("f6").unwrap(),
            action: "review.insert".into(),
            layer: BindingLayer::User,
        }])
        .unwrap();
        assert!(app.route_key(KeyEvent::from(KeyCode::F(6))).is_empty());
        let request = rx.try_recv().unwrap();
        assert_eq!(request.name, "review.insert");
        app.apply(Action::PluginPromptInsert {
            input_epoch: request.input_epoch,
            session: "s1".into(),
            epoch: request.epoch,
            generation: request.generation + 1,
            text: "stale".into(),
        });
        app.apply(Action::PluginPromptInsert {
            input_epoch: request.input_epoch,
            session: "other".into(),
            epoch: request.epoch,
            generation: request.generation,
            text: "wrong".into(),
        });
        app.apply(Action::PluginPromptInsert {
            input_epoch: request.input_epoch,
            session: request.session,
            epoch: request.epoch,
            generation: request.generation,
            text: "review".into(),
        });
        let actions = app.route_key(KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(actions.as_slice(), [Action::Submit(text)] if text == "review"),
            "{actions:?}"
        );
    }

    #[test]
    fn non_input_transitions_expire_pending_prompt_operations() {
        use crossterm::event::KeyCode;
        for transition in [
            Action::SwitchSession("s1".into()),
            Action::Custom("input:prompt-edited".into(), serde_json::json!({"text":""})),
            Action::ResolveApproval(rness_protocol::api::ApprovalDecision::Allowed),
        ] {
            let mut slots = Slots::default();
            crate::modules::input::install(&mut slots);
            let mut app = App::new(
                Model::new("s1".into(), "m".into()),
                slots,
                Arc::new(FakeBackend {
                    history: prior_history("s1"),
                }),
            );
            let epoch = app.input_epoch.load(std::sync::atomic::Ordering::SeqCst);
            app.apply(transition);
            assert!(app.input_epoch.load(std::sync::atomic::Ordering::SeqCst) > epoch);
            app.apply(Action::PluginPromptInsert {
                input_epoch: epoch,
                session: "s1".into(),
                epoch: app.model.history_epoch,
                generation: 0,
                text: "stale".into(),
            });
            let actions = app.route_key(KeyEvent::from(KeyCode::Enter));
            assert!(!actions
                .iter()
                .any(|a| matches!(a, Action::Submit(text) if text.contains("stale"))));
        }
    }

    #[test]
    fn global_user_mapping_cannot_capture_prompt_typing() {
        use crate::keymaps::{BindingLayer, Scope, ScopedBinding, ScopedKeymap};
        use crossterm::event::KeyCode;
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        let mut app = App::new(
            Model::new("s1".into(), "m".into()),
            slots,
            Arc::new(FakeBackend {
                history: prior_history("s1"),
            }),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.plugin_actions = Some(tx);
        *app.plugin_keymap.write().unwrap() = ScopedKeymap::resolve(&[ScopedBinding {
            owner: "review".into(),
            scope: Scope::Global,
            chord: crate::keys::Chord::parse("j").unwrap(),
            action: "review.inspect".into(),
            layer: BindingLayer::User,
        }])
        .unwrap();
        app.route_key(KeyEvent::from(KeyCode::Char('j')));
        assert!(rx.try_recv().is_err());
        assert!(
            matches!(app.route_key(KeyEvent::from(KeyCode::Enter)).as_slice(), [Action::Submit(text)] if text == "j")
        );
    }

    #[test]
    fn approval_overlay_closes_when_the_engine_withdraws_the_question() {
        use crate::modules::approval::{self, PendingApproval};
        use crossterm::event::{KeyCode, KeyEvent};
        use rness_protocol::api::{ApprovalDecision, ApprovalRequest};

        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        approval::install(&mut slots);
        let mut app = App::new(Model::new("s1".into(), "m".into()), slots, backend);
        assert!(!app.drop_withdrawn_approval(), "nothing pending");

        let pending = |call: &str| {
            let (respond, answered) = tokio::sync::oneshot::channel::<ApprovalDecision>();
            (
                PendingApproval {
                    request: ApprovalRequest {
                        session: "s1".into(),
                        call: call.into(),
                        tool: "Bash".into(),
                        args: serde_json::json!({"command": "ls"}).into(),
                        reason: None,
                    },
                    respond,
                },
                answered,
            )
        };

        // Still awaited: the overlay stays and owns the keys.
        let (first, _alive) = pending("c1");
        app.model.pending_approval = Some(first);
        assert!(!app.drop_withdrawn_approval());
        assert!(app.model.pending_approval.is_some());

        // The engine dropped its end (answered remotely): the overlay closes
        // and focus returns to the editor.
        let (second, answered) = pending("c2");
        app.model.pending_approval = Some(second);
        drop(answered);
        let epoch = app.input_epoch.load(std::sync::atomic::Ordering::SeqCst);
        assert!(app.drop_withdrawn_approval());
        assert!(app.model.pending_approval.is_none());
        assert_eq!(
            app.input_epoch.load(std::sync::atomic::Ordering::SeqCst),
            epoch + 1
        );
        assert!(app.route_key(KeyEvent::from(KeyCode::Char('y'))).is_empty());
    }

    #[test]
    fn pending_approval_routes_keys_to_overlay_and_resolves() {
        use crate::modules::approval::{self, PendingApproval};
        use crossterm::event::{KeyCode, KeyEvent};
        use rness_protocol::api::{ApprovalDecision, ApprovalRequest};

        let backend = Arc::new(FakeBackend {
            history: prior_history("s1"),
        });
        let mut slots = Slots::default();
        crate::modules::input::install(&mut slots);
        approval::install(&mut slots);
        let mut app = App::new(Model::new("s1".into(), "m".into()), slots, backend);

        // No question pending: keys go to the input editor, not the overlay.
        let actions = app.route_key(KeyEvent::from(KeyCode::Char('y')));
        assert!(actions.is_empty(), "editor consumes typing: {actions:?}");

        // Publish a question — the overlay selects itself (chain pattern).
        let (respond, mut answered) = tokio::sync::oneshot::channel();
        app.model.pending_approval = Some(PendingApproval {
            request: ApprovalRequest {
                session: "s1".into(),
                call: "c1".into(),
                tool: "Bash".into(),
                args: serde_json::json!({"command": "rm -rf /tmp/x"}).into(),
                reason: None,
            },
            respond,
        });

        let actions = app.route_key(KeyEvent::from(KeyCode::Char('y')));
        assert!(
            matches!(
                actions[..],
                [Action::ResolveApproval(ApprovalDecision::Allowed)]
            ),
            "overlay owns focus while pending: {actions:?}"
        );
        for a in actions {
            app.apply(a);
        }
        assert!(
            app.model.pending_approval.is_none(),
            "resolved clears the question"
        );
        assert_eq!(answered.try_recv(), Ok(ApprovalDecision::Allowed));

        // Gone: focus falls back to the editor.
        let actions = app.route_key(KeyEvent::from(KeyCode::Char('y')));
        assert!(actions.is_empty());
    }
}
