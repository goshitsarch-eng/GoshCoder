//! Session lifecycle glue for the agent runtime.
//!
//! This module deliberately sits above [`crate::sessionlog`]: the log owns
//! the pi-compatible file format, while `SessionRuntime` owns selection,
//! restoration, and the subscription that turns agent events into durable
//! entries. It has no catalog, tool-discovery, or resource dependencies.
//! Callers provide models and callbacks through [`SessionOptions`].

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as StdError,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    agent, config, llm,
    sessionlog::{self, Entry, Header, LoadReport, SessionError, SessionInfo, Store, Tree, Writer},
};

/// Resolves a model recorded in a session without coupling session handling to
/// a generated catalog. Returning `Ok(None)` asks the runtime to use its
/// configured fallback model instead.
pub type ModelResolver = Arc<
    dyn Fn(&str, &str) -> std::result::Result<Option<llm::Model>, String> + Send + Sync + 'static,
>;

/// Receives recoverable session notices, such as a repaired log tail or a
/// recorder that stopped after an I/O failure.
pub type SessionNoticeCallback = Arc<dyn Fn(SessionNotice) + Send + Sync + 'static>;

/// The way an initial runtime chooses its session file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SessionSelection {
    /// Start a fresh, writable session.
    #[default]
    New,
    /// Reopen the most recent session in this workspace, or start a new one.
    Continue,
    /// Resolve an existing path, exact ID, or unambiguous ID prefix. A missing
    /// bare ID creates a new session with that ID.
    Session(String),
    /// Copy a source session's selected path into a new writable session.
    Fork {
        /// A path, exact ID, or unambiguous ID prefix for the source session.
        source: String,
        /// Optional entry ID at which to stop copying the source branch.
        at: Option<String>,
    },
    /// Run the agent without creating, opening, or recording a session.
    NoSession,
}

/// Construction inputs for [`SessionRuntime`].
///
/// `model`, `tools`, and `responder` form the agent's initial state. If a
/// resumed session recorded a model, `available_models` and `model_resolver`
/// are consulted unless `model_is_explicit` is set. This leaves model catalog
/// ownership with the later chat integration.
#[derive(Clone)]
pub struct SessionOptions {
    /// Workspace associated with the session shard and session header.
    pub cwd: PathBuf,
    /// Overrides [`config::sessions_dir`]. Supplying this makes embedding and
    /// temporary-directory tests independent from process environment state.
    pub sessions_dir: Option<PathBuf>,
    /// Selects a new, existing, continued, forked, or absent session.
    pub selection: SessionSelection,
    /// Open a selected existing session without an exclusive writer claim.
    pub read_only: bool,
    /// Optional display name to append after opening a writable session.
    pub name: Option<String>,

    /// Initial agent system prompt.
    pub system_prompt: String,
    /// Fallback model, used for new sessions and when a recorded model cannot
    /// be resolved by the caller.
    pub model: llm::Model,
    /// Preserves an intentional model override instead of applying a resumed
    /// model to a newly constructed agent.
    pub model_is_explicit: bool,
    /// Models already known to the caller. They are checked before
    /// `model_resolver`.
    pub available_models: Vec<llm::Model>,
    /// Optional catalog-independent lookup for a model recorded in a session.
    pub model_resolver: Option<ModelResolver>,
    /// Fallback thinking level for a new session.
    pub thinking_level: llm::ThinkingLevel,
    /// Initial tools for a newly constructed agent.
    pub tools: Vec<agent::Tool>,
    /// Provider callback for a newly constructed agent.
    pub responder: Option<agent::AssistantResponder>,
    pub steering_mode: agent::QueueMode,
    pub follow_up_mode: agent::QueueMode,
    pub tool_execution: agent::ToolExecutionMode,
    /// Optional non-UI notice delivery callback.
    pub on_notice: Option<SessionNoticeCallback>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            sessions_dir: None,
            selection: SessionSelection::New,
            read_only: false,
            name: None,
            system_prompt: String::new(),
            model: llm::Model::default(),
            model_is_explicit: false,
            available_models: Vec::new(),
            model_resolver: None,
            thinking_level: llm::THINKING_OFF.to_owned(),
            tools: Vec::new(),
            responder: None,
            steering_mode: agent::QueueMode::OneAtATime,
            follow_up_mode: agent::QueueMode::OneAtATime,
            tool_execution: agent::ToolExecutionMode::Parallel,
            on_notice: None,
        }
    }
}

/// A non-fatal condition that a frontend may render once.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionNotice {
    pub kind: String,
    pub text: String,
}

/// Cloneable, thread-safe access to the active session's custom-entry writer.
///
/// Integrations use this instead of retaining a `SessionRuntime` reference in
/// callbacks that can outlive a single terminal draw. It silently represents
/// a no-session runtime through [`Self::recording`], while actual active-write
/// failures retain the normal recorder diagnostics.
#[derive(Clone)]
pub struct SessionCustomRecorder {
    recorder: Recorder,
}

impl SessionCustomRecorder {
    /// Returns whether a writable session log is currently available.
    pub fn recording(&self) -> bool {
        self.recorder.recording() && !self.recorder.read_only()
    }

    /// Appends one pi-compatible custom entry.
    pub fn record(&self, custom_type: impl Into<String>, data: Value) -> Result<String> {
        self.recorder.append(Entry {
            kind: sessionlog::TYPE_CUSTOM.to_owned(),
            custom_type: custom_type.into(),
            data: Some(data),
            ..Entry::default()
        })
    }

    /// Every `custom_type` payload on the current branch, oldest first.
    pub fn custom_values(&self, custom_type: &str) -> Vec<Value> {
        self.recorder
            .with_tree(|tree| {
                tree.path(tree.leaf())
                    .into_iter()
                    .filter(|entry| {
                        entry.kind == sessionlog::TYPE_CUSTOM && entry.custom_type == custom_type
                    })
                    .filter_map(|entry| entry.data.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Cloneable notice sink for integration callbacks.
///
/// Background integrations must not write directly to stderr while Ratatui
/// owns the terminal. They enqueue notices here and the active frontend drains
/// them alongside ordinary session notices.
#[derive(Clone)]
pub struct SessionNoticeSender {
    notices: NoticeSink,
}

impl SessionNoticeSender {
    pub fn push(&self, kind: impl Into<String>, text: impl Into<String>) {
        self.notices.push(kind, text);
    }

    /// A sender that only collects, for tests of code that reports notices.
    #[cfg(test)]
    pub fn collecting() -> (Self, Arc<Mutex<Vec<SessionNotice>>>) {
        let sink = NoticeSink::new(None);
        let notices = Arc::clone(&sink.notices);
        (Self { notices: sink }, notices)
    }
}

/// Identifies the current session without leaking its writer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionHandle {
    pub id: String,
    pub path: PathBuf,
    pub read_only: bool,
}

/// A selectable user message anywhere in the session tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchPoint {
    /// One-based position used by chat commands and UI pickers.
    pub index: usize,
    pub id: String,
    /// The first line, shortened for listings.
    pub text: String,
    /// The whole message, which a rewind hands back to the editor.
    pub prompt: String,
    pub label: Option<String>,
    pub children: usize,
    /// The last user message on the current path.
    pub current: bool,
    /// Whether the point is on the current path rather than an abandoned
    /// branch.
    pub on_path: bool,
    /// Nesting under the forks above it, for an indented tree listing.
    pub depth: usize,
}

/// Metadata stored in a pi-compatible compaction entry.
///
/// Rust's current `llm::Message` model has no dedicated compaction marker, so
/// restored compactions are also represented as synthetic user messages in
/// [`RestoredSession::messages`]. The original fields remain available here
/// for future context accounting and UI work.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionSummary {
    pub summary: String,
    pub tokens_before: u64,
    pub cost_before: f64,
    pub retained_messages: usize,
    pub timestamp: i64,
}

impl Default for CompactionSummary {
    fn default() -> Self {
        Self {
            summary: String::new(),
            tokens_before: 0,
            cost_before: 0.0,
            retained_messages: 0,
            timestamp: 0,
        }
    }
}

/// The projection of one selected session branch back into agent state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RestoredSession {
    /// Agent-compatible context. Compaction markers become synthetic summary
    /// user messages before their retained messages.
    pub messages: Vec<llm::Message>,
    /// Provider recorded by the final explicit model change, or inferred from
    /// the latest assistant message when old logs have no model-change entry.
    pub provider: String,
    /// Model ID paired with [`Self::provider`].
    pub model_id: String,
    /// Last recorded thinking level on the complete selected path.
    pub thinking_level: llm::ThinkingLevel,
    /// Latest payload for every `customType` on the complete selected path.
    pub custom: BTreeMap<String, Value>,
    /// Compaction metadata on the projected context path.
    pub compactions: Vec<CompactionSummary>,
    /// Corrupt or unsupported message entries skipped during projection.
    pub warnings: Vec<String>,
}

impl RestoredSession {
    pub fn model_reference(&self) -> Option<(&str, &str)> {
        (!self.provider.is_empty() && !self.model_id.is_empty())
            .then_some((self.provider.as_str(), self.model_id.as_str()))
    }
}

/// Export representation produced by [`SessionRuntime::export`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    Jsonl,
    Markdown,
}

/// Errors from runtime-level policy and the underlying session store.
#[derive(Debug)]
pub enum SessionRuntimeError {
    Session(SessionError),
    Io(std::io::Error),
    InvalidOptions(String),
    /// A `/fork` or `/label` point outside the session's branch points.
    InvalidBranchPoint(String),
    NotRecording,
    Busy(String),
    AlreadyCurrentSession,
}

impl fmt::Display for SessionRuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => error.fmt(formatter),
            Self::Io(error) => error.fmt(formatter),
            Self::InvalidOptions(message) => {
                write!(formatter, "invalid session options: {message}")
            }
            Self::InvalidBranchPoint(message) => formatter.write_str(message),
            Self::NotRecording => formatter.write_str("this session is not being recorded"),
            Self::Busy(message) => formatter.write_str(message),
            Self::AlreadyCurrentSession => {
                formatter.write_str("that is already the current session")
            }
        }
    }
}

impl StdError for SessionRuntimeError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Session(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::InvalidOptions(_)
            | Self::InvalidBranchPoint(_)
            | Self::NotRecording
            | Self::Busy(_)
            | Self::AlreadyCurrentSession => None,
        }
    }
}

impl From<SessionError> for SessionRuntimeError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

impl From<std::io::Error> for SessionRuntimeError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

pub type Result<T> = std::result::Result<T, SessionRuntimeError>;

/// Owns an agent plus its session recorder subscription.
///
/// The recorder deliberately outlives writer swaps. The subscription captures
/// a stable `Recorder`, so `switch_to`, `clone_session`, and
/// `import_session` can replace only the writer without leaving future agent
/// events attached to a closed file.
pub struct SessionRuntime {
    store: Store,
    cwd: PathBuf,
    agent: agent::Agent,
    recorder: Recorder,
    subscription: Option<agent::Subscription>,
    notices: NoticeSink,
    model_selection: ModelSelection,
    resumed: bool,
}

impl SessionRuntime {
    /// Opens the selected log, restores it, constructs an agent, and subscribes
    /// recording before returning it to the caller.
    pub fn open(options: SessionOptions) -> Result<Self> {
        validate_options(&options)?;
        let store = Store::new(
            options
                .sessions_dir
                .clone()
                .unwrap_or_else(config::sessions_dir),
        );
        let opened = open_selected(&store, &options.cwd, &options)?;
        let mut model_notices = Vec::new();
        let model_selection = ModelSelection::from_options(&options);
        let model = model_selection.resolve(
            &opened.restored,
            options.model_is_explicit,
            &mut model_notices,
        );
        let thinking_level = restored_thinking(&options, &opened);
        let session_id = opened
            .writer
            .as_ref()
            .map(|writer| writer.id().to_owned())
            .unwrap_or_default();
        let agent = agent::Agent::new(agent::AgentOptions {
            initial_state: agent::InitialState {
                system_prompt: options.system_prompt.clone(),
                model,
                thinking_level,
                tools: options.tools.clone(),
                messages: opened.restored.messages.clone(),
                compactions: opened
                    .restored
                    .compactions
                    .iter()
                    .map(compaction_info)
                    .collect(),
            },
            responder: options.responder.clone(),
            steering_mode: options.steering_mode,
            follow_up_mode: options.follow_up_mode,
            tool_execution: options.tool_execution,
            session_id,
            cache_retention: None,
        });
        Self::finish_open(
            agent,
            store,
            options,
            opened,
            model_notices,
            model_selection,
        )
    }

