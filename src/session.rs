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

    /// Appends one pi-compatible custom entry ONLY IF the active session writer's
    /// session ID matches `expected_session_id` atomically under the recorder lock
    /// (preventing cross-session log contamination on concurrent session switches; R10-07).
    /// Returns `Ok(None)` when the recorder is attached to a different session.
    pub fn record_for_session(
        &self,
        expected_session_id: &str,
        custom_type: impl Into<String>,
        data: Value,
    ) -> Result<Option<String>> {
        self.recorder.append_for_session(
            expected_session_id,
            Entry {
                kind: sessionlog::TYPE_CUSTOM.to_owned(),
                custom_type: custom_type.into(),
                data: Some(data),
                ..Entry::default()
            },
        )
    }

    /// Returns the active recorder's session ID, if a writer is attached.
    pub fn session_id(&self) -> Option<String> {
        self.recorder.session_id()
    }

    /// Every `custom_type` payload on the current branch, oldest first.
    pub fn custom_values(&self, custom_type: &str) -> Vec<Value> {
        self.session_id_and_custom_values(custom_type).1
    }

    /// R21-P1-03: Atomically reads `(writer_session_id, custom_values)` from ONE recorder lock
    /// so a concurrent session swap can NEVER pair session A's ID with session B's entries!
    pub fn session_id_and_custom_values(&self, custom_type: &str) -> (Option<String>, Vec<Value>) {
        let (sid, entries) = self.session_id_and_custom_entries(custom_type);
        (sid, entries.into_iter().flatten().collect())
    }

    /// R41B-F6-1: Atomically reads `(writer_session_id, custom_entry_data_options)` from ONE
    /// recorder lock, preserving `None` payloads (`data: null` or omitted `data`) so strict
    /// fail-closed callers such as `AdvisorRuntime::restore` NEVER silently drop corrupt entries!
    pub fn session_id_and_custom_entries(
        &self,
        custom_type: &str,
    ) -> (Option<String>, Vec<Option<Value>>) {
        self.recorder
            .with_id_and_tree(|sid, tree| {
                let values = tree
                    .path(tree.leaf())
                    .into_iter()
                    .filter(|entry| {
                        entry.kind == sessionlog::TYPE_CUSTOM && entry.custom_type == custom_type
                    })
                    .map(|entry| entry.data.clone())
                    .collect();
                (Some(sid.to_owned()), values)
            })
            .unwrap_or_else(|| (None, Vec::new()))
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
    /// R35-P1-12: Count of semantically invalid effective-context entries (`TYPE_MESSAGE` or
    /// `TYPE_CUSTOM_MESSAGE` with missing or undecodable payload) skipped during restoration.
    /// Treated as recovery-significant corruption by destination verification and startup checks!
    pub corrupt_context_entries: usize,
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
    /// R32-P0-10: True when opening/attaching the initial session log truncated a damaged tail
    /// (`LoadReport::repaired_tail`) or skipped unreadable lines (`LoadReport::skipped_lines > 0`),
    /// preserved across startup so crash recovery NEVER promotes an already-repaired destination!
    startup_repaired_or_skipped: bool,
    #[cfg(test)]
    fail_next_rotation_finalize: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    before_rotation_finalize_hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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

        // R30-P1-04: Guarantee the attached Agent carries the exact recording writer's session ID
        // BEFORE subscribing `bridge_agent_event` (covers BOTH `SessionRuntime::open` and `attach`).
        if let Some(writer) = opened.writer.as_ref() {
            agent.set_session_id(writer.id().to_owned());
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
            startup_repaired_or_skipped: opened.startup_repaired_or_skipped,
            #[cfg(test)]
            fail_next_rotation_finalize: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            before_rotation_finalize_hook: Mutex::new(None),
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

    /// R32-P0-10: Returns true when startup session attachment repaired a truncated tail or
    /// skipped unreadable JSONL lines on the initially opened session.
    pub fn startup_repaired_or_skipped(&self) -> bool {
        self.startup_repaired_or_skipped
    }

    /// R29-P1-04: Durably records a local compaction into `expected_session_id`'s open session
    /// log while the caller still holds `LifecycleTransitionGuard` (preventing concurrent session
    /// switches from writing session A's compaction into session B!). Idempotent against crash
    /// recovery replays via exact `(timestamp, summary)` detection on the active branch.
    #[cfg(test)]
    pub(crate) fn record_compaction_for_session(
        &self,
        expected_session_id: &str,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<bool> {
        self.recorder
            .append_compaction_for_session(expected_session_id, summary, retained)
    }

    /// R32-P1-03: Predecessor-checked direct compaction recording used by Stage 7 post-commit so
    /// even the immediate recording path enforces exact leaf/tail consistency!
    pub(crate) fn record_compaction_for_session_checked(
        &self,
        expected_session_id: &str,
        expected_leaf_id: Option<&str>,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<bool> {
        self.recorder.append_compaction_for_session_checked(
            expected_session_id,
            expected_leaf_id,
            summary,
            retained,
        )
    }

    /// R31-P1-03: Returns the current active session log leaf entry ID, if recording.
    pub(crate) fn current_leaf_id(&self) -> Option<String> {
        self.recorder
            .snapshot()
            .and_then(|tree| tree.leaf().map(str::to_owned))
    }

    /// R29-P1-04 + R31-P1-03: Crash-recovery replay for a committed Auto Mode local compaction
    /// whose durable `TYPE_COMPACTION` session-log write was interrupted before clearing
    /// `pending_compaction_recordings`. Enforces predecessor leaf / tail consistency so replaying
    /// a stale compaction AFTER newer messages `M` were appended NEVER duplicates `retained` or
    /// hides `M`!
    pub(crate) fn replay_pending_compaction_to_session(
        &self,
        expected_session_id: &str,
        session_path: Option<&Path>,
        expected_leaf_id: Option<&str>,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<bool> {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        // R36-P1-11 + R37-P1-02: Establish ONE unambiguous canonical target path BEFORE touching
        // any file. When `session_path` is specified, NEVER fall back to ID-based `store.resolve`
        // if that exact file is missing (preventing D's compaction from landing on same-ID
        // duplicate E!). For legacy pathless entries, reject ambiguous multi-file same-ID sets!
        let resolved_target_path: PathBuf = if let Some(explicit_path) = session_path {
            if !explicit_path.is_file() {
                return Err(SessionError::NotFound(format!(
                    "pending compaction target session file {} is unavailable",
                    explicit_path.display()
                ))
                .into());
            }
            canon(explicit_path)
        } else {
            let mut matching_paths = std::collections::BTreeSet::new();
            if let Some(handle) = self.recorder.handle()
                && handle.id == expected_session_id
                && handle.path.is_file()
            {
                matching_paths.insert(canon(&handle.path));
            }
            // R38-P1-05: Use strict, fallible cross-shard enumeration so unreadable shard
            // directories or session files fail closed instead of falsely proving uniqueness!
            for candidate_path in self
                .store
                .find_all_paths_by_session_id_strict(expected_session_id)?
            {
                if candidate_path.is_file() {
                    matching_paths.insert(canon(&candidate_path));
                }
            }
            if matching_paths.len() > 1 {
                return Err(SessionError::Ambiguous(format!(
                    "legacy pathless compaction for session `{expected_session_id}` matches {} distinct session files",
                    matching_paths.len()
                ))
                .into());
            }
            match matching_paths.into_iter().next() {
                Some(only_path) => only_path,
                None => {
                    return Err(SessionError::NotFound(expected_session_id.to_owned()).into());
                }
            }
        };

        let active_matches_target = self.recorder.session_id().as_deref()
            == Some(expected_session_id)
            && self
                .recorder
                .handle()
                .is_some_and(|handle| canon(&handle.path) == resolved_target_path);
        if active_matches_target {
            // R30-P1-03 + R36-P1-11 + R37-P1-02: When replaying into the currently attached live
            // session, hold exclusive lifecycle ownership, revalidate canonical path under writer
            // lock, AND reload the live Agent transcript + compaction list from the updated tree!
            let _lifecycle_guard = self.reserve_lifecycle_transition(
                "replay interrupted local compaction into active session",
            )?;
            let recorded = self.recorder.append_compaction_for_session_path_checked(
                expected_session_id,
                Some(&resolved_target_path),
                expected_leaf_id,
                summary,
                retained,
            )?;
            if recorded && let Some(tree) = self.recorder.snapshot() {
                let restored = restore_from_tree(&tree, tree.leaf());
                let compactions = restored.compactions.iter().map(compaction_info).collect();
                self.agent.set_context(restored.messages, compactions);
            }
            return Ok(recorded);
        }
        let (mut writer, _) = self.store.attach(&resolved_target_path)?;
        if writer.id() != expected_session_id || canon(writer.path()) != resolved_target_path {
            let _ = writer.close();
            return Ok(false);
        }
        if writer.read_only() {
            let _ = writer.close();
            return Err(SessionError::ReadOnly.into());
        }
        append_compaction_idempotent_checked(
            &mut writer,
            expected_leaf_id,
            true,
            summary,
            retained,
        )?;
        writer.close()?;
        Ok(true)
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
        self.recorder.name()
    }

    /// Uses the same name → first user message → ID fallback as session lists.
    pub fn title(&self) -> Option<String> {
        self.recorder.title()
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
        let _lifecycle_guard = self
            .reserve_idle_transition("wait for the current response to finish before rewinding")?;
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
        let _lifecycle_guard =
            self.reserve_idle_transition("wait for the current response to finish before cloning")?;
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
        let _lifecycle_guard = self.reserve_idle_transition(
            "wait for the current response to finish before switching sessions",
        )?;
        self.switch_to_reserved(reference)
    }

    fn switch_to_reserved(&self, reference: &str) -> Result<SessionHandle> {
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
        let _lifecycle_guard = self
            .reserve_idle_transition("wait for the current response to finish before importing")?;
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
        self.rotate_to_fresh_session_with_auth(handover_message, target_model, None, name)
    }

    #[cfg(test)]
    pub(crate) fn inject_next_rotation_finalize_failure(&self) {
        self.fail_next_rotation_finalize
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn set_before_rotation_finalize_hook(&self, hook: Option<Box<dyn FnOnce() + Send>>) {
        *lock(&self.before_rotation_finalize_hook) = hook;
    }

    /// R26-P1-04: Public/crate entry allowing outer Auto transitions to hold the
    /// `LifecycleTransitionGuard` continuously across rotation, destination persistence, and rollback!
    pub(crate) fn reserve_lifecycle_transition(
        &self,
        message: &str,
    ) -> Result<agent::LifecycleTransitionGuard> {
        self.reserve_idle_transition(message)
    }

    /// R26-P1-04: Switches sessions while the caller already holds `LifecycleTransitionGuard`.
    pub(crate) fn switch_to_with_guard(
        &self,
        reference: &str,
        _guard: &agent::LifecycleTransitionGuard,
    ) -> Result<SessionHandle> {
        self.switch_to_reserved(reference)
    }

    /// R37-P0-11: Reattaches DIRECTLY to an exact captured canonical session file path while the
    /// caller holds `LifecycleTransitionGuard`, verifying BOTH `session_id` AND canonical path
    /// equality (never resolving via ID where a same-ID canonical sibling D could shadow E!).
    pub(crate) fn switch_to_exact_path_with_guard(
        &self,
        target_path: &Path,
        expected_session_id: &str,
        _guard: &agent::LifecycleTransitionGuard,
    ) -> Result<SessionHandle> {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let expected_canon = canon(target_path);
        if let Some(current) = self.handle()
            && canon(&current.path) == expected_canon
            && current.id == expected_session_id
        {
            return Ok(current);
        }
        if !target_path.is_file() {
            return Err(SessionError::NotFound(format!(
                "source session file {} is no longer available",
                target_path.display()
            ))
            .into());
        }
        let (mut writer, report) = self.store.attach(&expected_canon)?;
        if writer.id() != expected_session_id || canon(writer.path()) != expected_canon {
            let found_id = writer.id().to_owned();
            let _ = writer.close();
            return Err(SessionError::NotFound(format!(
                "source session file {} identity mismatch (expected `{expected_session_id}`, found `{found_id}`)",
                target_path.display()
            ))
            .into());
        }
        let handle = self.adopt_writer(writer, "switched to", None)?;
        for notice in report_notices(&report) {
            self.notices.push("Session", notice);
        }
        Ok(handle)
    }

    /// B07: Atomic fresh-session rotation applying BOTH destination model AND pinned
    /// `required_auth` together so the new model is NEVER exposed without its pinned credential!
    pub fn rotate_to_fresh_session_with_auth(
        &self,
        handover_message: Option<llm::Message>,
        target_model: Option<(llm::Model, String)>,
        required_auth: Option<crate::catalog::AuthMechanism>,
        name: Option<String>,
    ) -> Result<Option<SessionHandle>> {
        let lifecycle_guard = self.reserve_idle_transition(
            "wait for the current response to finish before rotating sessions",
        )?;
        self.rotate_to_fresh_session_with_auth_reserved(
            &lifecycle_guard,
            handover_message,
            target_model,
            required_auth,
            name,
        )
    }

    /// R26-P1-04 + R26-P1-05: Performs fresh-session rotation under a caller-held
    /// `LifecycleTransitionGuard`, clearing BOTH steering and follow-up queues atomically on
    /// destination adoption and restoring BOTH queues on verified source rollback.
    pub(crate) fn rotate_to_fresh_session_with_auth_reserved(
        &self,
        _lifecycle_guard: &agent::LifecycleTransitionGuard,
        handover_message: Option<llm::Message>,
        target_model: Option<(llm::Model, String)>,
        required_auth: Option<crate::catalog::AuthMechanism>,
        name: Option<String>,
    ) -> Result<Option<SessionHandle>> {
        // R8-17 + R26-P1-05: Snapshot BOTH steering and follow-up queues before rotation and
        // restore them ONLY if we remain on (or cleanly reattach) the source session!
        let prev_queues = self.agent.snapshot_queues();
        let prev_session_id = self.agent.session_id();
        if self.recording() {
            self.sync()?;
            let prev_handle = self.handle();
            let prev_path = prev_handle
                .as_ref()
                .map(|h| h.path.to_string_lossy().into_owned());
            let prev_context = self.agent.state().messages;
            let prev_compactions = self.agent.state().compactions;
            // Explicitly mark the source session to be preserved even if it had
            // no assistant turn yet; fresh-session rotation never deletes logs.
            self.recorder.mutate(|writer| {
                writer.keep();
                writer.sync()
            })?;
            let writer = self
                .store
                .create_with_id(&self.cwd, prev_path, sessionlog::new_session_id())
                .inspect_err(|_| self.agent.restore_queues(prev_queues.clone()))?;
            let keep_model = target_model.or_else(|| {
                let s = self.agent.state();
                Some((s.model, s.thinking_level))
            });
            let (prev_model, prev_thinking, _, _) = self.agent.model_and_streaming_meta();
            let prev_auth = self.agent.required_auth();
            // R9-11 + R26-P1-05: `adopt_writer_with_auth` atomically clears BOTH steering and
            // follow-up queues when installing destination session; rollback restores them if
            // reattaching source succeeds!
            let handle = self
                .adopt_writer_with_auth(
                    writer,
                    "rotated to fresh session",
                    keep_model.clone(),
                    required_auth,
                )
                .inspect_err(|_| self.agent.restore_queues(prev_queues.clone()))?;
            let finalize_res: Result<()> = (|| {
                #[cfg(test)]
                if let Some(hook) = lock(&self.before_rotation_finalize_hook).take() {
                    hook();
                }
                #[cfg(test)]
                if self
                    .fail_next_rotation_finalize
                    .swap(false, std::sync::atomic::Ordering::AcqRel)
                {
                    return Err(SessionRuntimeError::Session(SessionError::Io(
                        std::io::Error::other("injected rotation finalization failure"),
                    )));
                }
                // Ensure the brand-new session file always records its initial model and
                // thinking level even when they match the previous session's values (where
                // Agent::set_model / set_thinking_level skip emitting a change event).
                if let Some((ref m, ref thinking)) = keep_model {
                    if !m.provider.is_empty()
                        && !m.id.is_empty()
                        && m.provider == prev_model.provider
                        && m.id == prev_model.id
                    {
                        self.recorder.append(Entry {
                            kind: sessionlog::TYPE_MODEL_CHANGE.to_owned(),
                            provider: m.provider.clone(),
                            model_id: m.id.clone(),
                            ..Entry::default()
                        })?;
                    }
                    if !thinking.is_empty() && *thinking == prev_thinking {
                        self.recorder.append(Entry {
                            kind: sessionlog::TYPE_THINKING_LEVEL_CHANGE.to_owned(),
                            thinking_level: thinking.clone(),
                            ..Entry::default()
                        })?;
                    }
                }
                if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
                    self.set_name(name)?;
                }
                if let Some(msg) = handover_message {
                    let msg_val = serde_json::to_value(&msg).map_err(|err| {
                        SessionError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("failed serializing handover message: {err}"),
                        ))
                    })?;
                    self.recorder.append(Entry {
                        kind: sessionlog::TYPE_MESSAGE.to_owned(),
                        message: Some(msg_val),
                        ..Entry::default()
                    })?;
                    self.agent.set_context(vec![msg], Vec::new());
                }
                // Mark the newly rotated session as kept so clean exits before the first
                // assistant turn never unlink the freshly created session file.
                self.recorder.mutate(|writer| {
                    writer.keep();
                    writer.sync()
                })?;
                Ok(())
            })();
            if let Err(err) = finalize_res {
                if let Some(ref ph) = prev_handle {
                    match self.switch_to_reserved(&ph.path.to_string_lossy()) {
                        Ok(_) => {
                            // R10-11 + R26-P1-05: Restore original authentication, model, thinking,
                            // and BOTH queues ONLY after successfully returning to the source session!
                            self.agent.set_model_and_auth(prev_model, prev_auth);
                            self.agent.set_thinking_level(prev_thinking);
                            self.agent.restore_queues(prev_queues);
                            return Err(err);
                        }
                        Err(switch_err) => {
                            // R10-11 + R26-P1-05: Rollback to the source session FAILED — do NOT
                            // restore old queued messages onto the wrong destination session! Clear
                            // BOTH queues and propagate compound rollback failure so caller halts safely!
                            self.agent.clear_all_queues();
                            return Err(SessionRuntimeError::Session(SessionError::Io(
                                std::io::Error::other(format!(
                                    "session rotation failed ({err}) AND rollback to previous session `{}` failed ({switch_err}); cleared queued follow-ups to prevent misrouting",
                                    ph.path.display()
                                )),
                            )));
                        }
                    }
                } else {
                    self.agent.restore_session_context_atomic(
                        prev_session_id,
                        prev_context,
                        prev_compactions,
                        Some((prev_model, prev_auth, prev_thinking)),
                        prev_queues,
                    );
                    return Err(err);
                }
            }
            // R9-11 + R26-P1-05 + R27-P2-03: Source queues were ALREADY cleared atomically inside
            // `adopt_writer_with_auth` -> `set_session_context_atomic` BEFORE firing model/thinking
            // change listeners; do NOT clear again here so destination messages queued by a listener
            // are preserved cleanly!
            Ok(Some(handle))
        } else {
            let new_id = sessionlog::new_session_id();
            let messages = handover_message.into_iter().collect();
            let model_opt = target_model
                .as_ref()
                .map(|(m, t)| (m.clone(), required_auth, t.clone()));
            let (model_changed, thinking_changed) = self.agent.set_session_context_atomic(
                new_id.clone(),
                messages,
                Vec::new(),
                model_opt,
            );
            if let Some((model, thinking)) = target_model {
                self.agent.emit_session_switch_model_events(
                    new_id,
                    model,
                    model_changed,
                    thinking,
                    thinking_changed,
                );
            }
            // R9-11 + R26-P1-05 + R27-P2-03: Source queues were ALREADY cleared atomically inside
            // `set_session_context_atomic` BEFORE firing model/thinking change listeners!
            Ok(None)
        }
    }

    /// Appends a single context message (such as an Auto Mode Stage-2 audit
    /// comparison brief) to both the live agent context and the recorded v3
    /// session log without rotating sessions.
    pub fn append_context_message(&self, message: llm::Message) -> Result<()> {
        let _lifecycle_guard = self.reserve_idle_transition(
            "wait for the current response to finish before appending context",
        )?;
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

    /// R25-P1-06: Atomically reserves `Agent`'s idle lifecycle-transition slot across
    /// the entire session lookup, attachment, restoration, and recorder swap!
    fn reserve_idle_transition(&self, message: &str) -> Result<agent::LifecycleTransitionGuard> {
        self.agent
            .reserve_idle_lifecycle_transition()
            .map_err(|_| SessionRuntimeError::Busy(message.to_owned()))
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
        // R24-P1-05: Only forward `existing_auth` unconditionally when `keep` explicitly
        // preserves the caller's model; for ordinary session switches (`keep == None`),
        // `adopt_writer_with_auth` clears stale `required_auth` whenever the destination
        // session resolves to a different `(provider, model)`, matching `Agent::set_model`!
        let existing_auth = self.agent.required_auth();
        self.adopt_writer_with_auth(writer, action, keep, existing_auth)
    }

    fn adopt_writer_with_auth(
        &self,
        writer: Writer,
        action: &str,
        keep: Option<(llm::Model, String)>,
        required_auth: Option<crate::catalog::AuthMechanism>,
    ) -> Result<SessionHandle> {
        let restored = restore_from_tree(&writer.snapshot(), writer.leaf());
        let mut model_notices = Vec::new();
        let (prev_model, _, _) = self.agent.model_thinking_and_auth();
        let keep_explicit = keep.is_some();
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
        // R24-P1-05: Never carry a previous model's pinned authentication requirement onto a
        // DIFFERENT provider/model during ordinary session adoption (`keep == None`)!
        let destination_auth = if keep_explicit
            || (prev_model.provider == model.provider && prev_model.id == model.id)
        {
            required_auth
        } else {
            None
        };

        // R23-P1-04 + R24-P1-05: Atomically publish `(session_id, messages, compactions, model,
        // destination_auth, thinking)` under ONE `AgentInner.state` critical section BEFORE
        // swapping the session recorder so concurrent accounting flushes NEVER observe a mixed
        // `(old_id, new_messages)` or stale `(new_model, old_auth)` tuple!
        let compactions = restored.compactions.iter().map(compaction_info).collect();
        let handle = SessionHandle {
            id: writer.id().to_owned(),
            path: writer.path().to_path_buf(),
            read_only: writer.read_only(),
        };
        let (model_changed, thinking_changed) = self.agent.set_session_context_atomic(
            handle.id.clone(),
            restored.messages,
            compactions,
            Some((model.clone(), destination_auth, thinking_level.clone())),
        );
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
        self.agent.emit_session_switch_model_events(
            handle.id.clone(),
            model,
            model_changed,
            thinking_level,
            thinking_changed,
        );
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

/// Reads the most recent persisted session for `cwd` (read-only, without creating
/// or locking any session file) and returns `(provider/model_id, thinking_level)`
/// if a model was recorded. Used by external CLI `goshcoder auto status` to detect
/// configured-vs-persisted profile drift before a TUI session starts.
pub fn most_recent_persisted_executor(agent_dir: &Path, cwd: &Path) -> Option<(String, String)> {
    let store = Store::new(agent_dir.join("sessions"));
    let info = store.most_recent(cwd).ok().flatten()?;
    let (tree, _, _) = store.load(&info.path).ok()?;
    let restored = restore_from_tree(&tree, tree.leaf());
    if restored.provider.is_empty() || restored.model_id.is_empty() {
        return None;
    }
    Some((
        format!("{}/{}", restored.provider, restored.model_id),
        restored.thinking_level,
    ))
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
    let path = tree.path(leaf);
    let edits = collect_context_edits(&path);
    let context_entries = tree.context_path(leaf);
    let projected = project_context_entries(&context_entries, &edits);
    restored.messages = projected.messages;
    restored.compactions = projected.compactions;
    restored.warnings.extend(projected.warnings);
    restored.corrupt_context_entries = projected.corrupt_context_entries;
    restored
}

struct ProjectedContext {
    messages: Vec<llm::Message>,
    compactions: Vec<CompactionSummary>,
    warnings: Vec<String>,
    corrupt_context_entries: usize,
}

fn collect_context_edits<'a>(path: &[&'a Entry]) -> HashMap<&'a str, Option<&'a Value>> {
    let mut edits: HashMap<&'a str, Option<&'a Value>> = HashMap::new();
    for entry in path {
        if entry.kind == sessionlog::TYPE_CONTEXT_EDIT && !entry.target_id.is_empty() {
            let replacement = entry
                .replacement
                .as_ref()
                .and_then(|value| value.get("content"));
            edits.insert(entry.target_id.as_str(), replacement);
        }
    }
    edits
}

/// Single authoritative context projection shared by `restore_from_tree` and compaction tail
/// verification (`retained_tail_id`, R41A-P1-07) so fresh compaction appends and session
/// restoration NEVER disagree on `TYPE_CONTEXT_EDIT` replacements/omissions,
/// `TYPE_CUSTOM_MESSAGE`, `TYPE_BRANCH_SUMMARY`, system messages, or corrupt entries.
fn project_context_entries(
    entries: &[&Entry],
    edits: &HashMap<&str, Option<&Value>>,
) -> ProjectedContext {
    let mut projected = ProjectedContext {
        messages: Vec::new(),
        compactions: Vec::new(),
        warnings: Vec::new(),
        corrupt_context_entries: 0,
    };
    for entry in entries {
        let edit = edits.get(entry.id.as_str()).copied();
        if edit == Some(None) {
            continue;
        }
        match entry.kind.as_str() {
            sessionlog::TYPE_MESSAGE => {
                let Some(mut value) = entry.message.clone() else {
                    projected.corrupt_context_entries += 1;
                    projected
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
                    Ok(message) => projected.messages.push(message),
                    Err(error) => {
                        projected.corrupt_context_entries += 1;
                        projected.warnings.push(format!(
                            "entry {} could not be read back and was skipped: {error}",
                            entry.id
                        ));
                    }
                }
            }
            sessionlog::TYPE_COMPACTION => {
                let summary = compaction_summary_from_entry(entry);
                projected
                    .messages
                    .push(compaction_context_message(&summary));
                projected.compactions.push(summary);
            }
            // pi hands both of these to the model as user turns
            // (`convertToLlm`), so a session shared between clients must
            // read the same to the model here.
            sessionlog::TYPE_CUSTOM_MESSAGE => {
                let Some(value) = edit.flatten().cloned().or_else(|| entry.content.clone()) else {
                    projected.corrupt_context_entries += 1;
                    projected.warnings.push(format!(
                        "entry {} has no custom content and was skipped",
                        entry.id
                    ));
                    continue;
                };
                match serde_json::from_value::<llm::UserContent>(value) {
                    Ok(content) => projected
                        .messages
                        .push(llm::Message::User(llm::UserMessage {
                            content,
                            timestamp: timestamp_millis(&entry.timestamp),
                            ..llm::UserMessage::text("", 0)
                        })),
                    Err(error) => {
                        projected.corrupt_context_entries += 1;
                        projected.warnings.push(format!(
                            "entry {} carries custom content that could not be read and was skipped: {error}",
                            entry.id
                        ));
                    }
                }
            }
            sessionlog::TYPE_BRANCH_SUMMARY if !entry.summary.is_empty() => {
                projected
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
    projected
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
    startup_repaired_or_skipped: bool,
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
            startup_repaired_or_skipped: false,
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
        startup_repaired_or_skipped: false,
    }
}

fn opened_existing(writer: Writer, report: LoadReport) -> OpenedSession {
    let restored = restore_from_tree(&writer.snapshot(), writer.leaf());
    let startup_repaired_or_skipped = report.repaired_tail
        || report.skipped_lines > 0
        || report.reparented_entries > 0
        || restored.corrupt_context_entries > 0;
    let mut notices = report_notices(&report);
    notices.extend(restored.warnings.iter().cloned());
    OpenedSession {
        writer: Some(writer),
        restored,
        notices,
        resumed: true,
        startup_repaired_or_skipped,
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

/// R21-P0-11: Asynchronous ordered notice-callback dispatcher so `NoticeSink::push` NEVER
/// R21-P0-11 + R22-P0-07 + R22-P2-04: Dedicated background dispatcher for `on_notice`
/// callbacks. Guarantees:
/// 1. `SessionNoticeSender::push` NEVER invokes caller callbacks synchronously on a thread
///    holding runtime locks.
/// 2. Enqueue happens inside the SAME `NoticeSink.notices` critical section as buffer insertion,
///    preserving identical ordering across concurrent producers (`R22-P2-04`).
/// 3. `Drop` ONLY closes the `mpsc::Sender` (allowing the detached worker thread to drain and
///    exit naturally) and NEVER synchronously calls `handle.join()`, eliminating cyclic join
///    deadlocks when an owner drops while holding an arbitrary mutex `L` (`R22-P0-07` Cycle C)!
struct NoticeCallbackDispatcher {
    tx: Mutex<Option<std::sync::mpsc::Sender<SessionNotice>>>,
    spawn_error: Option<String>,
}

impl NoticeCallbackDispatcher {
    fn new(callback: SessionNoticeCallback) -> Arc<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<SessionNotice>();
        match std::thread::Builder::new()
            .name("goshcoder-notice-dispatch".to_owned())
            .spawn(move || {
                while let Ok(notice) = rx.recv() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        callback(notice);
                    }));
                }
            }) {
            Ok(_handle) => Arc::new(Self {
                tx: Mutex::new(Some(tx)),
                spawn_error: None,
            }),
            Err(err) => Arc::new(Self {
                tx: Mutex::new(None),
                spawn_error: Some(format!(
                    "notice callback dispatcher thread failed to start: {err}"
                )),
            }),
        }
    }

    fn enqueue_ordered(&self, notice: SessionNotice) -> std::result::Result<(), String> {
        let mut guard = lock(&self.tx);
        let Some(ref tx) = *guard else {
            return Err(self
                .spawn_error
                .clone()
                .unwrap_or_else(|| "notice callback dispatcher channel closed".to_owned()));
        };
        if tx.send(notice).is_err() {
            *guard = None;
            return Err("notice callback dispatcher worker terminated unexpectedly".to_owned());
        }
        Ok(())
    }
}

impl Drop for NoticeCallbackDispatcher {
    fn drop(&mut self) {
        // Signal EOF to the detached background worker without blocking on `join()`,
        // preventing any `L -> Drop -> join -> callback -> L` cycle!
        let _ = lock(&self.tx).take();
    }
}

#[derive(Clone)]
struct NoticeSink {
    notices: Arc<Mutex<Vec<SessionNotice>>>,
    dispatcher: Option<Arc<NoticeCallbackDispatcher>>,
}

impl NoticeSink {
    fn new(callback: Option<SessionNoticeCallback>) -> Self {
        let dispatcher = callback.map(NoticeCallbackDispatcher::new);
        let mut initial = Vec::new();
        if let Some(ref disp) = dispatcher
            && let Some(ref err) = disp.spawn_error
        {
            initial.push(SessionNotice {
                kind: "session".to_owned(),
                text: err.clone(),
            });
        }
        Self {
            notices: Arc::new(Mutex::new(initial)),
            dispatcher,
        }
    }

    fn push(&self, kind: impl Into<String>, text: impl Into<String>) {
        let notice = SessionNotice {
            kind: kind.into(),
            text: text.into(),
        };
        // R22-P2-04: Perform both buffer insertion and non-blocking channel enqueue under
        // ONE critical section so concurrent producers preserve identical ordering!
        let mut notices = lock(&self.notices);
        if notices.len() >= 64 {
            notices.remove(0);
        }
        notices.push(notice.clone());
        if let Some(dispatcher) = &self.dispatcher
            && let Err(err) = dispatcher.enqueue_ordered(notice)
        {
            if notices.len() >= 64 {
                notices.remove(0);
            }
            notices.push(SessionNotice {
                kind: "session".to_owned(),
                text: err,
            });
        }
    }

    fn drain(&self) -> Vec<SessionNotice> {
        std::mem::take(&mut *lock(&self.notices))
    }
}

#[derive(Clone, Debug, Default)]
struct RecorderMeta {
    has_writer: bool,
    recording: bool,
    read_only: bool,
    handle: Option<SessionHandle>,
    name: Option<String>,
    title: Option<String>,
    revision: u64,
}

impl RecorderMeta {
    fn from_writer(writer: Option<&Writer>) -> Self {
        let Some(writer) = writer else {
            return Self::default();
        };
        let handle = SessionHandle {
            id: writer.id().to_owned(),
            path: writer.path().to_path_buf(),
            read_only: writer.read_only(),
        };
        let tree = writer.tree();
        let name = {
            let n = tree.name();
            (!n.is_empty()).then(|| n.to_owned())
        };
        let title = Some(tree_title(tree).unwrap_or_else(|| handle.id.clone()));
        Self {
            has_writer: true,
            recording: writer.recording(),
            read_only: writer.read_only(),
            handle: Some(handle),
            name,
            title,
            revision: 0,
        }
    }
}

#[derive(Clone)]
struct Recorder {
    state: Arc<Mutex<RecorderState>>,
    meta: Arc<Mutex<RecorderMeta>>,
    notices: NoticeSink,
}

struct RecorderState {
    writer: Option<Writer>,
    reported: bool,
    /// R26-P1-06: Monotonic writer metadata revision ensuring a delayed append/sync
    /// from Session A can NEVER overwrite metadata published by a newer Session B!
    revision: u64,
}

impl Recorder {
    fn new(writer: Option<Writer>, notices: NoticeSink) -> Self {
        let initial_meta = RecorderMeta::from_writer(writer.as_ref());
        Self {
            state: Arc::new(Mutex::new(RecorderState {
                writer,
                reported: false,
                revision: 0,
            })),
            meta: Arc::new(Mutex::new(initial_meta)),
            notices,
        }
    }

    /// R26-P1-06: Publishes metadata ONLY when `rev > meta.revision`, rejecting any
    /// out-of-order stale snapshot from a superseded session!
    fn publish_meta(&self, rev: u64, mut next: RecorderMeta) {
        let mut meta = lock(&self.meta);
        if rev > meta.revision {
            next.revision = rev;
            *meta = next;
        }
    }

    fn has_writer(&self) -> bool {
        lock(&self.meta).has_writer
    }

    fn handle(&self) -> Option<SessionHandle> {
        lock(&self.meta).handle.clone()
    }

    fn name(&self) -> Option<String> {
        lock(&self.meta).name.clone()
    }

    fn title(&self) -> Option<String> {
        lock(&self.meta).title.clone()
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

    /// R22-P0-07 Cycle B & Section 5.2: Clones the tree snapshot under `Recorder.state` and
    /// releases the lock BEFORE invoking `inspect(&tree)` so arbitrary callbacks NEVER execute
    /// while holding `Recorder.state` (eliminating `Recorder.state <-> AutoRuntime.state` and
    /// `with_tree -> tree()` reentrancy cycles unconditionally!).
    fn with_tree<T>(&self, inspect: impl FnOnce(&Tree) -> T) -> Option<T> {
        let snapshot = lock(&self.state).writer.as_ref().map(Writer::snapshot)?;
        Some(inspect(&snapshot))
    }

    fn with_id_and_tree<T>(&self, inspect: impl FnOnce(&str, &Tree) -> T) -> Option<T> {
        lock(&self.state)
            .writer
            .as_ref()
            .map(|writer| inspect(writer.id(), writer.tree()))
    }

    fn leaf(&self) -> Option<String> {
        lock(&self.state)
            .writer
            .as_ref()
            .and_then(|writer| writer.leaf().map(str::to_owned))
    }

    fn read_only(&self) -> bool {
        lock(&self.meta).read_only
    }

    fn recording(&self) -> bool {
        lock(&self.meta).recording
    }

    fn session_id(&self) -> Option<String> {
        lock(&self.state)
            .writer
            .as_ref()
            .map(|writer| writer.id().to_owned())
    }

    fn append(&self, entry: Entry) -> Result<String> {
        self.mutate(|writer| writer.append(entry))
    }

    fn append_for_session(
        &self,
        expected_session_id: &str,
        entry: Entry,
    ) -> Result<Option<String>> {
        let (result, report, rev, next_meta) = {
            let mut state = lock(&self.state);
            let Some(writer) = state.writer.as_mut() else {
                return Err(SessionRuntimeError::NotRecording);
            };
            // R30-P1-04: Require an explicit non-empty originating session ID matching the open
            // writer (empty origin IDs NEVER bypass writer-ID isolation!).
            if expected_session_id.is_empty() || writer.id() != expected_session_id {
                return Ok(None);
            }
            if writer.read_only() {
                return Err(SessionError::ReadOnly.into());
            }
            if !writer.recording() {
                return Err(writer_error(writer));
            }
            let result = writer.append(entry).map(Some);
            let report = result.as_ref().err().is_some_and(recording_failure);
            let next_meta = RecorderMeta::from_writer(Some(writer));
            state.revision = state.revision.saturating_add(1);
            (result, report, state.revision, next_meta)
        };
        self.publish_meta(rev, next_meta);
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

    fn append_compaction(
        &self,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<()> {
        self.mutate(|writer| append_compaction_idempotent(writer, summary, retained))
    }

    /// R29-P1-04: Appends a compaction record ONLY if the active writer's session ID matches
    /// `expected_session_id` (when non-empty), preventing deferred session A events from ever
    /// appending to a newer session B!
    fn append_compaction_for_session(
        &self,
        expected_session_id: &str,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<bool> {
        self.append_compaction_for_session_inner(
            expected_session_id,
            None,
            None,
            false,
            summary,
            retained,
        )
    }

    /// R31-P1-03 + R32-P1-03: Predecessor-checked compaction recording for Stage 7 direct writes
    /// and crash-recovery outbox replay.
    fn append_compaction_for_session_checked(
        &self,
        expected_session_id: &str,
        expected_leaf_id: Option<&str>,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<bool> {
        self.append_compaction_for_session_inner(
            expected_session_id,
            None,
            expected_leaf_id,
            true,
            summary,
            retained,
        )
    }

    fn append_compaction_for_session_path_checked(
        &self,
        expected_session_id: &str,
        expected_session_path: Option<&Path>,
        expected_leaf_id: Option<&str>,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<bool> {
        self.append_compaction_for_session_inner(
            expected_session_id,
            expected_session_path,
            expected_leaf_id,
            true,
            summary,
            retained,
        )
    }

    fn append_compaction_for_session_inner(
        &self,
        expected_session_id: &str,
        expected_session_path: Option<&Path>,
        expected_leaf_id: Option<&str>,
        strict_replay: bool,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) -> Result<bool> {
        let (result, report, rev, next_meta) = {
            let mut state = lock(&self.state);
            let Some(writer) = state.writer.as_mut() else {
                return Err(SessionRuntimeError::NotRecording);
            };
            // R30-P1-04 + R36-P1-11: Require an explicit non-empty originating session ID AND
            // canonical file path match (when target path is supplied) matching the open writer!
            if expected_session_id.is_empty() || writer.id() != expected_session_id {
                return Ok(false);
            }
            if let Some(target_p) = expected_session_path {
                let c_writer = std::fs::canonicalize(writer.path())
                    .unwrap_or_else(|_| writer.path().to_path_buf());
                let c_target =
                    std::fs::canonicalize(target_p).unwrap_or_else(|_| target_p.to_path_buf());
                if c_writer != c_target {
                    return Ok(false);
                }
            }
            if writer.read_only() {
                return Err(SessionError::ReadOnly.into());
            }
            if !writer.recording() {
                return Err(writer_error(writer));
            }
            let result = append_compaction_idempotent_checked(
                writer,
                expected_leaf_id,
                strict_replay,
                summary,
                retained,
            )
            .map(|()| true);
            let report = result.as_ref().err().is_some_and(recording_failure);
            let next_meta = RecorderMeta::from_writer(Some(writer));
            state.revision = state.revision.saturating_add(1);
            (result, report, state.revision, next_meta)
        };
        self.publish_meta(rev, next_meta);
        match result {
            Ok(recorded) => Ok(recorded),
            Err(error) => {
                if report {
                    self.report(error.to_string());
                }
                Err(error.into())
            }
        }
    }

    fn append_compaction_for_session_best_effort(
        &self,
        expected_session_id: &str,
        summary: CompactionSummary,
        retained: &[llm::Message],
    ) {
        let _ = self.append_compaction_for_session(expected_session_id, summary, retained);
    }

    fn mutate<T>(&self, operation: impl FnOnce(&mut Writer) -> sessionlog::Result<T>) -> Result<T> {
        let (result, report, rev, next_meta) = {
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
            let next_meta = RecorderMeta::from_writer(Some(writer));
            state.revision = state.revision.saturating_add(1);
            (result, report, state.revision, next_meta)
        };
        self.publish_meta(rev, next_meta);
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

    fn append_for_session_best_effort(&self, expected_session_id: &str, entry: Entry) {
        let _ = self.append_for_session(expected_session_id, entry);
    }

    fn sync(&self) -> Result<()> {
        let (result, report, rev, next_meta) = {
            let mut state = lock(&self.state);
            let Some(writer) = state.writer.as_mut() else {
                return Ok(());
            };
            let result = writer.sync();
            let report = result.as_ref().err().is_some_and(recording_failure);
            let next_meta = RecorderMeta::from_writer(Some(writer));
            state.revision = state.revision.saturating_add(1);
            (result, report, state.revision, next_meta)
        };
        self.publish_meta(rev, next_meta);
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
        let (prev, rev, next_meta) = {
            let mut state = lock(&self.state);
            state.reported = false;
            let next_meta = RecorderMeta::from_writer(Some(&writer));
            state.revision = state.revision.saturating_add(1);
            (state.writer.replace(writer), state.revision, next_meta)
        };
        self.publish_meta(rev, next_meta);
        prev
    }

    fn close(&self) -> Result<()> {
        let (writer, rev) = {
            let mut state = lock(&self.state);
            let w = state.writer.take();
            state.revision = state.revision.saturating_add(1);
            (w, state.revision)
        };
        self.publish_meta(rev, RecorderMeta::from_writer(None));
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

fn append_compaction_idempotent(
    writer: &mut Writer,
    summary: CompactionSummary,
    retained: &[llm::Message],
) -> sessionlog::Result<()> {
    append_compaction_idempotent_checked(writer, None, false, summary, retained)
}

/// R31-P1-03 + R32-P1-03: Idempotently records a compaction entry, enforcing predecessor leaf
/// consistency when `expected_leaf_id` is supplied AND (for strict replay / Stage 7 recording,
/// including legacy `expected_leaf_id: None` outbox entries!) refusing to duplicate retained
/// entries or hide uncompacted messages when the active session tail no longer matches `retained`!
fn append_compaction_idempotent_checked(
    writer: &mut Writer,
    expected_leaf_id: Option<&str>,
    strict_replay: bool,
    summary: CompactionSummary,
    retained: &[llm::Message],
) -> sessionlog::Result<()> {
    let normalized_expected_leaf = expected_leaf_id.map(str::trim).filter(|s| !s.is_empty());
    // R29-P1-04 + R38-P1-05: Avoid duplicating an already-recorded compaction entry during crash
    // recovery while ALSO binding the expected source leaf! When `expected_leaf_id` is supplied,
    // an earlier compaction at a different source leaf MUST NOT be mistaken for this replay!
    let path_entries = writer.tree().path(writer.tree().leaf());
    let already_recorded = path_entries
        .iter()
        .rev()
        .enumerate()
        .any(|(rev_idx, entry)| {
            if entry.kind != sessionlog::TYPE_COMPACTION {
                return false;
            }
            let existing = compaction_summary_from_entry(entry);
            // R40-P1-03: Require EXACT cost identity (canonicalizing `-0.0` to `+0.0`) so distinct
            // costs such as `0.50` vs `0.5000000005` NEVER compare equal!
            let cost_matches = canonical_cost_bits(existing.cost_before)
                == canonical_cost_bits(summary.cost_before);
            if existing.timestamp != summary.timestamp
                || existing.summary != summary.summary
                || existing.tokens_before != summary.tokens_before
                || !cost_matches
                || existing.retained_messages != retained.len()
            {
                return false;
            }
            // R39-P1-06 + R40-P1-03 + R41: Verify compaction identity directly through the single
            // authoritative `restore_from_tree(writer.tree(), Some(entry.id))` projection so ALL
            // entry kinds that restoration turns into messages (`TYPE_MESSAGE`, `TYPE_CUSTOM_MESSAGE`,
            // `TYPE_BRANCH_SUMMARY`, `TYPE_CONTEXT_EDIT`, nested `TYPE_COMPACTION`, and corrupt
            // context entries) are checked identically to real session restoration — INCLUDING when
            // `retained.is_empty()`!
            let entry_pos = path_entries.len().saturating_sub(1).saturating_sub(rev_idx);
            let first_kept_valid = if entry.first_kept_entry_id.is_empty() {
                retained.is_empty()
            } else {
                path_entries[..entry_pos]
                    .iter()
                    .any(|e| e.id == entry.first_kept_entry_id)
            };
            if !first_kept_valid {
                return false;
            }
            let projected = restore_from_tree(writer.tree(), Some(entry.id.as_str()));
            let payload_ok = projected.corrupt_context_entries == 0
                && projected.messages.len() == 1 + retained.len()
                && serde_json::to_value(&projected.messages[0]).ok()
                    == serde_json::to_value(compaction_context_message(&summary)).ok()
                && projected.messages[1..]
                    .iter()
                    .zip(retained.iter())
                    .all(|(actual, expected)| {
                        serde_json::to_value(actual).ok() == serde_json::to_value(expected).ok()
                    });
            if !payload_ok {
                return false;
            }
            let Some(exp_leaf) = normalized_expected_leaf else {
                return true;
            };
            if let Some(recorded_leaf) = compaction_source_leaf_from_entry(entry) {
                return recorded_leaf == exp_leaf;
            }
            // Fallback for pre-R38 compaction entries lacking explicit `sourceLeafId`: require direct
            // tree-lineage attachment to `exp_leaf` (either `entry.parent_id == exp_leaf` or the
            // first retained entry pointed to by `first_kept_entry_id` has `parent_id == exp_leaf`)!
            if entry.parent_id.as_deref() == Some(exp_leaf) {
                return true;
            }
            if !entry.first_kept_entry_id.is_empty()
                && path_entries
                    .iter()
                    .find(|e| e.id == entry.first_kept_entry_id)
                    .is_some_and(|first| first.parent_id.as_deref() == Some(exp_leaf))
            {
                return true;
            }
            false
        });
    if already_recorded {
        return writer.sync();
    }
    // R35-P1-11: Crash-idempotent partial-replay resume! If an earlier replay was interrupted
    // after appending an exact prefix `retained[0..k]` (`1 <= k <= retained.len()`) directly onto
    // `exp_leaf` and BEFORE appending `TYPE_COMPACTION`, detect that exact prefix and resume with
    // ONLY the missing suffix `retained[k..]` + `TYPE_COMPACTION` atomically! Any divergent or
    // unrelated entry after `exp_leaf` STILL fails closed with `Degraded`!
    let mut partial_replay_resume: Option<(String, usize)> = None;
    if let Some(exp_leaf) = normalized_expected_leaf {
        let actual_leaf = writer.tree().leaf().unwrap_or("");
        if actual_leaf != exp_leaf {
            let path = writer.tree().path(writer.tree().leaf());
            let edits = collect_context_edits(&path);
            let resumed = path.iter().position(|e| e.id == exp_leaf).and_then(|pos| {
                let after = &path[pos + 1..];
                if after.is_empty() || after.len() > retained.len() {
                    return None;
                }
                for (entry, expected_msg) in after.iter().zip(retained.iter()) {
                    if !matches!(
                        entry.kind.as_str(),
                        sessionlog::TYPE_MESSAGE
                            | sessionlog::TYPE_CUSTOM_MESSAGE
                            | sessionlog::TYPE_BRANCH_SUMMARY
                    ) || edits.contains_key(entry.id.as_str())
                    {
                        return None;
                    }
                    let single = project_context_entries(&[entry], &edits);
                    if single.corrupt_context_entries != 0
                        || !single.compactions.is_empty()
                        || single.messages.len() != 1
                    {
                        return None;
                    }
                    let actual_val = serde_json::to_value(&single.messages[0]).ok()?;
                    let expected_val = serde_json::to_value(expected_msg).ok()?;
                    if actual_val != expected_val {
                        return None;
                    }
                }
                Some((after[0].id.clone(), after.len()))
            });
            if let Some(matched) = resumed {
                partial_replay_resume = Some(matched);
            } else {
                return Err(SessionError::Degraded(format!(
                    "compaction replay predecessor mismatch: expected leaf `{exp_leaf}`, found `{actual_leaf}`; refusing to append compaction that would hide subsequent messages"
                )));
            }
        }
    }
    let details = compaction_details_value_with_leaf(&summary, normalized_expected_leaf)?;
    if let Some((first_kept_entry_id, already_written)) = partial_replay_resume {
        let mut batch: Vec<Entry> = match effective_compaction_crossing_tail_plan(
            writer.tree(),
            retained,
            CrossingTailMode::BoundPartialResume {
                first_kept_entry_id: &first_kept_entry_id,
                already_written,
            },
        ) {
            Some(CrossingTailPlan::ResumePartialPrefix {
                first_kept_entry_id: plan_first_id,
                remaining,
                ..
            }) if plan_first_id == first_kept_entry_id => remaining,
            _ => {
                let mut entries = Vec::with_capacity(retained.len() - already_written + 1);
                for message in &retained[already_written..] {
                    entries.push(Entry::message(message)?);
                }
                entries
            }
        };
        batch.push(Entry {
            kind: sessionlog::TYPE_COMPACTION.to_owned(),
            summary: summary.summary,
            first_kept_entry_id,
            tokens_before: summary.tokens_before,
            details: Some(details),
            ..Entry::default()
        });
        writer.append_batch(batch)?;
        return Ok(());
    }
    // The marker refers to an entry that already exists. The retained
    // messages are normally the newest entries on the path, recorded
    // as they completed, so the marker points back at them rather
    // than writing the same messages a second time. Only a tail that
    // does not match the log (a caller-edited cut) is written out.
    // R48A-2-09: For legacy unbound strict replay (`strict_replay && expected_leaf_id.is_none()`),
    // when an earlier interrupted crossing rematerialization wrote an exact native-kind prefix
    // (e.g. `X(custom) -> C(keep X) -> Y(msg) -> X'(custom)` retaining `[X, Y]`), prefer the
    // verified `ResumePartialPrefix` over a post-marker `retained_tail_id` whose native entry
    // kinds disagree with the crossing source entries!
    if strict_replay
        && normalized_expected_leaf.is_none()
        && let Some(CrossingTailPlan::ResumePartialPrefix {
            first_kept_entry_id,
            mut remaining,
            kind_disambiguated,
        }) = effective_compaction_crossing_tail_plan(
            writer.tree(),
            retained,
            CrossingTailMode::UnboundStrictReplay,
        )
        && kind_disambiguated
    {
        remaining.push(Entry {
            kind: sessionlog::TYPE_COMPACTION.to_owned(),
            summary: summary.summary,
            first_kept_entry_id,
            tokens_before: summary.tokens_before,
            details: Some(details),
            ..Entry::default()
        });
        writer.append_batch(remaining)?;
        return Ok(());
    }
    match retained_tail_id(writer.tree(), retained) {
        Some(first_kept_entry_id) => {
            writer.append(Entry {
                kind: sessionlog::TYPE_COMPACTION.to_owned(),
                summary: summary.summary,
                first_kept_entry_id,
                tokens_before: summary.tokens_before,
                details: Some(details),
                ..Entry::default()
            })?;
            writer.sync()
        }
        None => {
            // R32-P1-03 + R33-P1-01 + R34-P1-07 + R43A-2-06 + R47A-2-04: Preserve native entry
            // kinds (`custom_message`, `branch_summary`, `message` + timestamps/details) across
            // ALL crossing-marker compactions (ordinary compaction, bound exact-leaf replay, and
            // legacy unbound strict replay)! Only legacy unbound strict replay (`strict_replay &&
            // normalized_expected_leaf.is_none()`) is allowed to infer an unbound partial prefix
            // or fail closed on history mismatch.
            let mut rematerialized_entries: Option<Vec<Entry>> = None;
            let crossing_mode = if strict_replay && normalized_expected_leaf.is_none() {
                CrossingTailMode::UnboundStrictReplay
            } else {
                CrossingTailMode::CompleteSuffixOnly
            };
            match effective_compaction_crossing_tail_plan(writer.tree(), retained, crossing_mode) {
                Some(CrossingTailPlan::Rematerialize(remat)) => {
                    rematerialized_entries = Some(remat);
                }
                Some(CrossingTailPlan::ResumePartialPrefix {
                    first_kept_entry_id,
                    mut remaining,
                    ..
                }) if strict_replay && normalized_expected_leaf.is_none() => {
                    // R45A-2-06: Crash-safe resume of an interrupted legacy marker-crossing
                    // rematerialization! Append ONLY the missing suffix + `TYPE_COMPACTION`
                    // anchored to the already-written first rematerialized entry!
                    remaining.push(Entry {
                        kind: sessionlog::TYPE_COMPACTION.to_owned(),
                        summary: summary.summary,
                        first_kept_entry_id,
                        tokens_before: summary.tokens_before,
                        details: Some(details),
                        ..Entry::default()
                    });
                    writer.append_batch(remaining)?;
                    return Ok(());
                }
                _ if strict_replay && normalized_expected_leaf.is_none() => {
                    let path = writer.tree().path(writer.tree().leaf());
                    let has_history = path.iter().any(|e| {
                        e.kind == sessionlog::TYPE_MESSAGE
                            || e.kind == sessionlog::TYPE_COMPACTION
                            || e.kind == sessionlog::TYPE_TRANSCRIPT_RESET
                            || e.kind == sessionlog::TYPE_CONTEXT_EDIT
                            || e.kind == sessionlog::TYPE_CUSTOM_MESSAGE
                            || e.kind == sessionlog::TYPE_BRANCH_SUMMARY
                    });
                    if has_history {
                        return Err(SessionError::Degraded(
                            "legacy compaction replay retained messages no longer match the active session effective context tail; refusing to resurrect reset entries, duplicate retained entries, or hide later messages".to_owned(),
                        ));
                    }
                }
                _ => {}
            }
            // R35-P1-11: Write all retained messages + `TYPE_COMPACTION` marker in ONE atomic
            // buffered batch + sync so a partial crash can neither strand unlinked messages nor
            // wedge subsequent recovery!
            let mut batch: Vec<Entry> = if let Some(remat) = rematerialized_entries {
                remat
            } else {
                let mut entries = Vec::with_capacity(retained.len() + 1);
                for message in retained {
                    entries.push(Entry::message(message)?);
                }
                entries
            };
            if retained.is_empty() {
                batch.push(Entry {
                    kind: sessionlog::TYPE_COMPACTION.to_owned(),
                    summary: summary.summary,
                    first_kept_entry_id: String::new(),
                    tokens_before: summary.tokens_before,
                    details: Some(details),
                    ..Entry::default()
                });
                writer.append_batch(batch)?;
            } else {
                writer.append_batch_with_first_kept(
                    batch,
                    Entry {
                        kind: sessionlog::TYPE_COMPACTION.to_owned(),
                        summary: summary.summary,
                        first_kept_entry_id: String::new(),
                        tokens_before: summary.tokens_before,
                        details: Some(details),
                        ..Entry::default()
                    },
                )?;
            }
            Ok(())
        }
    }
}

fn bridge_agent_event(recorder: &Recorder, event: &agent::Event) {
    let origin_sid = event.session_id.as_str();
    match event.kind {
        agent::EventKind::MessageEnd => {
            if let Some(message) = event.message.as_ref() {
                match Entry::message(message) {
                    Ok(entry) => recorder.append_for_session_best_effort(origin_sid, entry),
                    Err(error) => recorder.report(format!(
                        "could not encode a completed {} message for the session log: {error}",
                        message.role()
                    )),
                }
            }
        }
        agent::EventKind::ModelChange => recorder.append_for_session_best_effort(
            origin_sid,
            Entry {
                kind: sessionlog::TYPE_MODEL_CHANGE.to_owned(),
                provider: event.provider.clone(),
                model_id: event.model_id.clone(),
                ..Entry::default()
            },
        ),
        agent::EventKind::ThinkingLevelChange => recorder.append_for_session_best_effort(
            origin_sid,
            Entry {
                kind: sessionlog::TYPE_THINKING_LEVEL_CHANGE.to_owned(),
                thinking_level: event.thinking_level.clone(),
                ..Entry::default()
            },
        ),
        agent::EventKind::ContextCompacted => {
            if event.recorded_in_session_log {
                return;
            }
            if let Some(info) = event.compaction.as_ref() {
                recorder.append_compaction_for_session_best_effort(
                    origin_sid,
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
                record_context_omission(recorder, origin_sid, message);
            }
        }
        agent::EventKind::TranscriptReset => recorder.append_for_session_best_effort(
            origin_sid,
            Entry {
                kind: sessionlog::TYPE_TRANSCRIPT_RESET.to_owned(),
                reason: if event.reason.is_empty() {
                    "reset".to_owned()
                } else {
                    event.reason.clone()
                },
                ..Entry::default()
            },
        ),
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
fn record_context_omission(recorder: &Recorder, origin_sid: &str, message: &llm::Message) {
    if origin_sid.is_empty() || recorder.session_id().as_deref() != Some(origin_sid) {
        return;
    }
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
        recorder.append_for_session_best_effort(
            origin_sid,
            Entry {
                kind: sessionlog::TYPE_CONTEXT_EDIT.to_owned(),
                target_id,
                replacement: Some(Value::Null),
                ..Entry::default()
            },
        );
    }
}

/// The id of the entry holding `retained[0]` when appending a new `TYPE_COMPACTION`
/// pointing `first_kept_entry_id` at that entry will restore the EXACT effective transcript
/// `[compaction_summary] ++ retained` under `restore_from_tree` (strictly honoring
/// `TYPE_TRANSCRIPT_RESET`, `TYPE_COMPACTION`, `TYPE_CONTEXT_EDIT` omissions AND content
/// replacements, `TYPE_CUSTOM_MESSAGE`, `TYPE_BRANCH_SUMMARY`, and corrupt entries;
/// R33-P1-01 + R41A-P1-07).
fn retained_tail_id(tree: &Tree, retained: &[llm::Message]) -> Option<String> {
    if retained.is_empty() {
        return None;
    }
    let expected_values: Vec<Value> = retained
        .iter()
        .map(|msg| serde_json::to_value(msg).ok())
        .collect::<Option<Vec<_>>>()?;
    let path = tree.path(tree.leaf());
    let edits = collect_context_edits(&path);
    // Never point `first_kept_entry_id` at or before a reset or earlier compaction boundary.
    let min_start = path
        .iter()
        .rposition(|e| {
            e.kind == sessionlog::TYPE_TRANSCRIPT_RESET || e.kind == sessionlog::TYPE_COMPACTION
        })
        .map(|i| i + 1)
        .unwrap_or(0);
    // R42A-2-07: Find the latest context-projectable entry (`TYPE_MESSAGE`,
    // `TYPE_CUSTOM_MESSAGE`, or `TYPE_BRANCH_SUMMARY`) at or after `min_start` whose single-entry
    // projection matches `retained[0]` AND whose complete suffix projection `path[idx..]`
    // (identical to what `restore_from_tree` will project after appending `TYPE_COMPACTION` with
    // `first_kept_entry_id = path[idx].id`) produces ZERO corrupt entries, ZERO compactions, and
    // the exact `retained` message sequence!
    for idx in (min_start..path.len()).rev() {
        let candidate = path[idx];
        if !matches!(
            candidate.kind.as_str(),
            sessionlog::TYPE_MESSAGE
                | sessionlog::TYPE_CUSTOM_MESSAGE
                | sessionlog::TYPE_BRANCH_SUMMARY
        ) {
            continue;
        }
        let first_proj = project_context_entries(&path[idx..=idx], &edits);
        if first_proj.corrupt_context_entries != 0 || first_proj.messages.len() != 1 {
            continue;
        }
        if serde_json::to_value(&first_proj.messages[0]).ok().as_ref() != Some(&expected_values[0])
        {
            continue;
        }
        let suffix_proj = project_context_entries(&path[idx..], &edits);
        if suffix_proj.corrupt_context_entries != 0
            || !suffix_proj.compactions.is_empty()
            || suffix_proj.messages.len() != expected_values.len()
        {
            continue;
        }
        let all_match = suffix_proj
            .messages
            .iter()
            .zip(expected_values.iter())
            .all(|(actual, expected)| serde_json::to_value(actual).ok().as_ref() == Some(expected));
        if all_match {
            return Some(candidate.id.clone());
        }
    }
    None
}

/// R43A-2-06: Verifies whether a legacy compaction's `retained` messages match the exact trailing
/// suffix of the session's canonical effective context (`tree.context_entries`) when that suffix
/// begins BEFORE an earlier `TYPE_COMPACTION` marker (so `retained_tail_id` cannot reference a
/// single post-marker `first_kept_entry_id` without pulling the older compaction marker along).
///
/// Returns `Some(entries)` containing clean rematerialized entries (with any active
/// `TYPE_CONTEXT_EDIT` replacement materialized and `id`/`parent_id` cleared for fresh atomic
/// batch append) ONLY when:
/// 1. `!retained.is_empty()`,
/// 2. The active branch's effective context begins with a `TYPE_COMPACTION` marker (no later
///    `TYPE_TRANSCRIPT_RESET`),
/// 3. The complete canonical effective context after that marker has ZERO corrupt context entries
///    and ZERO nested compactions,
/// 4. The trailing `retained.len()` projected messages equal `retained` JSON-identically, AND
/// 5. The earliest matched source entry physically precedes the active `TYPE_COMPACTION` marker.
enum CrossingTailPlan {
    Rematerialize(Vec<Entry>),
    ResumePartialPrefix {
        first_kept_entry_id: String,
        remaining: Vec<Entry>,
        /// R48A-2-09: True when the post-marker partial prefix preserves native entry metadata
        /// (`kind`, `custom_type`, `display`, `details`) matching the crossing source prefix
        /// `orig[..k]` while the trailing `n` entries on disk have mismatched native metadata
        /// relative to `orig[..n]`.
        kind_disambiguated: bool,
    },
}

fn entry_native_metadata_key(entry: &Entry) -> (&str, &str, Option<bool>, Option<&Value>) {
    (
        entry.kind.as_str(),
        entry.custom_type.as_str(),
        entry.display,
        entry.details.as_ref(),
    )
}

/// R49A2-F10: Expected native metadata key after `rematerialize_matched_entries` rematerializes
/// `orig`: nested `TYPE_COMPACTION` entries become plain `TYPE_MESSAGE` summary entries, while
/// `custom_message`, `branch_summary`, and `message` preserve their exact native metadata.
fn rematerialized_entry_native_metadata_key(
    orig: &Entry,
) -> (&str, &str, Option<bool>, Option<&Value>) {
    if orig.kind == sessionlog::TYPE_COMPACTION {
        (sessionlog::TYPE_MESSAGE, "", None, None)
    } else {
        entry_native_metadata_key(orig)
    }
}

fn rematerialize_matched_entries(
    matched: &[(&Entry, llm::Message)],
    edits: &HashMap<&str, Option<&Value>>,
) -> Option<Vec<Entry>> {
    let mut remat = Vec::with_capacity(matched.len());
    for (orig, projected_msg) in matched {
        let mut cloned = (*orig).clone();
        cloned.id.clear();
        cloned.parent_id = None;
        // R45A-2-05: Legacy custom/branch-summary entries with omitted/empty timestamps project to
        // `timestamp == 0`. Stamp canonical epoch `"1970-01-01T00:00:00Z"` so `timestamp_millis`
        // still yields `0` AND `sessionlog::Writer` preserves it instead of stamping `now()`!
        let preserved_ts = if orig.timestamp.trim().is_empty() {
            "1970-01-01T00:00:00Z".to_owned()
        } else {
            orig.timestamp.clone()
        };
        match cloned.kind.as_str() {
            sessionlog::TYPE_MESSAGE => {
                cloned = Entry::message(projected_msg).ok()?;
                cloned.timestamp = preserved_ts;
            }
            sessionlog::TYPE_CUSTOM_MESSAGE => {
                cloned.timestamp = preserved_ts;
                if let Some(Some(replacement)) = edits.get(orig.id.as_str()).copied() {
                    cloned.content = Some(replacement.clone());
                }
            }
            sessionlog::TYPE_BRANCH_SUMMARY => {
                cloned.timestamp = preserved_ts;
            }
            _ => {
                cloned = Entry::message(projected_msg).ok()?;
                cloned.timestamp = preserved_ts;
            }
        }
        remat.push(cloned);
    }
    Some(remat)
}

enum CrossingTailMode<'a> {
    /// R47A-2-04: Bound partial recovery constrained to the exact verified predecessor anchor
    /// (`first_kept_entry_id`) and exact already-written prefix length (`already_written`).
    BoundPartialResume {
        first_kept_entry_id: &'a str,
        already_written: usize,
    },
    /// Legacy unbound strict replay (`expected_leaf_id == None`).
    UnboundStrictReplay,
    /// Complete crossing suffix rematerialization only (ordinary compaction or exact-leaf
    /// bound replay where no partial rematerialized prefix exists yet).
    CompleteSuffixOnly,
}

fn effective_compaction_crossing_tail_plan(
    tree: &Tree,
    retained: &[llm::Message],
    mode: CrossingTailMode<'_>,
) -> Option<CrossingTailPlan> {
    if retained.is_empty() {
        return None;
    }
    let expected_values: Vec<Value> = retained
        .iter()
        .map(|msg| serde_json::to_value(msg).ok())
        .collect::<Option<Vec<_>>>()?;
    let path = tree.path(tree.leaf());
    let edits = collect_context_edits(&path);
    let ctx_entries = tree.context_path(tree.leaf());
    let active_comp = *ctx_entries.first()?;
    if active_comp.kind != sessionlog::TYPE_COMPACTION {
        return None;
    }
    let comp_path_idx = path.iter().rposition(|e| e.id == active_comp.id)?;
    let visible_entries = &ctx_entries[1..];
    // R48A-2-10: Allow earlier nested `TYPE_COMPACTION` markers preceding the retained suffix
    // inside `visible_entries` (e.g. `A -> C1(keep A) -> X -> Y -> C2(keep A)` retaining `[X, Y]`);
    // enforce ZERO `TYPE_COMPACTION` entries strictly within the matched source/partial slices!
    let full_proj = project_context_entries(visible_entries, &edits);
    if full_proj.corrupt_context_entries != 0 || full_proj.messages.len() < expected_values.len() {
        return None;
    }
    // Map every projected visible message back to its exact originating entry in `visible_entries`.
    let mut entry_for_msg: Vec<(&Entry, llm::Message)> =
        Vec::with_capacity(full_proj.messages.len());
    for entry in visible_entries {
        let single = project_context_entries(&[*entry], &edits);
        if single.corrupt_context_entries != 0 {
            return None;
        }
        for msg in single.messages {
            entry_for_msg.push((*entry, msg));
        }
    }
    if entry_for_msg.len() != full_proj.messages.len() {
        return None;
    }
    let projected_values: Vec<Option<Value>> = full_proj
        .messages
        .iter()
        .map(|m| serde_json::to_value(m).ok())
        .collect();

    let n = expected_values.len();
    let total = projected_values.len();
    let try_partial_prefix_k =
        |k: usize, expected_first_id: Option<&str>| -> Option<CrossingTailPlan> {
            if k == 0 || k > n || total < n + k {
                return None;
            }
            let partial_start = total - k;
            let orig_start = partial_start - n;
            if let Some(exp_first) = expected_first_id
                && entry_for_msg[partial_start].0.id != exp_first
            {
                return None;
            }
            // R49A2-F10: Allow nested `TYPE_COMPACTION` entries inside the pre-marker source slice
            // `orig_start..partial_start` (rematerializing each nested marker individually as a
            // synthetic message while preserving neighboring `custom_message` / `branch_summary`
            // entries!); only post-marker partial entries themselves cannot be compaction markers.
            if entry_for_msg[partial_start..total]
                .iter()
                .any(|(e, _)| e.kind == sessionlog::TYPE_COMPACTION)
            {
                return None;
            }
            let partial_ok = projected_values[partial_start..]
                .iter()
                .zip(expected_values[..k].iter())
                .all(|(actual, expected)| actual.as_ref() == Some(expected));
            if !partial_ok {
                return None;
            }
            let orig_ok = projected_values[orig_start..partial_start]
                .iter()
                .zip(expected_values.iter())
                .all(|(actual, expected)| actual.as_ref() == Some(expected));
            if !orig_ok {
                return None;
            }
            let orig_first_idx = path
                .iter()
                .position(|e| e.id == entry_for_msg[orig_start].0.id)?;
            let partial_first_idx = path
                .iter()
                .position(|e| e.id == entry_for_msg[partial_start].0.id)?;
            if orig_first_idx < comp_path_idx && partial_first_idx > comp_path_idx {
                let first_kept_entry_id = entry_for_msg[partial_start].0.id.clone();
                let remaining = rematerialize_matched_entries(
                    &entry_for_msg[orig_start + k..partial_start],
                    &edits,
                )?;
                let partial_kinds_match_orig = entry_for_msg[partial_start..total]
                    .iter()
                    .zip(entry_for_msg[orig_start..orig_start + k].iter())
                    .all(|((p, _), (o, _))| {
                        entry_native_metadata_key(p) == rematerialized_entry_native_metadata_key(o)
                    });
                let tail_n_start = total - n;
                let tail_n_kinds_differ = entry_for_msg[tail_n_start..total]
                    .iter()
                    .zip(entry_for_msg[orig_start..partial_start].iter())
                    .any(|((t, _), (o, _))| {
                        entry_native_metadata_key(t) != rematerialized_entry_native_metadata_key(o)
                    });
                let kind_disambiguated = partial_kinds_match_orig && tail_n_kinds_differ;
                return Some(CrossingTailPlan::ResumePartialPrefix {
                    first_kept_entry_id,
                    remaining,
                    kind_disambiguated,
                });
            }
            None
        };

    match mode {
        CrossingTailMode::BoundPartialResume {
            first_kept_entry_id,
            already_written,
        } => {
            if already_written >= n {
                return Some(CrossingTailPlan::ResumePartialPrefix {
                    first_kept_entry_id: first_kept_entry_id.to_owned(),
                    remaining: Vec::new(),
                    kind_disambiguated: false,
                });
            }
            return try_partial_prefix_k(already_written, Some(first_kept_entry_id));
        }
        CrossingTailMode::UnboundStrictReplay => {
            // Case 1 (R45A-2-06 + R46A-2-04 + R49A2-F09): Evaluate ALL matching prefix lengths
            // `k in (1..n).rev()` before falling back to projected suffix matching. Prefer a
            // unique `kind_disambiguated` match (native metadata agrees with source prefix while
            // trailing suffix disagrees) even if a longer projected prefix failed kind confirmation!
            let mut kind_disambiguated_matches: Vec<CrossingTailPlan> = Vec::new();
            let mut first_plain_match: Option<CrossingTailPlan> = None;
            for k in (1..n).rev() {
                if let Some(plan) = try_partial_prefix_k(k, None) {
                    let is_kind_disamb = matches!(
                        plan,
                        CrossingTailPlan::ResumePartialPrefix {
                            kind_disambiguated: true,
                            ..
                        }
                    );
                    if is_kind_disamb {
                        kind_disambiguated_matches.push(plan);
                    } else if first_plain_match.is_none() {
                        first_plain_match = Some(plan);
                    }
                }
            }
            if kind_disambiguated_matches.len() == 1 {
                return kind_disambiguated_matches.into_iter().next();
            }
            if kind_disambiguated_matches.len() > 1 {
                // Multiple distinct native-kind partial prefixes remain genuinely ambiguous;
                // refuse to guess between conflicting native provenances.
                return None;
            }
            if let Some(plan) = first_plain_match {
                return Some(plan);
            }
        }
        CrossingTailMode::CompleteSuffixOnly => {}
    }

    // Case 2: Normal complete marker-crossing suffix match (R49A2-F10: individual nested
    // `TYPE_COMPACTION` entries inside the matched interval are rematerialized as synthetic
    // summary messages while preserving neighboring `custom_message` / `branch_summary` entries!).
    let tail_start_msg = full_proj.messages.len() - expected_values.len();
    let tail_matches = projected_values[tail_start_msg..]
        .iter()
        .zip(expected_values.iter())
        .all(|(actual, expected)| actual.as_ref() == Some(expected));
    if tail_matches {
        let matched = &entry_for_msg[tail_start_msg..];
        let first_entry_id = &matched.first()?.0.id;
        let first_path_idx = path.iter().position(|e| e.id == *first_entry_id)?;
        if first_path_idx >= comp_path_idx {
            // Strictly after the compaction marker — `retained_tail_id` should have found it directly.
            return None;
        }
        return Some(CrossingTailPlan::Rematerialize(
            rematerialize_matched_entries(matched, &edits)?,
        ));
    }
    None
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
    #[serde(
        rename = "sourceLeafId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    source_leaf_id: Option<String>,
}

fn compaction_details_value_with_leaf(
    summary: &CompactionSummary,
    source_leaf_id: Option<&str>,
) -> sessionlog::Result<Value> {
    Ok(serde_json::to_value(CompactionDetails {
        goshcoder: GoshCoderCompactionDetails {
            cost_before: summary.cost_before,
            retained_messages: summary.retained_messages,
            timestamp: summary.timestamp,
            source_leaf_id: source_leaf_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        },
    })?)
}

fn compaction_source_leaf_from_entry(entry: &Entry) -> Option<String> {
    entry
        .details
        .as_ref()
        .and_then(|details| serde_json::from_value::<CompactionDetails>(details.clone()).ok())
        .and_then(|d| d.goshcoder.source_leaf_id)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// R40-P1-03 + R41: Canonical JSON-roundtripped cost identity (normalizing `-0.0` to `+0.0` AND
/// projecting through the exact `serde_json` f64 serialization/deserialization format used by the
/// session log) so legitimate floats like `0.1 + 0.02` match across persistence round-trips even
/// without `serde_json/float_roundtrip`, while distinct costs (`0.50` vs `0.5000000005`) NEVER match!
pub(crate) fn canonical_cost_bits(cost: f64) -> u64 {
    let norm = if cost == 0.0 { 0.0 } else { cost };
    let roundtripped = serde_json::to_string(&norm)
        .ok()
        .and_then(|s| serde_json::from_str::<f64>(&s).ok())
        .unwrap_or(norm);
    if roundtripped == 0.0 {
        0.0f64.to_bits()
    } else {
        roundtripped.to_bits()
    }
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
        let (notice_tx, notice_rx) = std::sync::mpsc::channel();
        let model_requests = Arc::new(AtomicUsize::new(0));
        let request_count = model_requests.clone();

        let mut first_options = options(&root, &cwd);
        first_options.selection = SessionSelection::Continue;
        first_options.on_notice = Some(Arc::new(move |_| {
            notice_count.fetch_add(1, Ordering::SeqCst);
            let _ = notice_tx.send(());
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
        notice_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("async notice dispatcher delivered initial notice");
        assert_eq!(notices.load(Ordering::SeqCst), 1);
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

    #[test]
    fn r26_p1_05_p1_06_recorder_monotonic_meta_and_switch_clears_queues() {
        let root = temp_root("r26-p1-05-06");
        let cwd = root.join("workspace");
        let mut runtime = SessionRuntime::open(options(&root, &cwd)).expect("open A");
        let path_a = runtime.path().expect("session A path").to_path_buf();
        let id_a = runtime.agent().session_id();

        // (1) R26-P1-06: Delayed lower-revision `publish_meta` from Session A MUST NOT
        //     overwrite metadata published by a newer revision for Session B!
        let meta_a = RecorderMeta {
            has_writer: true,
            recording: true,
            read_only: false,
            handle: Some(SessionHandle {
                id: id_a.clone(),
                path: path_a.clone(),
                read_only: false,
            }),
            name: Some("session-A".to_owned()),
            title: Some("Session A".to_owned()),
            revision: 0,
        };
        let meta_b = RecorderMeta {
            has_writer: true,
            recording: true,
            read_only: true,
            handle: Some(SessionHandle {
                id: "session-B-id".to_owned(),
                path: root.join("session-B.jsonl"),
                read_only: true,
            }),
            name: Some("session-B".to_owned()),
            title: Some("Session B".to_owned()),
            revision: 0,
        };
        let rec = Recorder::new(None, NoticeSink::new(None));
        rec.publish_meta(2, meta_b);
        // Simulate delayed append from Session A (revision 1) arriving AFTER revision 2!
        rec.publish_meta(1, meta_a.clone());
        assert_eq!(
            rec.handle().map(|h| h.id),
            Some("session-B-id".to_owned()),
            "R26-P1-06: stale revision 1 metadata MUST NOT overwrite revision 2 Session B!"
        );
        assert!(
            rec.read_only(),
            "R26-P1-06: Session B read_only flag MUST NOT be clobbered by stale revision 1!"
        );
        // Same-revision replay must also be rejected!
        rec.publish_meta(2, meta_a);
        assert_eq!(
            rec.handle().map(|h| h.id),
            Some("session-B-id".to_owned()),
            "R26-P1-06: equal-revision replay MUST NOT overwrite current metadata!"
        );

        // (2) R26-P1-05: Queued `steering` AND `follow_ups` belonging to Session A MUST be
        //     cleared when switching to Session B (never leaking into Session B)!
        runtime
            .agent()
            .prompt("seed A")
            .expect("materialize session A");
        runtime
            .agent()
            .steer(llm::Message::User(llm::UserMessage::text(
                "session A steering",
                1,
            )));
        runtime
            .agent()
            .follow_up(llm::Message::User(llm::UserMessage::text(
                "session A follow-up",
                2,
            )));
        let (st_before, fu_before) = runtime.agent().snapshot_queues();
        assert_eq!(st_before.len(), 1);
        assert_eq!(fu_before.len(), 1);
        let mut other_runtime = SessionRuntime::open(options(&root, &cwd)).expect("open B");
        other_runtime
            .agent()
            .prompt("seed B")
            .expect("materialize session B");
        let path_b = other_runtime.path().expect("session B path").to_path_buf();
        close(&mut other_runtime);
        runtime
            .switch_to(&path_b.to_string_lossy())
            .expect("switch to session B");
        let (st_after_new, fu_after_new) = runtime.agent().snapshot_queues();
        assert!(
            st_after_new.is_empty() && fu_after_new.is_empty(),
            "R26-P1-05: switch_to(B) MUST clear BOTH steering and follow_ups!"
        );

        runtime
            .agent()
            .steer(llm::Message::User(llm::UserMessage::text(
                "session B steering",
                3,
            )));
        runtime
            .agent()
            .follow_up(llm::Message::User(llm::UserMessage::text(
                "session B follow-up",
                4,
            )));
        runtime
            .switch_to(&path_a.to_string_lossy())
            .expect("switch back to A");
        let (st_after_sw, fu_after_sw) = runtime.agent().snapshot_queues();
        assert!(
            st_after_sw.is_empty() && fu_after_sw.is_empty(),
            "R26-P1-05: switch_to() MUST clear BOTH steering and follow_ups!"
        );
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn r27_p2_03_rotation_preserves_listener_queued_destination_steering() {
        // R27-P2-03: During `rotate_to_fresh_session_with_auth_reserved`, atomic adoption clears
        // source Session A's queues BEFORE firing model/thinking change listeners; steering queued
        // for destination Session B by a model-change listener MUST NOT be erased by a redundant
        // post-event `clear_all_queues()`!
        let root = temp_root("r27-p2-03-listener-steer");
        let cwd = root.join("workspace");
        let m_a = model("prov-a", "model-a");
        let m_b = model("prov-b", "model-b");
        let mut opts = options(&root, &cwd);
        opts.model = m_a.clone();
        opts.available_models = vec![m_a, m_b.clone()];
        let mut runtime = SessionRuntime::open(opts).expect("open A");
        runtime.agent().prompt("seed A").expect("materialize A");
        runtime
            .agent()
            .steer(llm::Message::User(llm::UserMessage::text(
                "source A stale steering",
                1,
            )));
        runtime
            .agent()
            .follow_up(llm::Message::User(llm::UserMessage::text(
                "source A stale follow-up",
                2,
            )));

        let agent_for_listener = runtime.agent().clone();
        let listener_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let listener_fired_cb = Arc::clone(&listener_fired);
        let _sub = runtime.agent().subscribe(move |event| {
            if event.kind == agent::EventKind::ModelChange
                && event.model_id == "model-b"
                && !listener_fired_cb.swap(true, Ordering::SeqCst)
            {
                // Verify source Session A's queues were ALREADY cleared before this listener fired!
                let (st_now, fu_now) = agent_for_listener.snapshot_queues();
                assert!(
                    st_now.is_empty() && fu_now.is_empty(),
                    "R27-P2-03: source queues MUST already be empty when destination ModelChange fires!"
                );
                agent_for_listener.steer(llm::Message::User(llm::UserMessage::text(
                    "destination B listener steering",
                    99,
                )));
            }
        });

        let guard = runtime
            .reserve_lifecycle_transition("busy")
            .expect("reserve lifecycle guard");
        runtime
            .rotate_to_fresh_session_with_auth_reserved(
                &guard,
                None,
                Some((m_b, llm::THINKING_HIGH.to_owned())),
                None,
                Some("dest-B".to_owned()),
            )
            .expect("rotate to B");
        drop(guard);

        assert!(
            listener_fired.load(Ordering::SeqCst),
            "ModelChange listener must fire"
        );
        let (st_after, fu_after) = runtime.agent().snapshot_queues();
        assert_eq!(
            st_after.len(),
            1,
            "R27-P2-03: destination steering queued during ModelChange listener MUST be preserved!"
        );
        assert_eq!(
            st_after[0].text_preview(),
            "destination B listener steering"
        );
        assert!(
            fu_after.is_empty(),
            "source Session A follow-up must remain cleared"
        );
        close(&mut runtime);
        let _ = fs::remove_dir_all(root);
    }
}