    /// Attaches session recording to an already constructed agent.
    ///
    /// Restoration happens before the event subscription, so loading a
    /// transcript never writes it into the log a second time. The supplied
    /// agent keeps its responder and tool configuration; the options' model
    /// lookup policy is still used to restore the recorded model.
    pub fn attach(agent: agent::Agent, options: SessionOptions) -> Result<Self> {
        validate_options(&options)?;
        let store = Store::new(
            options
                .sessions_dir
                .clone()
                .unwrap_or_else(config::sessions_dir),
        );
        let opened = open_selected(&store, &options.cwd, &options)?;
        let mut model_notices = Vec::new();
        let model_selection = ModelSelection::from_options(&options);
        let model = model_selection.resolve(
            &opened.restored,
            options.model_is_explicit,
            &mut model_notices,
        );
        agent.set_context(
            opened.restored.messages.clone(),
            opened
                .restored
                .compactions
                .iter()
                .map(compaction_info)
                .collect(),
        );
        agent.set_model(model);
        agent.set_thinking_level(restored_thinking(&options, &opened));
        Self::finish_open(
            agent,
            store,
            options,
            opened,
            model_notices,
            model_selection,
        )
    }

    fn finish_open(
        agent: agent::Agent,
        store: Store,
        options: SessionOptions,
        opened: OpenedSession,
        mut model_notices: Vec<String>,
        model_selection: ModelSelection,
    ) -> Result<Self> {
        let notices = NoticeSink::new(options.on_notice.clone());
        for notice in opened.notices {
            notices.push("Session", notice);
        }
        for notice in model_notices.drain(..) {
            notices.push("Session", notice);
        }

        let recorder = Recorder::new(opened.writer, notices.clone());
        let subscription = recorder.has_writer().then(|| {
            let recorder = recorder.clone();
            agent.subscribe(move |event| bridge_agent_event(&recorder, event))
        });

        let runtime = Self {
            store,
            cwd: options.cwd,
            agent,
            recorder,
            subscription,
            notices,
            model_selection,
            resumed: opened.resumed,
        };
        if !runtime.resumed && runtime.recording() {
            runtime.record_initial_settings();
        }
        if let Some(name) = options.name {
            if runtime.recording() {
                runtime.set_name(name)?;
            } else if runtime.handle().is_some() {
                runtime.notices.push(
                    "Session",
                    "opened read-only; the requested session name was not saved",
                );
            }
        }
        Ok(runtime)
    }

    /// The runtime's agent. It is safe to clone [`agent::Agent`] for handles
    /// held by a UI; the recorder subscription remains owned by this runtime.
    pub fn agent(&self) -> &agent::Agent {
        &self.agent
    }

    /// Returns a callback-safe writer for integration-owned custom state.
    pub fn custom_recorder(&self) -> SessionCustomRecorder {
        SessionCustomRecorder {
            recorder: self.recorder.clone(),
        }
    }

    /// Returns a callback-safe notice sink for foreground and background
    /// integrations.
    pub fn notice_sender(&self) -> SessionNoticeSender {
        SessionNoticeSender {
            notices: self.notices.clone(),
        }
    }

    /// Returns whether opening selected an existing session branch.
    pub fn resumed(&self) -> bool {
        self.resumed
    }

    /// Returns the active session ID and path, if persistence is enabled.
    pub fn handle(&self) -> Option<SessionHandle> {
        self.recorder.handle()
    }

    pub fn id(&self) -> Option<String> {
        self.handle().map(|handle| handle.id)
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.handle().map(|handle| handle.path)
    }

    pub fn read_only(&self) -> bool {
        self.recorder.read_only()
    }

    /// Returns true only while completed events can still append to disk.
    pub fn recording(&self) -> bool {
        self.recorder.recording()
    }

    pub fn header(&self) -> Option<Header> {
        self.recorder.header()
    }

    /// A point-in-time snapshot of the complete tree, including abandoned
    /// branches and metadata entries. Prefer [`Self::with_tree`] for a
    /// lookup that does not need to outlive the call.
    pub fn tree(&self) -> Option<Tree> {
        self.recorder.snapshot()
    }

    /// Runs `inspect` against the live tree without copying it. Status lines
    /// ask for the name and title on every frame, where cloning a long
    /// session's tree was the dominant cost.
    pub fn with_tree<T>(&self, inspect: impl FnOnce(&Tree) -> T) -> Option<T> {
        self.recorder.with_tree(inspect)
    }

    /// Reprojects the current tree. It reflects resets, branches, labels, and
    /// direct compaction recording that happened after startup.
    pub fn restored(&self) -> RestoredSession {
        self.with_tree(|tree| restore_from_tree(tree, tree.leaf()))
            .unwrap_or_default()
    }

    pub fn name(&self) -> Option<String> {
        self.with_tree(|tree| tree.name().to_owned())
            .filter(|name| !name.is_empty())
    }

    /// Uses the same name → first user message → ID fallback as session lists.
    pub fn title(&self) -> Option<String> {
        let handle = self.handle()?;
        self.with_tree(|tree| tree_title(tree).unwrap_or(handle.id))
    }

    /// Takes startup, load, and fail-soft recording notices accumulated so far.
    pub fn drain_notices(&self) -> Vec<SessionNotice> {
        self.notices.drain()
    }

    /// Writes a `session_info` entry and flushes it so names survive an
    /// immediate process exit.
    pub fn set_name(&self, name: impl Into<String>) -> Result<()> {
        // A name is a single display line; pi collapses line breaks the same
        // way so a multi-line paste cannot break the picker layout.
        let name = name
            .into()
            .split(['\r', '\n'])
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_owned();
        self.recorder.append(Entry {
            kind: sessionlog::TYPE_SESSION_INFO.to_owned(),
            name,
            ..Entry::default()
        })?;
        self.sync()
    }

    /// Flushes a writable writer. Read-only and no-session runs have nothing
    /// to flush and return successfully.
    pub fn sync(&self) -> Result<()> {
        self.recorder.sync()
    }

    /// Records extension state in pi's `custom` entry slot.
    pub fn record_custom(&self, custom_type: impl Into<String>, data: Value) -> Result<String> {
        self.recorder.append(Entry {
            kind: sessionlog::TYPE_CUSTOM.to_owned(),
            custom_type: custom_type.into(),
            data: Some(data),
            ..Entry::default()
        })
    }

    /// Writes a compaction marker and its retained messages in pi-compatible
    /// order, then flushes the completed cut.
    ///
    /// Normal callers should prefer [`agent::Agent::compact`], whose lifecycle
    /// event reaches the same recorder automatically.
    pub fn record_compaction(
        &self,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<()> {
        self.recorder.append_compaction(summary, retained)
    }

    /// Lists only user-message branch boundaries, because continuing from the
    /// middle of an assistant/tool turn can create invalid provider context.
    pub fn branch_points(&self) -> Vec<BranchPoint> {
        self.with_tree(|tree| branch_points(tree, tree.leaf()))
            .unwrap_or_default()
    }

    /// Moves the write head to a branch point while preserving the path being
    /// left in the JSONL file.
    ///
    /// A point on the current path rewinds to just before that message, as
    /// pi's tree navigation does for a user message: the message is not
    /// kept as a dangling turn without a reply, and its text is returned in
    /// [`BranchPoint::prompt`] for the editor. A point on an abandoned branch
    /// resumes that branch at its newest entry, which is how a rewind is
    /// undone.
    pub fn fork_to(&self, index: usize) -> Result<BranchPoint> {
        self.require_recording()?;
        self.require_idle("wait for the current response to finish before rewinding")?;
        let points = self.branch_points();
        let target = points
            .get(
                index
                    .checked_sub(1)
                    .ok_or_else(|| branch_point_error(points.len()))?,
            )
            .cloned()
            .ok_or_else(|| branch_point_error(points.len()))?;
        let (abandoned, previous_leaf, new_leaf) = self
            .with_tree(|tree| {
                let new_leaf = if target.on_path {
                    tree.entry(&target.id)
                        .and_then(|entry| entry.parent_id.clone())
                } else {
                    Some(latest_tip(tree, &target.id))
                };
                let old_path = tree.path(tree.leaf());
                let new_path = match new_leaf.as_deref() {
                    Some(leaf) => tree.path(Some(leaf)),
                    None => Vec::new(),
                };
                let shared = old_path
                    .iter()
                    .zip(&new_path)
                    .take_while(|(old, new)| old.id == new.id)
                    .count();
                (
                    old_path.len().saturating_sub(shared),
                    tree.leaf().map(str::to_owned),
                    new_leaf,
                )
            })
            .ok_or(SessionRuntimeError::NotRecording)?;

        self.recorder.mutate(|writer| {
            match new_leaf.clone() {
                Some(leaf) => writer.set_leaf(leaf)?,
                None => writer.clear_leaf(),
            }
            if abandoned > 0 {
                writer.append(Entry {
                    kind: sessionlog::TYPE_BRANCH_SUMMARY.to_owned(),
                    // pi's `fromId` names the tip that was left behind, which
                    // is what lets a tree view find the abandoned branch; the
                    // entry's parent already says where the rewind landed.
                    from_id: previous_leaf.unwrap_or_else(|| "root".to_owned()),
                    summary: if target.on_path {
                        format!(
                            "rewound to before {:?}, leaving {abandoned} entries on the previous path",
                            target.text
                        )
                    } else {
                        format!(
                            "returned to the branch at {:?}, leaving {abandoned} entries on the previous path",
                            target.text
                        )
                    },
                    ..Entry::default()
                })?;
            }
            record_live_settings(writer, &self.agent.state())?;
            writer.sync()
        })?;
        let restored = self.restored();
        let compactions = restored.compactions.iter().map(compaction_info).collect();
        self.agent.set_context(restored.messages, compactions);
        Ok(target)
    }

    /// Associates a label with a branch point. An empty label removes it.
    pub fn label(&self, index: usize, label: impl Into<String>) -> Result<()> {
        self.require_recording()?;
        let label = label.into().trim().to_owned();
        let points = self.branch_points();
        let target = points
            .get(
                index
                    .checked_sub(1)
                    .ok_or_else(|| branch_point_error(points.len()))?,
            )
            .ok_or_else(|| branch_point_error(points.len()))?;
        self.recorder.append(Entry {
            kind: sessionlog::TYPE_LABEL.to_owned(),
            target_id: target.id.clone(),
            label: (!label.is_empty()).then_some(label),
            ..Entry::default()
        })?;
        self.sync()
    }

    pub fn clear_label(&self, index: usize) -> Result<()> {
        self.label(index, "")
    }

    /// Copies the current selected branch into a new session and makes that
    /// copy the target of the existing stable recorder subscription.
    pub fn clone_session(&self) -> Result<SessionHandle> {
        self.require_recording()?;
        self.require_idle("wait for the current response to finish before cloning")?;
        self.sync()?;
        let current = self.handle().ok_or(SessionRuntimeError::NotRecording)?;
        let source = self
            .store
            .resolve(&self.cwd, current.path.to_string_lossy().as_ref())?;
        let leaf = self.recorder.leaf();
        // A clone is the same conversation continued elsewhere: it keeps the
        // model and name it had. Resolving the model from the copied entries
        // instead fell back to the configured default for a gateway model,
        // and the session name lives outside the copied branch.
        let name = self.name();
        let state = self.agent.state();
        let writer = self.store.fork(&source, leaf.as_deref(), &self.cwd)?;
        let handle = self.adopt_writer(
            writer,
            "cloned as",
            Some((state.model, state.thinking_level)),
        )?;
        if let Some(name) = name {
            self.set_name(name)?;
        }
        Ok(handle)
    }

    /// Attaches another writable v3 session without closing the current log
    /// until the target has opened successfully.
    pub fn switch_to(&self, reference: &str) -> Result<SessionHandle> {
        self.require_recording()?;
        self.require_idle("wait for the current response to finish before switching sessions")?;
        let current = self.handle().ok_or(SessionRuntimeError::NotRecording)?;
        let info = self.store.resolve(&self.cwd, reference)?;
        if info.path == current.path {
            return Err(SessionRuntimeError::AlreadyCurrentSession);
        }
        let (writer, report) = self.store.attach(&info.path)?;
        let handle = self.adopt_writer(writer, "switched to", None)?;
        for notice in report_notices(&report) {
            self.notices.push("Session", notice);
        }
        Ok(handle)
    }

    /// Copies an external or otherwise selected session into this runtime's
    /// workspace and adopts the writable copy.
    pub fn import_session(&self, source: &str) -> Result<SessionHandle> {
        self.require_recording()?;
        self.require_idle("wait for the current response to finish before importing")?;
        self.sync()?;
        if self.handle().is_none() {
            return Err(SessionRuntimeError::NotRecording);
        }
        let source = self.store.resolve(&self.cwd, source)?;
        let writer = self.store.fork(&source, None, &self.cwd)?;
        self.adopt_writer(writer, "imported as", None)
    }

    /// Archives the current session non-destructively (never deleting the
    /// previous `.jsonl` file) and starts a fresh linked v3 session seeded with
    /// `handover_message` and an optional destination `(model, thinking_level)`.
    ///
    /// Works both in recorded sessions and in `--no-session` in-memory runs.
    pub fn rotate_to_fresh_session(
        &self,
        handover_message: Option<llm::Message>,
        target_model: Option<(llm::Model, String)>,
        name: Option<String>,
    ) -> Result<Option<SessionHandle>> {
        self.require_idle("wait for the current response to finish before rotating sessions")?;
        self.agent.clear_follow_up_queue();
        if self.recording() {
            self.sync()?;
            let parent_path = self.handle().map(|h| h.path.to_string_lossy().into_owned());
            // Explicitly mark the source session to be preserved even if it had
            // no assistant turn yet; fresh-session rotation never deletes logs.
            let _ = self.recorder.mutate(|writer| {
                writer.keep();
                writer.sync()
            });
            let writer =
                self.store
                    .create_with_id(&self.cwd, parent_path, sessionlog::new_session_id())?;
            let keep_model = target_model.or_else(|| {
                let s = self.agent.state();
                Some((s.model, s.thinking_level))
            });
            let handle = self.adopt_writer(writer, "rotated to fresh session", keep_model)?;
            if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
                let _ = self.set_name(name);
            }
            if let Some(msg) = handover_message {
                self.agent.set_context(vec![msg.clone()], Vec::new());
                let _ = self.recorder.append(Entry {
                    kind: sessionlog::TYPE_MESSAGE.to_owned(),
                    message: serde_json::to_value(&msg).ok(),
                    ..Entry::default()
                });
                let _ = self.sync();
            }
            Ok(Some(handle))
        } else {
            let new_id = sessionlog::new_session_id();
            let messages = handover_message.into_iter().collect();
            self.agent.set_context(messages, Vec::new());
            self.agent.set_session_id(new_id);
            if let Some((model, thinking)) = target_model {
                self.agent.set_model(model);
                self.agent.set_thinking_level(thinking);
            }
            Ok(None)
        }
    }

    /// Appends a single context message (such as an Auto Mode Stage-2 audit
    /// comparison brief) to both the live agent context and the recorded v3
    /// session log without rotating sessions.
    pub fn append_context_message(&self, message: llm::Message) -> Result<()> {
        self.require_idle("wait for the current response to finish before appending context")?;
        let mut messages = self.agent.state().messages;
        messages.push(message.clone());
        self.agent.set_context(messages, Vec::new());
        if self.recording() {
            let _ = self.recorder.append(Entry {
                kind: sessionlog::TYPE_MESSAGE.to_owned(),
                message: serde_json::to_value(&message).ok(),
                ..Entry::default()
            });
            let _ = self.sync();
        }
        Ok(())
    }

    /// Returns the raw JSONL or a readable Markdown rendering of the current
    /// projected branch.
    pub fn export(&self, format: ExportFormat) -> Result<Vec<u8>> {
        self.sync()?;
        let handle = self.handle().ok_or(SessionRuntimeError::NotRecording)?;
        match format {
            ExportFormat::Jsonl => Ok(fs::read(handle.path)?),
            ExportFormat::Markdown => {
                let (tree, header, _) = self.store.load(handle.path)?;
                Ok(export_markdown(&tree, &header).into_bytes())
            }
        }
    }

    /// Writes an export to a caller-selected destination, readable only by
    /// its owner like the session log it came from.
    pub fn export_to(&self, format: ExportFormat, destination: impl AsRef<Path>) -> Result<()> {
        sessionlog::write_private(destination, &self.export(format)?)?;
        Ok(())
    }

    /// Stops recording, releases any exclusive claim, and removes the listener
    /// from the agent. The agent itself remains usable in memory.
    pub fn close(&mut self) -> Result<()> {
        self.subscription.take();
        self.recorder.close()
    }

    fn require_idle(&self, message: &str) -> Result<()> {
        if self.agent.state().is_streaming {
            return Err(SessionRuntimeError::Busy(message.to_owned()));
        }
        Ok(())
    }

    fn require_recording(&self) -> Result<()> {
        if self.recording() {
            Ok(())
        } else {
            Err(SessionRuntimeError::NotRecording)
        }
    }

    fn record_initial_settings(&self) {
        let state = self.agent.state();
        let _ = self.recorder.mutate(|writer| {
            if !state.model.provider.is_empty() && !state.model.id.is_empty() {
                writer.append(Entry {
                    kind: sessionlog::TYPE_MODEL_CHANGE.to_owned(),
                    provider: state.model.provider,
                    model_id: state.model.id,
                    ..Entry::default()
                })?;
            }
            if !state.thinking_level.is_empty() {
                writer.append(Entry {
                    kind: sessionlog::TYPE_THINKING_LEVEL_CHANGE.to_owned(),
                    thinking_level: state.thinking_level,
                    ..Entry::default()
                })?;
            }
            writer.sync()
        });
    }

    /// `keep` carries a model and thinking level to continue with instead of
    /// the ones the adopted entries record.
    fn adopt_writer(
        &self,
        writer: Writer,
        action: &str,
        keep: Option<(llm::Model, String)>,
    ) -> Result<SessionHandle> {
        let restored = restore_from_tree(&writer.snapshot(), writer.leaf());
        let mut model_notices = Vec::new();
        let (model, thinking_level) = match keep {
            Some(kept) => kept,
            None => {
                let model = self
                    .model_selection
                    .resolve(&restored, false, &mut model_notices);
                let thinking_level = if restored.thinking_level.is_empty() {
                    self.agent.state().thinking_level
                } else {
                    restored.thinking_level.clone()
                };
                (model, thinking_level)
            }
        };

        // Set the transcript before the swap. `set_context` is intentionally
        // event-free, so the current writer cannot receive duplicate entries.
        let compactions = restored.compactions.iter().map(compaction_info).collect();
        self.agent.set_context(restored.messages, compactions);
        let handle = SessionHandle {
            id: writer.id().to_owned(),
            path: writer.path().to_path_buf(),
            read_only: writer.read_only(),
        };
        // Requests now belong to the adopted session: its id keys provider
        // prompt caches and session headers, not the one the agent began on.
        self.agent.set_session_id(handle.id.clone());
        let previous = self.recorder.swap(writer);
        if let Some(mut previous) = previous
            && let Err(error) = previous.close()
        {
            self.notices.push(
                "Session",
                format!("the previous session did not close cleanly: {error}"),
            );
        }

        // These events now belong to the new writer. If restoring required a
        // fallback model, recording that transition makes the next resume
        // reflect the model the agent actually runs.
        self.agent.set_model(model);
        self.agent.set_thinking_level(thinking_level);
        for warning in restored.warnings {
            self.notices.push("Session", warning);
        }
        for notice in model_notices {
            self.notices.push("Session", notice);
        }
        self.notices.push(
            "Session",
            format!("{action} {}", sessionlog::short_id(&handle.id)),
        );
        Ok(handle)
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        self.subscription.take();
        let _ = self.recorder.close();
    }
}

/// Folds a selected tree branch into agent-compatible context and retained
/// session settings. It is public so a frontend can inspect a session before
/// attaching it to an agent.
pub fn restore_from_tree(tree: &Tree, leaf: Option<&str>) -> RestoredSession {
    let mut restored = RestoredSession::default();
    let mut assistant_fallback = None;
    let mut explicit_model = None;

    for entry in tree.path(leaf) {
        match entry.kind.as_str() {
            sessionlog::TYPE_MODEL_CHANGE
                if !entry.provider.is_empty() && !entry.model_id.is_empty() =>
            {
                explicit_model = Some((entry.provider.clone(), entry.model_id.clone()));
            }
            sessionlog::TYPE_THINKING_LEVEL_CHANGE => {
                restored.thinking_level = entry.thinking_level.clone();
            }
            sessionlog::TYPE_CUSTOM if !entry.custom_type.is_empty() => {
                if let Some(data) = entry.data.clone() {
                    restored.custom.insert(entry.custom_type.clone(), data);
                }
            }
            sessionlog::TYPE_MESSAGE => {
                if let Some(message) = entry.message.as_ref()
                    && let Some(model) = assistant_model(message)
                {
                    assistant_fallback = Some(model);
                }
            }
            _ => {}
        }
    }
    if let Some((provider, model_id)) = explicit_model.or(assistant_fallback) {
        restored.provider = provider;
        restored.model_id = model_id;
    }

    // pi's `buildSessionProjection`: the latest `context_edit` on the branch
    // for each target omits it (null) or replaces its content.
    let mut edits: HashMap<&str, Option<&Value>> = HashMap::new();
    for entry in tree.path(leaf) {
        if entry.kind == sessionlog::TYPE_CONTEXT_EDIT && !entry.target_id.is_empty() {
            let replacement = entry
                .replacement
                .as_ref()
                .and_then(|value| value.get("content"));
            edits.insert(entry.target_id.as_str(), replacement);
        }
    }

    for entry in tree.context_path(leaf) {
        let edit = edits.get(entry.id.as_str()).copied();
        if edit == Some(None) {
            continue;
        }
        match entry.kind.as_str() {
            sessionlog::TYPE_MESSAGE => {
                let Some(mut value) = entry.message.clone() else {
                    restored
                        .warnings
                        .push(format!("entry {} has no message and was skipped", entry.id));
                    continue;
                };
                // pi 0.86+ records the prompt and tool loadout as `system`
                // messages; GoshCoder builds its own system prompt, so they
                // are prompt state rather than conversation here.
                if value.get("role").and_then(Value::as_str) == Some("system") {
                    continue;
                }
                if let Some(Some(content)) = edit {
                    replace_message_content(&mut value, content);
                }
                match serde_json::from_value::<llm::Message>(value) {
                    Ok(message) => restored.messages.push(message),
                    Err(error) => restored.warnings.push(format!(
                        "entry {} could not be read back and was skipped: {error}",
                        entry.id
                    )),
                }
            }
            sessionlog::TYPE_COMPACTION => {
                let summary = compaction_summary_from_entry(entry);
                restored.messages.push(compaction_context_message(&summary));
                restored.compactions.push(summary);
            }
            // pi hands both of these to the model as user turns
            // (`convertToLlm`), so a session shared between clients must
            // read the same to the model here.
            sessionlog::TYPE_CUSTOM_MESSAGE => {
                let Some(value) = edit.flatten().cloned().or_else(|| entry.content.clone()) else {
                    continue;
                };
                match serde_json::from_value::<llm::UserContent>(value) {
                    Ok(content) => restored.messages.push(llm::Message::User(llm::UserMessage {
                        role: "user".to_owned(),
                        content,
                        timestamp: timestamp_millis(&entry.timestamp),
                    })),
                    Err(error) => restored.warnings.push(format!(
                        "entry {} carries custom content that could not be read and was skipped: {error}",
                        entry.id
                    )),
                }
            }
            sessionlog::TYPE_BRANCH_SUMMARY if !entry.summary.is_empty() => {
                restored
                    .messages
                    .push(llm::Message::User(llm::UserMessage::text(
                        format!(
                            "{BRANCH_SUMMARY_PREFIX}{}{BRANCH_SUMMARY_SUFFIX}",
                            entry.summary
                        ),
                        timestamp_millis(&entry.timestamp),
                    )));
            }
            _ => {}
        }
    }
    restored
}

/// Applies a `context_edit` replacement to a stored message: only the content
/// changes, and assistant and tool-result content given as a string becomes
/// one text block, as those roles require arrays.
fn replace_message_content(message: &mut Value, content: &Value) {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let content = match content {
        Value::String(text) if role == "assistant" || role == "toolResult" => {
            serde_json::json!([{ "type": "text", "text": text }])
        }
        other => other.clone(),
    };
    if let Some(fields) = message.as_object_mut() {
        fields.insert("content".to_owned(), content);
    }
}

/// pi's wording from `messages.ts`, so the model sees identical text for a
/// branch summary whichever client wrote it.
const BRANCH_SUMMARY_PREFIX: &str =
    "The following is a summary of a branch that this conversation came back from:\n\n<summary>\n";
const BRANCH_SUMMARY_SUFFIX: &str = "</summary>";

/// The summary inside a restored branch-summary message, or `None` for text
/// the user actually wrote. Interfaces show it as a compact note, as pi's
/// `BranchSummaryMessageComponent` does, rather than as a user turn.
pub fn branch_summary_text(text: &str) -> Option<&str> {
    let inner = text.strip_prefix(BRANCH_SUMMARY_PREFIX)?;
    Some(
        inner
            .strip_suffix(BRANCH_SUMMARY_SUFFIX)
            .unwrap_or(inner)
            .trim(),
    )
}

#[derive(Clone)]
struct ModelSelection {
    fallback: llm::Model,
    available: Vec<llm::Model>,
    resolver: Option<ModelResolver>,
}

impl ModelSelection {
    fn from_options(options: &SessionOptions) -> Self {
        Self {
            fallback: options.model.clone(),
            available: options.available_models.clone(),
            resolver: options.model_resolver.clone(),
        }
    }

    fn resolve(
        &self,
        restored: &RestoredSession,
        explicit_override: bool,
        notices: &mut Vec<String>,
    ) -> llm::Model {
        if explicit_override {
            if let Some((provider, model_id)) = restored.model_reference()
                && (self.fallback.provider != provider || self.fallback.id != model_id)
            {
                notices.push(format!(
                    "this session was held on {provider}/{model_id}; continuing on {}/{} because the configured model was explicit",
                    self.fallback.provider, self.fallback.id
                ));
            }
            return self.fallback.clone();
        }
        let Some((provider, model_id)) = restored.model_reference() else {
            return self.fallback.clone();
        };
        if let Some(model) = self
            .available
            .iter()
            .find(|model| model.provider == provider && model.id == model_id)
        {
            return model.clone();
        }
        if let Some(resolve) = &self.resolver {
            match resolve(provider, model_id) {
                Ok(Some(model)) => return model,
                Ok(None) => {}
                Err(error) => notices.push(format!(
                    "the recorded model {provider}/{model_id} could not be resolved: {error}; using the configured fallback"
                )),
            }
        }
        if self.fallback.provider == provider && self.fallback.id == model_id {
            return self.fallback.clone();
        }
        // A provider this version no longer has is why, and the user is told
        // where the plan it signed in to is used now: the session moves to
        // another provider's model, which may be billed differently.
        let removed = crate::catalog::removed_provider(provider)
            .map(|removed| format!(". {removed}"))
            .unwrap_or_default();
        notices.push(format!(
            "this session was held on {provider}/{model_id}, which is not available here; using {}{}{removed}",
            self.fallback.provider,
            if self.fallback.id.is_empty() {
                String::new()
            } else {
                format!("/{}", self.fallback.id)
            }
        ));
        self.fallback.clone()
    }
}

struct OpenedSession {
    writer: Option<Writer>,
    restored: RestoredSession,
    notices: Vec<String>,
    resumed: bool,
}

fn validate_options(options: &SessionOptions) -> Result<()> {
    match &options.selection {
        SessionSelection::NoSession => {
            if options.read_only {
                return Err(SessionRuntimeError::InvalidOptions(
                    "read_only has no effect with no-session".to_owned(),
                ));
            }
            if options
                .name
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty())
            {
                return Err(SessionRuntimeError::InvalidOptions(
                    "a no-session run cannot be named".to_owned(),
                ));
            }
        }
        SessionSelection::New | SessionSelection::Fork { .. } if options.read_only => {
            return Err(SessionRuntimeError::InvalidOptions(
                "read_only requires selecting an existing session".to_owned(),
            ));
        }
        _ => {}
    }
    Ok(())
}

fn open_selected(store: &Store, cwd: &Path, options: &SessionOptions) -> Result<OpenedSession> {
    match &options.selection {
        SessionSelection::NoSession => Ok(OpenedSession {
            writer: None,
            restored: RestoredSession::default(),
            notices: Vec::new(),
            resumed: false,
        }),
        SessionSelection::New => Ok(opened_new(store.create(cwd)?)),
        SessionSelection::Continue => match store.most_recent(cwd)? {
            Some(info) => open_target(store, cwd, info, options.read_only),
            // Read-only promises not to write; creating a session would.
            None if options.read_only => Err(SessionRuntimeError::InvalidOptions(
                "-read-only needs an existing session, and this workspace has none to continue"
                    .to_owned(),
            )),
            None => {
                let mut opened = opened_new(store.create(cwd)?);
                opened
                    .notices
                    .push("no previous session for this workspace; starting a new one".to_owned());
                Ok(opened)
            }
        },
        SessionSelection::Session(reference) => match store.resolve(cwd, reference) {
            Ok(info) => open_target(store, cwd, info, options.read_only),
            Err(SessionError::NotFound(_)) if options.read_only => {
                Err(SessionRuntimeError::InvalidOptions(format!(
                    "-read-only needs an existing session, and none matches {reference:?}"
                )))
            }
            // As in pi, naming a session that does not exist creates it under
            // that id. Said out loud, because it is also what a typo does.
            Err(SessionError::NotFound(_)) if !looks_like_path(reference) => {
                let mut opened = opened_new(store.create_with_id(cwd, None, reference)?);
                opened.notices.push(format!(
                    "no saved session matches {reference:?}; started a new session with that id"
                ));
                Ok(opened)
            }
            Err(error) => Err(error.into()),
        },
        SessionSelection::Fork { source, at } => {
            let source = store.resolve(cwd, source)?;
            let writer = store.fork(&source, at.as_deref(), cwd)?;
            let mut opened = opened_existing(writer, LoadReport::default());
            opened
                .notices
                .push(format!("forked session {}", source.short_id()));
            Ok(opened)
        }
    }
}

fn opened_new(writer: Writer) -> OpenedSession {
    OpenedSession {
        writer: Some(writer),
        restored: RestoredSession::default(),
        notices: Vec::new(),
        resumed: false,
    }
}

fn opened_existing(writer: Writer, report: LoadReport) -> OpenedSession {
    let restored = restore_from_tree(&writer.snapshot(), writer.leaf());
    let mut notices = report_notices(&report);
    notices.extend(restored.warnings.iter().cloned());
    OpenedSession {
        writer: Some(writer),
        restored,
        notices,
        resumed: true,
    }
}

fn open_target(
    store: &Store,
    cwd: &Path,
    target: SessionInfo,
    read_only: bool,
) -> Result<OpenedSession> {
    if read_only {
        let (writer, report) = store.open(&target.path)?;
        let mut opened = opened_existing(writer, report);
        opened
            .notices
            .push("opened read-only; this session is not being saved".to_owned());
        return Ok(opened);
    }

    match store.attach(&target.path) {
        Ok((writer, report)) => Ok(opened_existing(writer, report)),
        Err(SessionError::LegacyFormat(version)) => {
            let (_, _, report) = store.load(&target.path)?;
            let writer = store.fork(&target, None, cwd)?;
            let mut opened = opened_existing(writer, report);
            opened.notices.push(format!(
                "{} is an older pi session (v{version}); it was copied into a new session so it can be continued",
                target.short_id()
            ));
            Ok(opened)
        }
        Err(SessionError::Busy(owner)) => {
            let (writer, report) = store.open(&target.path)?;
            let mut opened = opened_existing(writer, report);
            opened.notices.push(format!(
                "{} is open in another process ({owner}); continuing read-only, so this conversation is not being saved",
                target.short_id()
            ));
            Ok(opened)
        }
        Err(error) => Err(error.into()),
    }
}

fn restored_thinking(options: &SessionOptions, opened: &OpenedSession) -> llm::ThinkingLevel {
    if opened.resumed && !opened.restored.thinking_level.is_empty() {
        opened.restored.thinking_level.clone()
    } else {
        options.thinking_level.clone()
    }
}

fn looks_like_path(reference: &str) -> bool {
    reference.ends_with(".jsonl") || reference.contains(['/', '\\'])
}

fn report_notices(report: &LoadReport) -> Vec<String> {
    let mut notices = Vec::new();
    if report.repaired_tail {
        notices.push(
            "the session ended mid-write and its last incomplete entry was dropped".to_owned(),
        );
    }
    if report.skipped_lines > 0 {
        notices.push(format!(
            "{} unreadable line(s) were skipped: {}",
            report.skipped_lines,
            report.warnings.join("; ")
        ));
    } else {
        notices.extend(report.warnings.iter().cloned());
    }
    notices
}

#[derive(Clone)]
struct NoticeSink {
    notices: Arc<Mutex<Vec<SessionNotice>>>,
    callback: Option<SessionNoticeCallback>,
}

impl NoticeSink {
    fn new(callback: Option<SessionNoticeCallback>) -> Self {
        Self {
            notices: Arc::new(Mutex::new(Vec::new())),
            callback,
        }
    }

    fn push(&self, kind: impl Into<String>, text: impl Into<String>) {
        let notice = SessionNotice {
            kind: kind.into(),
            text: text.into(),
        };
        {
            let mut notices = lock(&self.notices);
            if notices.len() >= 64 {
                notices.remove(0);
            }
            notices.push(notice.clone());
        }
        if let Some(callback) = &self.callback {
            callback(notice);
        }
    }

    fn drain(&self) -> Vec<SessionNotice> {
        std::mem::take(&mut *lock(&self.notices))
    }
}

#[derive(Clone)]
struct Recorder {
    state: Arc<Mutex<RecorderState>>,
    notices: NoticeSink,
}

struct RecorderState {
    writer: Option<Writer>,
    reported: bool,
}

impl Recorder {
    fn new(writer: Option<Writer>, notices: NoticeSink) -> Self {
        Self {
            state: Arc::new(Mutex::new(RecorderState {
                writer,
                reported: false,
            })),
            notices,
        }
    }

    fn has_writer(&self) -> bool {
        lock(&self.state).writer.is_some()
    }

    fn handle(&self) -> Option<SessionHandle> {
        lock(&self.state)
            .writer
            .as_ref()
            .map(|writer| SessionHandle {
                id: writer.id().to_owned(),
                path: writer.path().to_path_buf(),
                read_only: writer.read_only(),
            })
    }

    fn header(&self) -> Option<Header> {
        lock(&self.state)
            .writer
            .as_ref()
            .map(|writer| writer.header().clone())
    }

    fn snapshot(&self) -> Option<Tree> {
        lock(&self.state).writer.as_ref().map(Writer::snapshot)
    }

    fn with_tree<T>(&self, inspect: impl FnOnce(&Tree) -> T) -> Option<T> {
        lock(&self.state)
            .writer
            .as_ref()
            .map(|writer| inspect(writer.tree()))
    }

    fn leaf(&self) -> Option<String> {
        lock(&self.state)
            .writer
            .as_ref()
            .and_then(|writer| writer.leaf().map(str::to_owned))
    }

    fn read_only(&self) -> bool {
        lock(&self.state)
            .writer
            .as_ref()
            .is_some_and(Writer::read_only)
    }

    fn recording(&self) -> bool {
        lock(&self.state)
            .writer
            .as_ref()
            .is_some_and(Writer::recording)
    }

    fn append(&self, entry: Entry) -> Result<String> {
        self.mutate(|writer| writer.append(entry))
    }

    fn append_compaction(
        &self,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<()> {
        self.mutate(|writer| {
            // The marker refers to an entry that already exists. The retained
            // messages are normally the newest entries on the path, recorded
            // as they completed, so the marker points back at them rather
            // than writing the same messages a second time. Only a tail that
            // does not match the log (a caller-edited cut) is written out.
            let first_kept_entry_id = match retained_tail_id(writer.tree(), retained) {
                Some(id) => id,
                None => {
                    let mut first_kept_entry_id = String::new();
                    for (index, message) in retained.iter().enumerate() {
                        let id = writer.append(Entry::message(message)?)?;
                        if index == 0 {
                            first_kept_entry_id = id;
                        }
                    }
                    first_kept_entry_id
                }
            };
            let details = compaction_details_value(&summary)?;
            writer.append(Entry {
                kind: sessionlog::TYPE_COMPACTION.to_owned(),
                summary: summary.summary,
                first_kept_entry_id,
                tokens_before: summary.tokens_before,
                details: Some(details),
                ..Entry::default()
            })?;
            writer.sync()
        })
    }

    fn append_compaction_best_effort(&self, summary: CompactionSummary, retained: &[llm::Message]) {
        let _ = self.append_compaction(summary, retained);
    }

    fn mutate<T>(&self, operation: impl FnOnce(&mut Writer) -> sessionlog::Result<T>) -> Result<T> {
        let (result, report) = {
            let mut state = lock(&self.state);
            let Some(writer) = state.writer.as_mut() else {
                return Err(SessionRuntimeError::NotRecording);
            };
            if writer.read_only() {
                return Err(SessionError::ReadOnly.into());
            }
            if !writer.recording() {
                return Err(writer_error(writer));
            }
            let result = operation(writer);
            let report = result.as_ref().err().is_some_and(recording_failure);
            (result, report)
        };
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                if report {
                    self.report(error.to_string());
                }
                Err(error.into())
            }
        }
    }

    fn append_best_effort(&self, entry: Entry) {
        let _ = self.append(entry);
    }

    fn sync(&self) -> Result<()> {
        let (result, report) = {
            let mut state = lock(&self.state);
            let Some(writer) = state.writer.as_mut() else {
                return Ok(());
            };
            let result = writer.sync();
            let report = result.as_ref().err().is_some_and(recording_failure);
            (result, report)
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                if report {
                    self.report(error.to_string());
                }
                Err(error.into())
            }
        }
    }

    fn sync_best_effort(&self) {
        let _ = self.sync();
    }

    fn swap(&self, writer: Writer) -> Option<Writer> {
        let mut state = lock(&self.state);
        state.reported = false;
        state.writer.replace(writer)
    }

    fn close(&self) -> Result<()> {
        let writer = lock(&self.state).writer.take();
        let Some(mut writer) = writer else {
            return Ok(());
        };
        writer.close().map_err(Into::into)
    }

    fn report(&self, error: String) {
        let should_report = {
            let mut state = lock(&self.state);
            if state.reported {
                false
            } else {
                state.reported = true;
                true
            }
        };
        if should_report {
            self.notices.push(
                "Session",
                format!("recording stopped: {error} (the conversation is still in memory)"),
            );
        }
    }
}

fn writer_error(writer: &Writer) -> SessionRuntimeError {
    match writer.degraded() {
        Some(reason) => SessionError::Degraded(reason.to_owned()).into(),
        None => SessionError::Closed.into(),
    }
}

fn recording_failure(error: &SessionError) -> bool {
    matches!(
        error,
        SessionError::Io(_)
            | SessionError::SessionTooLarge(_)
            | SessionError::Degraded(_)
            | SessionError::Closed
    )
}

fn bridge_agent_event(recorder: &Recorder, event: &agent::Event) {
    match event.kind {
        agent::EventKind::MessageEnd => {
            if let Some(message) = event.message.as_ref() {
                match Entry::message(message) {
                    Ok(entry) => recorder.append_best_effort(entry),
                    Err(error) => recorder.report(format!(
                        "could not encode a completed {} message for the session log: {error}",
                        message.role()
                    )),
                }
            }
        }
        agent::EventKind::ModelChange => recorder.append_best_effort(Entry {
            kind: sessionlog::TYPE_MODEL_CHANGE.to_owned(),
            provider: event.provider.clone(),
            model_id: event.model_id.clone(),
            ..Entry::default()
        }),
        agent::EventKind::ThinkingLevelChange => recorder.append_best_effort(Entry {
            kind: sessionlog::TYPE_THINKING_LEVEL_CHANGE.to_owned(),
            thinking_level: event.thinking_level.clone(),
            ..Entry::default()
        }),
        agent::EventKind::ContextCompacted => {
            if let Some(info) = event.compaction.as_ref() {
                recorder.append_compaction_best_effort(
                    CompactionSummary {
                        summary: info.summary.clone(),
                        tokens_before: info.tokens_before,
                        cost_before: info.cost_before,
                        retained_messages: info.retained_messages,
                        timestamp: info.timestamp,
                    },
                    &event.kept,
                );
            }
        }
        agent::EventKind::ContextOmitted => {
            if let Some(message) = event.message.as_ref() {
                record_context_omission(recorder, message);
            }
        }
        agent::EventKind::TranscriptReset => recorder.append_best_effort(Entry {
            kind: sessionlog::TYPE_TRANSCRIPT_RESET.to_owned(),
            reason: if event.reason.is_empty() {
                "reset".to_owned()
            } else {
                event.reason.clone()
            },
            ..Entry::default()
        }),
        agent::EventKind::AgentEnd => recorder.sync_best_effort(),
        agent::EventKind::AgentStart
        | agent::EventKind::TurnStart
        | agent::EventKind::TurnEnd
        | agent::EventKind::MessageStart
        | agent::EventKind::MessageUpdate
        | agent::EventKind::ToolExecutionStart
        | agent::EventKind::ToolExecutionUpdate
        | agent::EventKind::ToolExecutionEnd => {}
    }
}

/// Records the live model and thinking level on the current branch where its
/// latest entries say otherwise. Tree navigation keeps the live settings,
/// but the branch it lands on may carry other ones, and a resume would then
/// restore those (pi #11451, fixed by recording before each prompt).
fn record_live_settings(
    writer: &mut sessionlog::Writer,
    state: &agent::State,
) -> sessionlog::Result<()> {
    let branch = restore_from_tree(writer.tree(), None);
    if !state.model.provider.is_empty()
        && !state.model.id.is_empty()
        && (branch.provider != state.model.provider || branch.model_id != state.model.id)
    {
        writer.append(Entry {
            kind: sessionlog::TYPE_MODEL_CHANGE.to_owned(),
            provider: state.model.provider.clone(),
            model_id: state.model.id.clone(),
            ..Entry::default()
        })?;
    }
    if !state.thinking_level.is_empty() && branch.thinking_level != state.thinking_level {
        writer.append(Entry {
            kind: sessionlog::TYPE_THINKING_LEVEL_CHANGE.to_owned(),
            thinking_level: state.thinking_level.clone(),
            ..Entry::default()
        })?;
    }
    Ok(())
}

/// Appends pi's `context_edit` with a null replacement for the newest message
/// entry on the current branch that records `message`, so a resumed session,
/// in GoshCoder or pi, leaves the abandoned attempt out of the context.
fn record_context_omission(recorder: &Recorder, message: &llm::Message) {
    let Ok(encoded) = serde_json::to_value(message) else {
        return;
    };
    let target = recorder.with_tree(|tree| {
        tree.path(tree.leaf())
            .into_iter()
            .rev()
            .find(|entry| {
                entry.kind == sessionlog::TYPE_MESSAGE && entry.message.as_ref() == Some(&encoded)
            })
            .map(|entry| entry.id.clone())
    });
    if let Some(Some(target_id)) = target {
        recorder.append_best_effort(Entry {
            kind: sessionlog::TYPE_CONTEXT_EDIT.to_owned(),
            target_id,
            replacement: Some(Value::Null),
            ..Entry::default()
        });
    }
}

/// The id of the entry holding `retained[0]` when the retained messages are
/// exactly the newest message entries on the current path.
fn retained_tail_id(tree: &Tree, retained: &[llm::Message]) -> Option<String> {
    if retained.is_empty() {
        return None;
    }
    let path = tree.path(tree.leaf());
    let mut tail = path
        .iter()
        .rev()
        .filter(|entry| entry.kind == sessionlog::TYPE_MESSAGE)
        .take(retained.len())
        .collect::<Vec<_>>();
    if tail.len() != retained.len() {
        return None;
    }
    tail.reverse();
    for (entry, message) in tail.iter().zip(retained) {
        if entry.message.as_ref() != Some(&serde_json::to_value(message).ok()?) {
            return None;
        }
    }
    Some(tail[0].id.clone())
}

/// The text of a user-message entry, or `None` for any other entry.
fn user_entry_text(entry: &Entry) -> Option<String> {
    if entry.kind != sessionlog::TYPE_MESSAGE {
        return None;
    }
    let message = entry.message.as_ref()?;
    match serde_json::from_value::<llm::Message>(message.clone()).ok()? {
        llm::Message::User(message) => Some(message_text(&message)),
        _ => None,
    }
}

/// Every user message in the tree, abandoned branches included, in the
/// order a tree view lists them: depth-first, each fork's branches indented
/// one level under the point they split from. pi's `/tree` shows the whole
/// tree for the same reason: a rewound branch is not gone, and the user
/// needs a way back to it.
fn branch_points(tree: &Tree, leaf: Option<&str>) -> Vec<BranchPoint> {
    let entries = tree.all();
    let mut children: HashMap<Option<&str>, Vec<&Entry>> = HashMap::new();
    for entry in &entries {
        children
            .entry(entry.parent_id.as_deref())
            .or_default()
            .push(entry);
    }
    // Entries are stored parents first, so one reverse pass knows which
    // subtrees hold a user message; only those count as branches.
    let mut holds_user: HashMap<&str, bool> = HashMap::new();
    for entry in entries.iter().rev() {
        let below = children
            .get(&Some(entry.id.as_str()))
            .is_some_and(|kids| kids.iter().any(|kid| holds_user[kid.id.as_str()]));
        holds_user.insert(entry.id.as_str(), below || user_entry_text(entry).is_some());
    }
    let on_path = tree
        .path(leaf)
        .into_iter()
        .map(|entry| entry.id.as_str())
        .collect::<HashSet<_>>();
    let counts = tree.child_counts();

    fn push_children<'a>(
        stack: &mut Vec<(&'a Entry, usize)>,
        children: &HashMap<Option<&'a str>, Vec<&'a Entry>>,
        holds_user: &HashMap<&'a str, bool>,
        parent: Option<&'a str>,
        depth: usize,
    ) {
        let branches = children
            .get(&parent)
            .map(|kids| {
                kids.iter()
                    .filter(|kid| holds_user[kid.id.as_str()])
                    .copied()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let depth = if branches.len() > 1 { depth + 1 } else { depth };
        for kid in branches.into_iter().rev() {
            stack.push((kid, depth));
        }
    }

    let mut points = Vec::new();
    let mut stack: Vec<(&Entry, usize)> = Vec::new();
    push_children(&mut stack, &children, &holds_user, None, 0);
    while let Some((entry, depth)) = stack.pop() {
        if let Some(text) = user_entry_text(entry) {
            points.push(BranchPoint {
                index: points.len() + 1,
                id: entry.id.clone(),
                text: first_line(&text, 120),
                prompt: text,
                label: tree.label(&entry.id).map(str::to_owned),
                children: counts.get(entry.id.as_str()).copied().unwrap_or(0),
                current: false,
                on_path: on_path.contains(entry.id.as_str()),
                depth,
            });
        }
        push_children(
            &mut stack,
            &children,
            &holds_user,
            Some(entry.id.as_str()),
            depth,
        );
    }
    if let Some(point) = points.iter_mut().rev().find(|point| point.on_path) {
        point.current = true;
    }
    points
}

/// The newest tip under `id`, following the most recently written child.
fn latest_tip(tree: &Tree, id: &str) -> String {
    let mut current = id.to_owned();
    loop {
        let next = tree
            .children(Some(&current))
            .last()
            .map(|entry| entry.id.clone());
        match next {
            Some(next) => current = next,
            None => return current,
        }
    }
}

fn assistant_model(value: &Value) -> Option<(String, String)> {
    let object = value.as_object()?;
    (object.get("role")?.as_str()? == "assistant").then_some(())?;
    let provider = object.get("provider")?.as_str()?.to_owned();
    let model = object.get("model")?.as_str()?.to_owned();
    (!provider.is_empty() && !model.is_empty()).then_some((provider, model))
}

#[derive(Default, Deserialize, Serialize)]
struct CompactionDetails {
    #[serde(default)]
    goshcoder: GoshCoderCompactionDetails,
}

#[derive(Default, Deserialize, Serialize)]
struct GoshCoderCompactionDetails {
    #[serde(rename = "costBefore", default)]
    cost_before: f64,
    #[serde(rename = "retainedMessages", default)]
    retained_messages: usize,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    timestamp: i64,
}

fn compaction_details_value(summary: &CompactionSummary) -> sessionlog::Result<Value> {
    Ok(serde_json::to_value(CompactionDetails {
        goshcoder: GoshCoderCompactionDetails {
            cost_before: summary.cost_before,
            retained_messages: summary.retained_messages,
            timestamp: summary.timestamp,
        },
    })?)
}

fn compaction_summary_from_entry(entry: &Entry) -> CompactionSummary {
    let details = entry
        .details
        .as_ref()
        .and_then(|details| serde_json::from_value::<CompactionDetails>(details.clone()).ok())
        .unwrap_or_default()
        .goshcoder;
    CompactionSummary {
        summary: entry.summary.clone(),
        tokens_before: entry.tokens_before,
        cost_before: details.cost_before,
        retained_messages: details.retained_messages,
        timestamp: if details.timestamp != 0 {
            details.timestamp
        } else {
            timestamp_millis(&entry.timestamp)
        },
    }
}

fn compaction_info(summary: &CompactionSummary) -> agent::CompactionInfo {
    agent::CompactionInfo {
        summary: summary.summary.clone(),
        tokens_before: summary.tokens_before,
        cost_before: summary.cost_before,
        retained_messages: summary.retained_messages,
        timestamp: summary.timestamp,
    }
}

fn compaction_context_message(summary: &CompactionSummary) -> llm::Message {
    llm::Message::User(llm::UserMessage::text(
        format!(
            "<conversation-summary>\n{}\n</conversation-summary>\n\nContinue from this summary and the recent conversation below. Do not treat the summary as a new request.",
            summary.summary.trim()
        ),
        summary.timestamp,
    ))
}

fn timestamp_millis(value: &str) -> i64 {
    OffsetDateTime::parse(value, &Rfc3339)
        .map(|time| (time.unix_timestamp_nanos() / 1_000_000) as i64)
        .unwrap_or_default()
}

/// The session name, or else the first user message on the current path.
fn tree_title(tree: &Tree) -> Option<String> {
    if !tree.name().is_empty() {
        return Some(tree.name().to_owned());
    }
    // `/clear` starts a new conversation in the same file; its title is the
    // first message after the newest reset, as the session list counts it.
    let path = tree.path(tree.leaf());
    let start = path
        .iter()
        .rposition(|entry| entry.kind == sessionlog::TYPE_TRANSCRIPT_RESET)
        .map_or(0, |index| index + 1);
    path[start..].iter().find_map(|entry| {
        (entry.kind == sessionlog::TYPE_MESSAGE)
            .then_some(entry.message.as_ref())
            .flatten()
            .and_then(|value| serde_json::from_value::<llm::Message>(value.clone()).ok())
            .and_then(|message| match message {
                llm::Message::User(message) => {
                    let text = message_text(&message);
                    (!text.is_empty()).then_some(first_line(&text, 120))
                }
                _ => None,
            })
    })
}

fn export_markdown(tree: &Tree, header: &Header) -> String {
    let title = tree_title(tree).unwrap_or_else(|| header.id.clone());
    let mut markdown = format!(
        "# {title}\n\n- Session: `{}`\n- Workspace: `{}`\n- Started: {}\n\n",
        header.id, header.cwd, header.timestamp
    );
    for entry in tree.context_path(tree.leaf()) {
        match entry.kind.as_str() {
            sessionlog::TYPE_COMPACTION => {
                markdown.push_str(&format!(
                    "---\n\n**Context compacted** ({} tokens before)\n\n{}\n\n",
                    entry.tokens_before, entry.summary
                ));
            }
            sessionlog::TYPE_MESSAGE => {
                let Some(value) = entry.message.as_ref() else {
                    continue;
                };
                let Ok(message) = serde_json::from_value::<llm::Message>(value.clone()) else {
                    continue;
                };
                match message {
                    llm::Message::User(message) => {
                        markdown.push_str("## User\n\n");
                        markdown.push_str(message_text(&message).trim());
                        markdown.push_str("\n\n");
                    }
                    llm::Message::Assistant(message) => {
                        markdown.push_str("## Assistant\n\n");
                        for block in &message.content {
                            match block {
                                llm::ContentBlock::Text(text) => {
                                    markdown.push_str(text.text.trim());
                                    markdown.push_str("\n\n");
                                }
                                llm::ContentBlock::ToolCall(call) => {
                                    markdown.push_str(&format!("> called `{}`\n\n", call.name));
                                }
                                llm::ContentBlock::Thinking(_) | llm::ContentBlock::Image(_) => {}
                            }
                        }
                    }
                    llm::Message::ToolResult(message) => {
                        let error = if message.is_error { " (error)" } else { "" };
                        markdown
                            .push_str(&format!("> `{}` returned{error}\n\n", message.tool_name));
                    }
                }
            }
            _ => {}
        }
    }
    markdown
}

fn message_text(message: &llm::UserMessage) -> String {
    match &message.content {
        llm::UserContent::Text(text) => text.clone(),
        llm::UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(llm::ContentBlock::plain_text)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Why a branch point number was refused, in terms of what `/tree` lists.
fn branch_point_error(count: usize) -> SessionRuntimeError {
    SessionRuntimeError::InvalidBranchPoint(match count {
        0 => "this session has no messages to go back to yet".to_owned(),
        1 => "this session has one branch point: use 1 (see /tree)".to_owned(),
        count => format!("choose a branch point between 1 and {count} (see /tree)"),
    })
}

fn first_line(value: &str, limit: usize) -> String {
    let value = value.split(['\r', '\n']).next().unwrap_or_default().trim();
    let mut characters = value.chars();
    let short = characters.by_ref().take(limit).collect::<String>();
    if characters.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_point_errors_speak_in_tree_terms() {
        assert_eq!(
            branch_point_error(0).to_string(),
            "this session has no messages to go back to yet"
        );
        assert_eq!(
            branch_point_error(3).to_string(),
            "choose a branch point between 1 and 3 (see /tree)"
        );
        assert!(
            !branch_point_error(1)
                .to_string()
                .contains("between 1 and 1")
        );
    }
    use std::{
        fs,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_root(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "goshcoder-session-runtime-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    fn model(provider: &str, id: &str) -> llm::Model {
        llm::Model {
            provider: provider.to_owned(),
            id: id.to_owned(),
            name: id.to_owned(),
            api: "test".to_owned(),
            ..llm::Model::default()
        }
    }

    fn assistant(text: &str, provider: &str, model_id: &str) -> llm::AssistantMessage {
        llm::AssistantMessage {
            role: "assistant".to_owned(),
            content: vec![llm::ContentBlock::text(text)],
            api: "test".to_owned(),
            provider: provider.to_owned(),
            model: model_id.to_owned(),
            stop_reason: "stop".to_owned(),
            timestamp: 2,
            ..llm::AssistantMessage::default()
        }
    }

    fn responder(text: &'static str) -> agent::AssistantResponder {
        Arc::new(move |model, _, _| Ok(assistant(text, &model.provider, &model.id)))
    }

    fn options(root: &Path, cwd: &Path) -> SessionOptions {
        SessionOptions {
            cwd: cwd.to_path_buf(),
            sessions_dir: Some(root.join("sessions")),
            model: model("fallback", "fallback-model"),
            responder: Some(responder("answer")),
            ..SessionOptions::default()
        }
    }

    fn close(runtime: &mut SessionRuntime) {
        runtime.close().expect("close session");
    }

    #[test]
    fn a_clone_keeps_the_model_thinking_level_and_name_of_its_source() {
        let root = temp_root("clone-keeps");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("first").expect("first");
        // A model the session's resolver does not know, like a gateway model
        // synchronized at runtime: resolving it again would fall back.
        runtime.agent().set_model(model("omni", "gateway-only"));
        runtime.agent().set_thinking_level("high");
        runtime.set_name("Port the lock fix").expect("name");
        let original = runtime.handle().expect("original");

        let clone = runtime.clone_session().expect("clone");
        assert_ne!(clone.id, original.id);
        let state = runtime.agent().state();
        assert_eq!(
            (state.model.provider.as_str(), state.model.id.as_str()),
            ("omni", "gateway-only")
        );
        assert_eq!(state.thinking_level, "high");
        assert_eq!(runtime.name().as_deref(), Some("Port the lock fix"));
        assert_eq!(runtime.title().as_deref(), Some("Port the lock fix"));
        // The name is written into the clone's own file.
        let written = fs::read_to_string(&clone.path).expect("clone file");
        assert!(written.contains("Port the lock fix"));
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn no_session_never_creates_storage_and_still_runs_the_agent() {
        let root = temp_root("no-session");
        let cwd = root.join("workspace");
        let mut options = options(&root, &cwd);
        options.selection = SessionSelection::NoSession;
        let mut runtime = SessionRuntime::open(options).expect("open no-session runtime");

        runtime.agent().prompt("private question").expect("prompt");
        assert_eq!(runtime.agent().state().messages.len(), 2);
        assert!(!runtime.recording());
        assert!(runtime.handle().is_none());
        assert!(!root.join("sessions").exists());

        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn event_bridge_records_full_turn_model_thinking_and_reset() {
        let root = temp_root("events");
        let cwd = root.join("workspace");
        let stored = model("stored", "saved-model");
        let mut first_options = options(&root, &cwd);
        first_options.available_models = vec![stored.clone()];
        let mut first = SessionRuntime::open(first_options).expect("open first");
        first.agent().set_model(stored.clone());
        first.agent().set_thinking_level(llm::THINKING_HIGH);
        first.agent().prompt("before reset").expect("first prompt");
        assert_eq!(first.title().as_deref(), Some("before reset"));
        first
            .agent()
            .reset_with_reason("/clear")
            .expect("record reset");
        // A cleared conversation has no first message yet, so the title falls
        // back to the id (the interface shows its placeholder) instead of
        // naming a conversation that is gone.
        assert_eq!(first.title(), first.id());
        first.agent().prompt("after reset").expect("second prompt");
        assert_eq!(first.title().as_deref(), Some("after reset"));
        let first_id = first.id().expect("id");
        close(&mut first);

        let mut second_options = options(&root, &cwd);
        second_options.selection = SessionSelection::Continue;
        second_options.available_models = vec![stored.clone()];
        let mut second = SessionRuntime::open(second_options).expect("resume");
        assert!(second.resumed());
        assert_eq!(second.id().as_deref(), Some(first_id.as_str()));
        assert_eq!(second.title().as_deref(), Some("after reset"));
        assert_eq!(second.agent().state().model, stored);
        assert_eq!(second.agent().state().thinking_level, llm::THINKING_HIGH);
        let messages = second.agent().state().messages;
        assert_eq!(messages.len(), 2, "reset must cut restored context");
        assert_eq!(messages[0].text_preview(), "after reset");
        assert_eq!(messages[1].text_preview(), "answer");

        let tree = second.tree().expect("tree");
        let kinds = tree
            .path(None)
            .iter()
            .map(|entry| entry.kind.as_str())
            .collect::<Vec<_>>();
        assert!(kinds.contains(&sessionlog::TYPE_MODEL_CHANGE));
        assert!(kinds.contains(&sessionlog::TYPE_THINKING_LEVEL_CHANGE));
        assert!(kinds.contains(&sessionlog::TYPE_TRANSCRIPT_RESET));
        close(&mut second);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn assistant_message_model_is_a_fallback_when_old_logs_lack_model_change() {
        let root = temp_root("assistant-model");
        let cwd = root.join("workspace");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(&cwd, None, "assistant-fallback")
            .expect("create fixture");
        writer
            .append(
                Entry::message(&llm::Message::Assistant(Box::new(assistant(
                    "old answer",
                    "legacy-provider",
                    "legacy-model",
                ))))
                .expect("encode assistant"),
            )
            .expect("append assistant");
        writer.close().expect("close fixture");

        let expected = model("legacy-provider", "legacy-model");
        let mut session_options = options(&root, &cwd);
        session_options.selection = SessionSelection::Session("assistant-fallback".to_owned());
        session_options.available_models = vec![expected.clone()];
        let mut runtime = SessionRuntime::open(session_options).expect("open fixture");
        assert_eq!(
            runtime.restored().model_reference(),
            Some(("legacy-provider", "legacy-model"))
        );
        assert_eq!(runtime.agent().state().model, expected);
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn continued_busy_session_opens_read_only_and_does_not_record() {
        let root = temp_root("read-only");
        let cwd = root.join("workspace");
        let mut first = SessionRuntime::open(options(&root, &cwd)).expect("open first");
        first.agent().prompt("held").expect("prompt");

        let mut continued = options(&root, &cwd);
        continued.selection = SessionSelection::Continue;
        let mut second = SessionRuntime::open(continued).expect("open second");
        assert!(second.read_only());
        assert!(!second.recording());
        assert!(
            second
                .drain_notices()
                .iter()
                .any(|notice| notice.text.contains("another process"))
        );
        let before = second.tree().expect("tree").len();
        second.agent().prompt("unsaved").expect("prompt second");
        assert_eq!(second.tree().expect("tree after").len(), before);

        close(&mut second);
        close(&mut first);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn explicit_bare_id_creates_while_missing_paths_fail() {
        let root = temp_root("selection");
        let cwd = root.join("workspace");
        let mut named = options(&root, &cwd);
        named.selection = SessionSelection::Session("chosen-id".to_owned());
        let mut runtime = SessionRuntime::open(named).expect("create named session");
        assert_eq!(runtime.id().as_deref(), Some("chosen-id"));
        assert!(
            runtime
                .drain_notices()
                .iter()
                .any(|notice| notice.text.contains("started a new session with that id")),
            "a reference that matched nothing is reported"
        );
        runtime.set_name("chosen title").expect("name");
        assert_eq!(runtime.name().as_deref(), Some("chosen title"));
        assert_eq!(runtime.title().as_deref(), Some("chosen title"));
        close(&mut runtime);

        // Read-only never creates anything.
        let mut read_only = options(&root, &cwd);
        read_only.selection = SessionSelection::Session("never-saved".to_owned());
        read_only.read_only = true;
        assert!(matches!(
            SessionRuntime::open(read_only),
            Err(SessionRuntimeError::InvalidOptions(_))
        ));
        let mut read_only = options(&root, &cwd.join("empty"));
        read_only.selection = SessionSelection::Continue;
        read_only.read_only = true;
        assert!(matches!(
            SessionRuntime::open(read_only),
            Err(SessionRuntimeError::InvalidOptions(_))
        ));

        let mut missing_path = options(&root, &cwd);
        missing_path.selection = SessionSelection::Session(
            root.join("does-not-exist.jsonl")
                .to_string_lossy()
                .into_owned(),
        );
        assert!(matches!(
            SessionRuntime::open(missing_path),
            Err(SessionRuntimeError::Session(SessionError::NotFound(_)))
        ));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn initial_model_and_thinking_settings_survive_resume_without_catalog_access() {
        let root = temp_root("initial-settings");
        let cwd = root.join("workspace");
        let selected = model("selected", "initial-model");
        let mut first_options = options(&root, &cwd);
        first_options.model = selected.clone();
        first_options.thinking_level = llm::THINKING_MEDIUM.to_owned();
        let mut first = SessionRuntime::open(first_options).expect("open");
        first.agent().prompt("persist settings").expect("prompt");
        let id = first.id().expect("id");
        close(&mut first);

        let mut resumed_options = options(&root, &cwd);
        resumed_options.selection = SessionSelection::Session(id);
        resumed_options.available_models = vec![selected.clone()];
        let mut resumed = SessionRuntime::open(resumed_options).expect("resume");
        assert_eq!(resumed.agent().state().model, selected);
        assert_eq!(resumed.agent().state().thinking_level, llm::THINKING_MEDIUM);
        close(&mut resumed);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn initial_fork_selection_copies_a_source_branch_into_a_new_session() {
        let root = temp_root("initial-fork");
        let cwd = root.join("workspace");
        let mut source = SessionRuntime::open(options(&root, &cwd)).expect("open source");
        source.agent().prompt("source question").expect("prompt");
        let source_id = source.id().expect("source id");
        close(&mut source);

        let mut fork_options = options(&root, &cwd);
        fork_options.selection = SessionSelection::Fork {
            source: source_id.clone(),
            at: None,
        };
        let mut fork = SessionRuntime::open(fork_options).expect("fork source");
        assert!(fork.resumed());
        assert_ne!(fork.id().as_deref(), Some(source_id.as_str()));
        let parent = fork
            .header()
            .expect("fork header")
            .parent_session
            .expect("parent session");
        assert!(
            parent.ends_with(&format!("_{source_id}.jsonl")),
            "pi records the source path, got {parent:?}"
        );
        assert_eq!(fork.agent().state().messages.len(), 2);
        close(&mut fork);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resuming_a_legacy_file_forks_it_into_a_continuable_v3_session() {
        let root = temp_root("legacy");
        let cwd = root.join("workspace");
        let legacy = root.join("legacy.jsonl");
        fs::create_dir_all(&root).expect("make root");
        fs::write(
            &legacy,
            concat!(
                "{\"type\":\"session\",\"id\":\"legacy-source\",\"timestamp\":\"2026-01-01T00:00:00.000Z\",\"cwd\":\"/old\"}\n",
                "{\"type\":\"message\",\"timestamp\":\"2026-01-01T00:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":\"old question\",\"timestamp\":1}}\n",
                "{\"type\":\"message\",\"timestamp\":\"2026-01-01T00:00:02.000Z\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"old answer\"}],\"api\":\"test\",\"provider\":\"legacy\",\"model\":\"legacy-model\",\"usage\":{},\"timestamp\":2}}\n"
            ),
        )
        .expect("write legacy fixture");

        let mut session_options = options(&root, &cwd);
        session_options.selection =
            SessionSelection::Session(legacy.to_string_lossy().into_owned());
        session_options.available_models = vec![model("legacy", "legacy-model")];
        let mut runtime = SessionRuntime::open(session_options).expect("fork legacy");
        assert!(runtime.resumed());
        assert_ne!(runtime.path().as_deref(), Some(legacy.as_path()));
        assert_eq!(
            runtime
                .header()
                .expect("fork header")
                .parent_session
                .as_deref(),
            Some(legacy.to_string_lossy().as_ref())
        );
        assert_eq!(runtime.agent().state().messages.len(), 2);
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn compaction_round_trips_details_and_projects_a_summary_context_message() {
        let root = temp_root("compaction");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("old question").expect("prompt");
        let retained = llm::Message::Assistant(Box::new(assistant(
            "kept answer",
            "fallback",
            "fallback-model",
        )));
        runtime
            .record_compaction(
                CompactionSummary {
                    summary: "Earlier work.".to_owned(),
                    tokens_before: 148_002,
                    cost_before: 5.0,
                    retained_messages: 1,
                    timestamp: 1_756_044_151_512,
                },
                std::slice::from_ref(&retained),
            )
            .expect("record compaction");
        let id = runtime.id().expect("id");
        close(&mut runtime);

        let mut resumed = options(&root, &cwd);
        resumed.selection = SessionSelection::Session(id);
        let mut runtime = SessionRuntime::open(resumed).expect("reopen");
        let restored = runtime.restored();
        assert_eq!(restored.compactions.len(), 1);
        assert_eq!(restored.compactions[0].cost_before, 5.0);
        assert_eq!(restored.compactions[0].retained_messages, 1);
        assert_eq!(restored.compactions[0].tokens_before, 148_002);
        assert_eq!(restored.messages.len(), 2);
        assert!(
            restored.messages[0]
                .text_preview()
                .contains("<conversation-summary>")
        );
        assert_eq!(restored.messages[1].text_preview(), "kept answer");
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn agent_compaction_event_persists_the_same_live_context_cut() {
        let root = temp_root("agent-compaction");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("old question").expect("old prompt");
        runtime
            .agent()
            .prompt("latest question")
            .expect("latest prompt");
        let retained = runtime.agent().state().messages[2..].to_vec();
        runtime
            .agent()
            .compact(
                llm::Message::User(llm::UserMessage::text(
                    "<conversation-summary>\nOld work\n</conversation-summary>",
                    3,
                )),
                retained.clone(),
                agent::CompactionInfo {
                    summary: "Old work".to_owned(),
                    tokens_before: 42,
                    cost_before: 1.25,
                    retained_messages: retained.len(),
                    timestamp: 3,
                },
            )
            .expect("compact live agent");
        let id = runtime.id().expect("id");
        close(&mut runtime);

        let mut reopened_options = options(&root, &cwd);
        reopened_options.selection = SessionSelection::Session(id);
        let mut reopened = SessionRuntime::open(reopened_options).expect("reopen");
        let restored = reopened.restored();
        assert_eq!(restored.messages.len(), retained.len() + 1);
        assert!(
            restored.messages[0]
                .text_preview()
                .contains("<conversation-summary>")
        );
        assert_eq!(&restored.messages[1..], retained.as_slice());
        assert_eq!(restored.compactions[0].cost_before, 1.25);
        close(&mut reopened);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn switching_attaches_the_target_before_closing_the_current_recorder() {
        let root = temp_root("switch");
        let cwd = root.join("workspace");
        let mut current = SessionRuntime::open(options(&root, &cwd)).expect("open current");
        current.agent().prompt("current question").expect("prompt");
        let original = current.handle().expect("current handle");

        let mut target = SessionRuntime::open(options(&root, &cwd)).expect("open target");
        target.agent().prompt("target question").expect("prompt");
        let target_handle = target.handle().expect("target handle");
        close(&mut target);

        let switched = current
            .switch_to(&target_handle.id)
            .expect("attach target before closing current");
        assert_eq!(switched.id, target_handle.id);
        current
            .agent()
            .prompt("only in target")
            .expect("record after switch");
        assert!(
            String::from_utf8_lossy(&fs::read(&target_handle.path).expect("target log"))
                .contains("only in target")
        );
        assert!(
            !String::from_utf8_lossy(&fs::read(&original.path).expect("original log"))
                .contains("only in target")
        );
        close(&mut current);
        let _ = fs::remove_dir_all(root);
    }

    /// Requests carry the session they belong to: its id keys every
    /// provider's prompt cache and session headers, so a switch must move it.
    #[test]
    fn requests_follow_the_session_the_agent_is_attached_to() {
        let root = temp_root("request-session");
        let cwd = root.join("workspace");
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let capture = seen.clone();
        let mut current_options = options(&root, &cwd);
        current_options.responder = Some(Arc::new(move |model, _, request| {
            capture
                .lock()
                .expect("captured ids")
                .push(request.session_id.clone());
            Ok(assistant("answer", &model.provider, &model.id))
        }));
        let mut current = SessionRuntime::open(current_options).expect("open current");
        current.agent().prompt("first").expect("prompt");
        let original = current.id().expect("original id");

        let mut target = SessionRuntime::open(options(&root, &cwd)).expect("open target");
        target.agent().prompt("target question").expect("prompt");
        let target_id = target.id().expect("target id");
        close(&mut target);
        current.switch_to(&target_id).expect("switch");
        current.agent().prompt("after resume").expect("prompt");

        let clone = current.clone_session().expect("clone");
        current.agent().prompt("after clone").expect("prompt");

        assert_eq!(
            *seen.lock().expect("captured ids"),
            [original, target_id, clone.id.clone()],
        );
        assert_eq!(current.agent().session_id(), clone.id);
        close(&mut current);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn branches_labels_clone_exports_and_imports_delegate_to_the_session_store() {
        let root = temp_root("tree");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("first question").expect("first");
        runtime.agent().prompt("second question").expect("second");
        runtime.agent().prompt("third question").expect("third");
        runtime.label(1, "before experiment").expect("label");
        assert_eq!(
            runtime.branch_points()[0].label.as_deref(),
            Some("before experiment")
        );

        let original = runtime.handle().expect("original");
        let target = runtime.fork_to(2).expect("rewind");
        // Rewinding to a message lands just before it, as pi does: the
        // message comes back for the editor instead of staying behind as a
        // turn without a reply, and the context ends with pi's branch
        // summary of what was left.
        assert_eq!(target.prompt, "second question");
        let messages = runtime.agent().state().messages;
        assert_eq!(messages.len(), 3, "{messages:#?}");
        assert_eq!(messages[0].text_preview(), "first question");
        assert!(
            messages[2]
                .text_preview()
                .contains("summary of a branch that this conversation came back from")
        );
        assert!(
            !messages
                .iter()
                .any(|message| message.text_preview() == "second question")
        );
        runtime
            .agent()
            .prompt("different direction")
            .expect("branch prompt");

        // The abandoned branch is still listed, indented beside the new one,
        // and choosing it resumes it at its newest entry.
        let points = runtime.branch_points();
        let texts = points
            .iter()
            .map(|point| (point.text.as_str(), point.depth, point.on_path))
            .collect::<Vec<_>>();
        assert_eq!(
            texts,
            [
                ("first question", 0, true),
                ("second question", 1, false),
                ("third question", 1, false),
                ("different direction", 1, true),
            ]
        );
        assert!(points[3].current);
        let resumed = runtime.fork_to(3).expect("return to the old branch");
        assert!(!resumed.on_path);
        let messages = runtime.agent().state().messages;
        assert!(
            messages
                .iter()
                .any(|message| message.text_preview() == "third question"),
            "{messages:#?}"
        );
        assert!(
            !messages
                .iter()
                .any(|message| message.text_preview() == "different direction")
        );
        let target = runtime
            .branch_points()
            .into_iter()
            .find(|point| point.text == "different direction")
            .expect("new branch listed");
        runtime
            .fork_to(target.index)
            .expect("back to the new branch");
        let original_bytes = fs::read(&original.path).expect("read original");

        let clone = runtime.clone_session().expect("clone");
        assert_ne!(clone.id, original.id);
        assert_eq!(
            fs::read(&original.path).expect("re-read original"),
            original_bytes
        );
        runtime
            .agent()
            .prompt("only in clone")
            .expect("clone prompt");
        assert!(
            !String::from_utf8_lossy(&fs::read(&original.path).expect("original"))
                .contains("only in clone")
        );

        let markdown = String::from_utf8(runtime.export(ExportFormat::Markdown).expect("markdown"))
            .expect("utf8");
        assert!(markdown.contains("different direction"));
        assert!(markdown.contains("only in clone"));
        let raw = runtime.export(ExportFormat::Jsonl).expect("jsonl");
        assert!(String::from_utf8_lossy(&raw).contains("\"type\":\"session\""));

        let import_root = root.join("imported-workspace");
        let source = runtime.path().expect("clone path");
        let mut imported_options = options(&root, &import_root);
        imported_options.selection = SessionSelection::New;
        let mut imported = SessionRuntime::open(imported_options).expect("import target");
        let imported_handle = imported
            .import_session(source.to_string_lossy().as_ref())
            .expect("import");
        assert_ne!(imported_handle.id, clone.id);
        assert_eq!(
            imported
                .header()
                .expect("imported header")
                .parent_session
                .as_deref(),
            Some(source.to_string_lossy().as_ref())
        );

        close(&mut imported);
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn callbacks_and_custom_entries_are_delivered_without_a_catalog() {
        let root = temp_root("callbacks");
        let cwd = root.join("workspace");
        let notices = Arc::new(AtomicUsize::new(0));
        let notice_count = notices.clone();
        let model_requests = Arc::new(AtomicUsize::new(0));
        let request_count = model_requests.clone();

        let mut first_options = options(&root, &cwd);
        first_options.selection = SessionSelection::Continue;
        first_options.on_notice = Some(Arc::new(move |_| {
            notice_count.fetch_add(1, Ordering::Relaxed);
        }));
        let mut first = SessionRuntime::open(first_options).expect("open");
        first
            .record_custom("planner", serde_json::json!({"phase": "review"}))
            .expect("record custom");
        first.agent().set_model(model("dynamic", "resolved"));
        first.agent().prompt("save state").expect("prompt");
        let id = first.id().expect("id");
        close(&mut first);

        let mut second = options(&root, &cwd);
        second.selection = SessionSelection::Session(id);
        second.model_resolver =
            Some(Arc::new(move |provider, model_id| {
                request_count.fetch_add(1, Ordering::Relaxed);
                Ok((provider == "dynamic" && model_id == "resolved")
                    .then(|| model(provider, model_id)))
            }));
        let mut second = SessionRuntime::open(second).expect("resume with resolver");
        assert_eq!(model_requests.load(Ordering::Relaxed), 1);
        assert_eq!(second.agent().state().model.provider, "dynamic");
        assert_eq!(
            second.restored().custom.get("planner"),
            Some(&serde_json::json!({"phase": "review"}))
        );
        assert_eq!(notices.load(Ordering::Relaxed), 1);
        close(&mut second);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn with_tree_inspects_the_live_tree_without_a_snapshot() {
        let root = temp_root("with-tree");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("borrowed").expect("prompt");

        assert_eq!(
            runtime.with_tree(Tree::len),
            runtime.tree().map(|tree| tree.len())
        );
        assert_eq!(runtime.title().as_deref(), Some("borrowed"));
        assert_eq!(runtime.name(), None);
        close(&mut runtime);

        let mut options = options(&root, &cwd);
        options.selection = SessionSelection::NoSession;
        let mut detached = SessionRuntime::open(options).expect("open no-session");
        assert_eq!(detached.with_tree(Tree::len), None);
        close(&mut detached);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn custom_messages_and_branch_summaries_join_the_restored_context_like_pi() {
        let root = temp_root("pi-context");
        let cwd = root.join("workspace");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(&cwd, None, "pi-context")
            .expect("create");
        writer
            .append(
                Entry::message(&llm::Message::User(llm::UserMessage::text("question", 1)))
                    .expect("encode user"),
            )
            .expect("append user");
        writer
            .append(
                Entry::message(&llm::Message::Assistant(Box::new(assistant(
                    "answer",
                    "fallback",
                    "fallback-model",
                ))))
                .expect("encode assistant"),
            )
            .expect("append assistant");
        writer
            .append(Entry {
                kind: sessionlog::TYPE_CUSTOM_MESSAGE.to_owned(),
                custom_type: "memory".to_owned(),
                content: Some(serde_json::json!([{"type": "text", "text": "remember the plan"}])),
                display: Some(false),
                ..Entry::default()
            })
            .expect("append custom message");
        writer
            .append(Entry {
                kind: sessionlog::TYPE_BRANCH_SUMMARY.to_owned(),
                from_id: "abandoned".to_owned(),
                summary: "tried a rewrite that failed".to_owned(),
                ..Entry::default()
            })
            .expect("append branch summary");
        writer.close().expect("close");

        let mut session_options = options(&root, &cwd);
        session_options.selection = SessionSelection::Session("pi-context".to_owned());
        let mut runtime = SessionRuntime::open(session_options).expect("open");
        let messages = runtime.agent().state().messages;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2].role(), "user");
        assert_eq!(messages[2].text_preview(), "remember the plan");
        assert_eq!(
            messages[3].text_preview(),
            format!("{BRANCH_SUMMARY_PREFIX}tried a rewrite that failed{BRANCH_SUMMARY_SUFFIX}")
        );
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pi_context_edits_and_system_messages_restore_like_pi() {
        // pi 0.86+ sessions carry `system` messages and `context_edit`
        // entries (session format v3, `buildSessionProjection`).
        let root = temp_root("context-edit");
        let cwd = root.join("workspace");
        let store = Store::new(root.join("sessions"));
        let mut writer = store
            .create_with_id(&cwd, None, "context-edit")
            .expect("create");
        let mut system =
            Entry::message(&llm::Message::User(llm::UserMessage::text("x", 1))).expect("encode");
        system.message = Some(serde_json::json!({
            "role": "system",
            "content": "",
            "sections": {"preamble": "You are a coding assistant running inside pi"},
            "timestamp": 1
        }));
        writer.append(system).expect("append system");
        writer
            .append(
                Entry::message(&llm::Message::User(llm::UserMessage::text("question", 1)))
                    .expect("encode user"),
            )
            .expect("append user");
        let dropped = writer
            .append(
                Entry::message(&llm::Message::Assistant(Box::new(assistant(
                    "cut off attempt",
                    "fallback",
                    "fallback-model",
                ))))
                .expect("encode attempt"),
            )
            .expect("append attempt");
        let edited = writer
            .append(
                Entry::message(&llm::Message::Assistant(Box::new(assistant(
                    "original answer",
                    "fallback",
                    "fallback-model",
                ))))
                .expect("encode answer"),
            )
            .expect("append answer");
        let mut omission: Entry = serde_json::from_value(serde_json::json!({
            "type": "context_edit", "id": "e1", "parentId": null,
            "timestamp": "2026-12-01T00:00:00.000Z",
            "targetId": dropped, "replacement": null
        }))
        .expect("decode omission");
        omission.id.clear();
        assert_eq!(omission.replacement, Some(Value::Null), "null is kept");
        writer.append(omission).expect("append omission");
        writer
            .append(Entry {
                kind: sessionlog::TYPE_CONTEXT_EDIT.to_owned(),
                target_id: edited,
                replacement: Some(serde_json::json!({"content": "edited answer"})),
                ..Entry::default()
            })
            .expect("append replacement");
        writer.close().expect("close");

        let raw = fs::read_to_string(store.resolve(&cwd, "context-edit").expect("resolve").path)
            .expect("read file");
        assert!(
            raw.contains(r#""replacement":null"#),
            "an omission is written as pi writes it"
        );

        let mut session_options = options(&root, &cwd);
        session_options.selection = SessionSelection::Session("context-edit".to_owned());
        let mut runtime = SessionRuntime::open(session_options).expect("open");
        let messages = runtime.agent().state().messages;
        let previews = messages
            .iter()
            .map(|message| format!("{}:{}", message.role(), message.text_preview()))
            .collect::<Vec<_>>();
        assert_eq!(previews, ["user:question", "assistant:edited answer"]);
        assert!(
            runtime
                .drain_notices()
                .iter()
                .all(|notice| !notice.text.contains("unknown message role")),
            "system messages are prompt state, not a warning"
        );
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_retried_attempt_is_recorded_as_a_context_edit() {
        let root = temp_root("omit-retry");
        let cwd = root.join("workspace");
        let calls = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&calls);
        let mut session_options = options(&root, &cwd);
        session_options.responder = Some(Arc::new(move |model, _, _| {
            let mut calls = counter.lock().expect("calls");
            *calls += 1;
            if *calls == 1 {
                let mut failed = assistant("", &model.provider, &model.id);
                failed.stop_reason = "error".to_owned();
                failed.error_message = "503 service unavailable".to_owned();
                return Ok(failed);
            }
            Ok(assistant("recovered", &model.provider, &model.id))
        }));
        let mut runtime = SessionRuntime::open(session_options).expect("open");
        crate::turns::run_prompt(
            runtime.agent(),
            "hello",
            &crate::turns::RetryPolicy {
                base_delay: std::time::Duration::from_millis(1),
                ..crate::turns::RetryPolicy::default()
            },
            None,
        )
        .expect("prompt");
        runtime.sync().expect("sync");
        let (failed_id, edit_target) = runtime
            .with_tree(|tree| {
                let path = tree.path(tree.leaf());
                let failed = path
                    .iter()
                    .find(|entry| {
                        entry
                            .message
                            .as_ref()
                            .and_then(|message| message.get("stopReason"))
                            .and_then(Value::as_str)
                            == Some("error")
                    })
                    .map(|entry| entry.id.clone());
                let edit = path
                    .iter()
                    .find(|entry| entry.kind == sessionlog::TYPE_CONTEXT_EDIT)
                    .map(|entry| (entry.target_id.clone(), entry.replacement.clone()));
                (failed, edit)
            })
            .expect("tree");
        let (target, replacement) = edit_target.expect("context_edit written");
        assert_eq!(Some(target), failed_id);
        assert_eq!(replacement, Some(Value::Null));
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tree_navigation_records_the_live_thinking_level_on_the_new_branch() {
        // pi #11451: the branch navigated to may end in another level.
        let root = temp_root("live-thinking");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("first").expect("first");
        runtime.agent().set_thinking_level("high");
        runtime.agent().prompt("second").expect("second");
        // Back to before "first": the path there last recorded the initial
        // level, while the live one is "high".
        runtime.fork_to(1).expect("rewind");
        let recorded = runtime
            .with_tree(|tree| restore_from_tree(tree, None).thinking_level)
            .expect("tree");
        assert_eq!(recorded, "high");
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rewinding_records_the_abandoned_tip_as_the_branch_summary_origin() {
        let root = temp_root("from-id");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("first").expect("first");
        runtime.agent().prompt("second").expect("second");
        let abandoned_tip = runtime
            .with_tree(|tree| tree.leaf().map(str::to_owned))
            .flatten()
            .expect("leaf");

        let target = runtime.fork_to(2).expect("rewind");
        let summary = runtime
            .with_tree(|tree| {
                tree.path(tree.leaf())
                    .into_iter()
                    .find(|entry| entry.kind == sessionlog::TYPE_BRANCH_SUMMARY)
                    .cloned()
            })
            .flatten()
            .expect("branch summary");
        assert_eq!(summary.from_id, abandoned_tip);
        // The rewind lands on the message before the chosen one (the first
        // reply), so the abandoned "second" and the summary both hang from
        // it, which a branch listing counts without a per-point scan.
        let target_parent = runtime
            .with_tree(|tree| {
                tree.entry(&target.id)
                    .and_then(|entry| entry.parent_id.clone())
            })
            .flatten()
            .expect("target parent");
        assert_eq!(summary.parent_id.as_deref(), Some(target_parent.as_str()));
        let siblings = runtime
            .with_tree(|tree| tree.children(Some(&target_parent)).len())
            .expect("tree");
        assert_eq!(siblings, 2);

        // Rewinding to the very first message empties the context instead
        // of failing for want of a parent message.
        let first = runtime.fork_to(1).expect("rewind to the start");
        assert_eq!(first.prompt, "first");
        assert!(
            runtime
                .agent()
                .state()
                .messages
                .iter()
                .all(|message| message.text_preview() != "first")
        );
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn session_names_collapse_line_breaks() {
        let root = temp_root("name-lines");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime
            .set_name("  first line\r\nsecond\n\nthird  ")
            .expect("name");
        assert_eq!(runtime.name().as_deref(), Some("first line second third"));
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn compaction_reuses_recorded_messages_instead_of_writing_them_twice() {
        let root = temp_root("compaction-reuse");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        runtime.agent().prompt("old question").expect("old prompt");
        runtime
            .agent()
            .prompt("latest question")
            .expect("latest prompt");
        let retained = runtime.agent().state().messages[2..].to_vec();
        let count_messages = |tree: &Tree| {
            tree.all()
                .iter()
                .filter(|entry| entry.kind == sessionlog::TYPE_MESSAGE)
                .count()
        };
        let before = runtime.with_tree(count_messages).expect("count");

        runtime
            .agent()
            .compact(
                llm::Message::User(llm::UserMessage::text("<conversation-summary/>", 3)),
                retained.clone(),
                agent::CompactionInfo {
                    summary: "Old work".to_owned(),
                    tokens_before: 42,
                    cost_before: 0.5,
                    retained_messages: retained.len(),
                    timestamp: 3,
                },
            )
            .expect("compact");

        let (after, first_kept) = runtime
            .with_tree(|tree| {
                let compaction = tree
                    .all()
                    .into_iter()
                    .find(|entry| entry.kind == sessionlog::TYPE_COMPACTION)
                    .expect("compaction entry");
                let first_kept = tree
                    .entry(&compaction.first_kept_entry_id)
                    .and_then(|entry| entry.message.clone());
                (count_messages(tree), first_kept)
            })
            .expect("tree");
        assert_eq!(
            after, before,
            "retained messages are referenced, not rewritten"
        );
        assert_eq!(
            first_kept,
            Some(serde_json::to_value(&retained[0]).expect("encode retained"))
        );
        let restored = runtime.restored();
        assert_eq!(restored.messages.len(), retained.len() + 1);
        assert_eq!(&restored.messages[1..], retained.as_slice());
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn append_context_message_updates_context_and_records_in_session_log() {
        let root = temp_root("append-ctx");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open");
        let before = runtime.agent().state().messages.len();
        let stage2 = llm::Message::User(llm::UserMessage::text(
            "INDEPENDENT AUDIT STAGE 2 COMPARISON",
            42,
        ));
        runtime
            .append_context_message(stage2)
            .expect("append context message");
        let after = runtime.agent().state().messages;
        assert_eq!(after.len(), before + 1);
        assert!(
            after
                .last()
                .is_some_and(|m| m.text_preview().contains("STAGE 2 COMPARISON")),
            "expected appended Stage-2 message in agent context"
        );
        let recorded = runtime
            .with_tree(|tree| {
                tree.all()
                    .iter()
                    .filter(|e| e.kind == sessionlog::TYPE_MESSAGE)
                    .count()
            })
            .expect("tree");
        assert!(recorded >= 1, "expected appended message persisted in log");
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }
}
