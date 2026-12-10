//! Testable runtime for independent `/btw` side threads.
//!
//! [`crate::btw`] owns the portable thread, context, settings, and export
//! primitives. This module owns the runtime concerns around those primitives:
//! model resolution, request dispatch, cancellation, and per-thread queues.
//! It deliberately accepts a snapshot of [`agent::State`] and a supplied
//! [`agent::AssistantResponder`], so dispatching a side question cannot append
//! to or otherwise mutate the main agent transcript.
//!
//! Threads live in memory and belong to one session at a time. pi-btw keeps
//! them per session lifetime and drops them on `/new`, `/resume`, `/fork` and
//! reload (session-lifetime.ts). GoshCoder additionally saves them with the
//! session: an optional [`Options::persist`] hook receives one
//! [`PersistEvent`] per durable change, [`restore_session_threads`] decodes
//! what a session saved, and [`Runtime::replace_threads`] and
//! [`Runtime::discard_threads`] follow the session when it changes.

use std::{
    collections::BTreeMap,
    error::Error as StdError,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{agent, btw, catalog::Catalog, config, llm};

/// Result type returned by [`Runtime`] operations.
pub type Result<T> = std::result::Result<T, RuntimeError>;

/// Resolves a configured `provider/model` reference into model metadata.
///
/// Model-authentication failures should be returned as display-safe strings;
/// they become a warning and cause [`Runtime::resolve_selection`] to fall back
/// to the main agent's current model.
pub type ModelResolver =
    Arc<dyn Fn(&str) -> std::result::Result<llm::Model, String> + Send + Sync + 'static>;

/// The effective side-thread model, thinking level, and non-fatal warnings.
pub type Selection = btw::ResolvedSelection;

/// Session custom entry type holding the discard marker (since version 2)
/// or, in sessions written before that, a full snapshot of every thread.
pub const CUSTOM_TYPE: &str = "goshcoder.btw";
/// Prefix of the per-thread entry types: `goshcoder.btw/<thread-id>`.
pub const THREAD_CUSTOM_TYPE_PREFIX: &str = "goshcoder.btw/";
/// Schema version written in every entry.
pub const PAYLOAD_VERSION: u64 = 2;
/// The full-snapshot schema written before per-thread entries.
const SNAPSHOT_PAYLOAD_VERSION: u64 = 1;
/// Most recently updated threads restored from a session.
pub const MAX_PERSISTED_THREADS: usize = 50;
/// Newest turns kept per persisted thread.
pub const MAX_PERSISTED_TURNS: usize = 200;
/// Upper bound for one encoded thread; its oldest turns are dropped first.
pub const MAX_THREAD_PAYLOAD_BYTES: usize = 256 << 10;

/// The session custom entry type for one thread.
#[must_use]
pub fn thread_custom_type(thread_id: &str) -> String {
    format!("{THREAD_CUSTOM_TYPE_PREFIX}{thread_id}")
}

/// A durable change for the session that owns the threads.
#[derive(Clone, Debug, PartialEq)]
pub enum PersistEvent {
    /// A thread recorded a turn or changed its thinking level. Only this
    /// thread is written: rewriting every thread on every answer made the
    /// session file grow with the square of the side questions asked.
    Thread { thread: btw::Thread, epoch: u64 },
    /// Every earlier thread was discarded (`/new`, `/clear`). Entries from
    /// an older epoch are ignored when the session is restored.
    Discard { epoch: u64 },
}

impl PersistEvent {
    /// The custom entry type and payload to record.
    pub fn encode(&self) -> std::result::Result<(String, Value), String> {
        match self {
            Self::Thread { thread, epoch } => encode_thread(thread, *epoch)
                .map(|payload| (thread_custom_type(&thread.id), payload)),
            Self::Discard { epoch } => Ok((
                CUSTOM_TYPE.to_owned(),
                serde_json::json!({"version": PAYLOAD_VERSION, "epoch": epoch}),
            )),
        }
    }
}

/// Receives each durable change. It runs while the runtime holds its
/// scheduling lock, so a session change cannot slip between the decision to
/// save and the write; it must not call back into the runtime.
pub type PersistHook = Arc<dyn Fn(PersistEvent) + Send + Sync + 'static>;

/// Threads a session saved, and the discard epoch new saves continue from.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RestoredThreads {
    pub threads: Vec<btw::Thread>,
    pub epoch: u64,
    /// Entries that could not be read and were skipped.
    pub warnings: Vec<String>,
}

/// Construction settings for a [`Runtime`].
#[derive(Clone)]
pub struct Options {
    /// Location of the independently managed `pi-btw.json` file.
    pub settings_path: PathBuf,
    /// Prefix of every provider-side request ID: a thread's requests use
    /// `<side_session_id_prefix>:<routing id>`. An empty prefix falls back to
    /// `btw`.
    pub side_session_id_prefix: String,
    /// Called after a thread records a turn or a thread-local thinking level
    /// changes, and when threads are discarded. `None` keeps threads in
    /// memory only.
    pub persist: Option<PersistHook>,
    /// Threads saved by an earlier runtime, inserted before any new thread is
    /// created so their IDs are never reused.
    pub restored: RestoredThreads,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            settings_path: config::btw_path(),
            side_session_id_prefix: "btw".to_owned(),
            persist: None,
            restored: RestoredThreads::default(),
        }
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Options")
            .field("settings_path", &self.settings_path)
            .field("side_session_id_prefix", &self.side_session_id_prefix)
            .field("persist", &self.persist.as_ref().map(|_| "<hook>"))
            .field("restored", &self.restored)
            .finish()
    }
}

/// One thread's entry.
#[derive(Deserialize, Serialize)]
struct ThreadPayload {
    version: u64,
    #[serde(default)]
    epoch: u64,
    thread: btw::Thread,
}

/// The legacy full snapshot and, since version 2, the discard marker.
#[derive(Deserialize)]
struct SnapshotPayload {
    version: u64,
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    threads: Vec<btw::Thread>,
}

/// Encodes one thread for [`thread_custom_type`].
///
/// Only the newest [`MAX_PERSISTED_TURNS`] turns are kept, and older turns
/// are dropped until the entry fits [`MAX_THREAD_PAYLOAD_BYTES`]. A thread
/// whose single newest turn is still too large is not saved.
pub fn encode_thread(thread: &btw::Thread, epoch: u64) -> std::result::Result<Value, String> {
    let mut thread = thread.clone();
    let excess = thread.turns.len().saturating_sub(MAX_PERSISTED_TURNS);
    thread.turns.drain(..excess);
    loop {
        let payload = ThreadPayload {
            version: PAYLOAD_VERSION,
            epoch,
            thread,
        };
        let size = serde_json::to_vec(&payload)
            .map_err(|error| error.to_string())?
            .len();
        if size <= MAX_THREAD_PAYLOAD_BYTES {
            return serde_json::to_value(payload).map_err(|error| error.to_string());
        }
        thread = payload.thread;
        if thread.turns.len() <= 1 {
            return Err(format!(
                "side thread {} is larger than {} KiB",
                thread.id,
                MAX_THREAD_PAYLOAD_BYTES >> 10
            ));
        }
        // Halving keeps a long thread's trimming logarithmic in its turns.
        let excess = thread.turns.len().div_ceil(2).min(thread.turns.len() - 1);
        thread.turns.drain(..excess);
    }
}

/// Decodes the BTW entries among a session's latest custom payloads (one per
/// custom type, as [`crate::session::RestoredSession::custom`] holds them).
///
/// A version-1 snapshot under [`CUSTOM_TYPE`] is read for sessions saved
/// before per-thread entries; a per-thread entry of the same thread wins
/// unless it is older. Threads that never recorded a turn are skipped, and
/// only the [`MAX_PERSISTED_THREADS`] most recently updated are returned.
pub fn restore_session_threads<'a>(
    custom: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> RestoredThreads {
    let mut restored = RestoredThreads::default();
    let mut snapshot = Vec::new();
    let mut entries = Vec::new();
    for (custom_type, payload) in custom {
        if custom_type == CUSTOM_TYPE {
            match SnapshotPayload::deserialize(payload) {
                Ok(decoded) if decoded.version == SNAPSHOT_PAYLOAD_VERSION => {
                    snapshot = decoded.threads;
                }
                Ok(decoded) if decoded.version == PAYLOAD_VERSION => restored.epoch = decoded.epoch,
                Ok(decoded) => restored.warnings.push(format!(
                    "ignoring unreadable saved side threads: unsupported BTW payload version {}",
                    decoded.version
                )),
                Err(error) => restored
                    .warnings
                    .push(format!("ignoring unreadable saved side threads: {error}")),
            }
        } else if let Some(id) = custom_type.strip_prefix(THREAD_CUSTOM_TYPE_PREFIX) {
            match ThreadPayload::deserialize(payload) {
                Ok(decoded) if decoded.version == PAYLOAD_VERSION && decoded.thread.id == id => {
                    entries.push(decoded);
                }
                Ok(_) => restored
                    .warnings
                    .push(format!("ignoring unreadable saved side thread {id}")),
                Err(error) => restored.warnings.push(format!(
                    "ignoring unreadable saved side thread {id}: {error}"
                )),
            }
        }
    }

    let mut threads = BTreeMap::<String, btw::Thread>::new();
    for thread in snapshot {
        threads.insert(thread.id.clone(), thread);
    }
    for entry in entries {
        if entry.epoch < restored.epoch {
            continue;
        }
        let newer = threads
            .get(&entry.thread.id)
            .is_none_or(|existing| existing.updated_at <= entry.thread.updated_at);
        if newer {
            threads.insert(entry.thread.id.clone(), entry.thread);
        }
    }
    let mut threads = threads
        .into_values()
        .filter(|thread| !thread.turns.is_empty())
        .collect::<Vec<_>>();
    threads.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    threads.truncate(MAX_PERSISTED_THREADS);
    restored.threads = threads;
    restored
}

/// A new thread and the settings selection used to initialize it.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateOutcome {
    pub thread: btw::Thread,
    pub selection: Selection,
}

/// Per-thread queue state for a frontend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueStatus {
    pub thread_id: String,
    pub queued: usize,
    pub running: bool,
}

/// The terminal state of one dispatched side question.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DispatchStatus {
    /// A response was recorded as a successful side-thread turn.
    Answered { answer: String },
    /// A provider or responder failure was recorded as an error turn.
    Failed { message: String },
    /// The request was cancelled and deliberately did not create a turn.
    Cancelled,
}

/// Details produced after [`Runtime::run_next`] dispatches one queued question.
#[derive(Clone, Debug, PartialEq)]
pub struct DispatchOutcome {
    /// Snapshot after this request was recorded, or after cancellation.
    pub thread: btw::Thread,
    /// The normalized question sent to the responder.
    pub question: String,
    /// Whether the caller queued this as an initial prompt or a follow-up.
    pub question_kind: btw::QueuedQuestionKind,
    /// Provider result after cancellation and error handling.
    pub status: DispatchStatus,
    /// Model and thinking settings used for this request.
    pub selection: Selection,
    /// Questions still waiting after this request completed.
    pub queued: usize,
}

/// Deterministic, ready-to-insert output for bringing side context to main.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BringOutput {
    pub thread_id: String,
    pub segments: Vec<btw::Segment>,
    pub text: String,
    pub estimated_tokens: usize,
}

/// Result of changing a thread-local thinking level.
#[derive(Clone, Debug, PartialEq)]
pub struct ThinkingLevelChange {
    /// The level after clamping it to the independently selected side model.
    pub thinking_level: llm::ThinkingLevel,
    /// Whether the new level was saved to `pi-btw.json`.
    pub remembered: bool,
    /// A persistence failure that did not undo the in-memory thread change.
    pub persistence_error: Option<String>,
    /// Selection warnings encountered while choosing the side model.
    pub selection: Selection,
}

/// Runtime-level failures that are distinct from a side-model response failure.
#[derive(Debug)]
pub enum RuntimeError {
    EmptyQuestion,
    EmptyThinkingLevel,
    UnknownThread(String),
    ThreadBusy(String),
    NoSuccessfulAnswer(String),
    Settings(btw::SettingsError),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyQuestion => formatter.write_str("a BTW question cannot be empty"),
            Self::EmptyThinkingLevel => formatter.write_str("a BTW thinking level cannot be empty"),
            Self::UnknownThread(id) => write!(formatter, "unknown BTW thread {id:?}"),
            Self::ThreadBusy(id) => write!(formatter, "BTW thread {id:?} is already answering"),
            Self::NoSuccessfulAnswer(id) => {
                write!(
                    formatter,
                    "BTW thread {id:?} has no successful answer to bring"
                )
            }
            Self::Settings(error) => error.fmt(formatter),
        }
    }
}

impl StdError for RuntimeError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Settings(error) => Some(error),
            Self::EmptyQuestion
            | Self::EmptyThinkingLevel
            | Self::UnknownThread(_)
            | Self::ThreadBusy(_)
            | Self::NoSuccessfulAnswer(_) => None,
        }
    }
}

impl From<btw::SettingsError> for RuntimeError {
    fn from(error: btw::SettingsError) -> Self {
        Self::Settings(error)
    }
}

/// Thread-safe side-thread runtime suitable for a terminal frontend worker.
///
/// Clones share the same in-memory threads and queues. A frontend can enqueue
/// work on its event loop and call [`run_next`](Self::run_next) on a worker
/// with a cloned runtime; [`cancel`](Self::cancel) remains available from the
/// event loop while the responder is running.
#[derive(Clone)]
pub struct Runtime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    manager: btw::Manager,
    responder: agent::AssistantResponder,
    resolve_model: ModelResolver,
    settings_path: PathBuf,
    side_session_id_prefix: String,
    persist: Option<PersistHook>,
    scheduling: Mutex<Scheduling>,
}

/// Per-thread queues plus the binding to the session that owns the threads.
/// Recording a turn, saving it, and detaching from a session all happen under
/// this one lock, which orders them.
#[derive(Default)]
struct Scheduling {
    /// Bumped whenever the threads stop belonging to the open session, so a
    /// request started before that records and saves nothing.
    generation: u64,
    /// Discard epoch written with every saved thread.
    epoch: u64,
    threads: BTreeMap<String, ThreadRuntimeState>,
}

#[derive(Default)]
struct ThreadRuntimeState {
    queue: btw::QuestionQueue,
    /// Cancellation for the request in flight, if any.
    running: Option<agent::CancellationToken>,
}

enum ResponderOutcome {
    Answered(Box<llm::AssistantMessage>),
    Failed(String),
    Cancelled,
}

impl Runtime {
    /// Creates a runtime with an injectable side-model resolver.
    pub fn new<F>(responder: agent::AssistantResponder, resolve_model: F, options: Options) -> Self
    where
        F: Fn(&str) -> std::result::Result<llm::Model, String> + Send + Sync + 'static,
    {
        Self::with_model_resolver(responder, Arc::new(resolve_model), options)
    }

    /// Creates a runtime from a reusable resolver callback.
    pub fn with_model_resolver(
        responder: agent::AssistantResponder,
        resolve_model: ModelResolver,
        options: Options,
    ) -> Self {
        let manager = btw::Manager::new();
        manager.restore_threads(options.restored.threads);
        Self {
            inner: Arc::new(RuntimeInner {
                manager,
                responder,
                resolve_model,
                settings_path: options.settings_path,
                side_session_id_prefix: options.side_session_id_prefix,
                persist: options.persist,
                scheduling: Mutex::new(Scheduling {
                    epoch: options.restored.epoch,
                    ..Scheduling::default()
                }),
            }),
        }
    }

    /// Creates a runtime whose configured side model is resolved through a
    /// normal authenticated catalog.
    pub fn with_catalog(
        responder: agent::AssistantResponder,
        catalog: Catalog,
        options: Options,
    ) -> Self {
        Self::new(
            responder,
            move |reference| {
                catalog
                    .resolve_model(reference)
                    .map(|resolved| resolved.model)
                    .map_err(|error| error.to_string())
            },
            options,
        )
    }

    /// Returns the `pi-btw.json` path used by this runtime.
    #[must_use]
    pub fn settings_path(&self) -> &Path {
        &self.inner.settings_path
    }

    /// Reads the current `pi-btw.json` document without creating it.
    #[must_use]
    pub fn read_settings(&self) -> btw::SettingsResult {
        btw::read_settings(self.settings_path())
    }

    /// Applies a validated, non-destructive settings patch.
    pub fn update_settings(&self, patch: btw::SettingsPatch) -> Result<btw::Settings> {
        btw::update_settings(self.settings_path(), patch).map_err(Into::into)
    }

    /// Resolves the configured side model and thinking level against a main
    /// agent state snapshot.
    ///
    /// Invalid settings and unavailable configured models are warnings; both
    /// cases retain an independently owned copy of the current main model.
    #[must_use]
    pub fn resolve_selection(&self, main_state: &agent::State) -> Selection {
        let settings = self.read_settings();
        let mut selection = btw::resolve_selection(
            &main_state.model,
            &main_state.thinking_level,
            &settings.settings,
            |reference| (self.inner.resolve_model)(reference),
        );
        if settings.kind == btw::SettingsKind::Invalid {
            selection
                .warnings
                .insert(0, format!("pi-btw settings ignored: {}", settings.reason));
        }
        selection
    }

    /// Starts a new in-memory side thread with a bounded, read-only snapshot
    /// of the durable main transcript. It is saved only once it records a
    /// turn.
    #[must_use]
    pub fn create_thread(&self, main_state: &agent::State) -> CreateOutcome {
        let selection = self.resolve_selection(main_state);
        let conversation_context = btw::build_conversation_context(&main_state.messages);
        let thread = self
            .inner
            .manager
            .new_thread(conversation_context, selection.thinking_level.clone());
        lock(&self.inner.scheduling)
            .threads
            .entry(thread.id.clone())
            .or_default();
        CreateOutcome { thread, selection }
    }

    /// Reopens an existing in-memory side thread for rendering or dispatch.
    ///
    /// This does not read anything from disk; it returns a fresh immutable
    /// snapshot of a thread created by this runtime or supplied through
    /// [`Options::restored`] or [`replace_threads`](Self::replace_threads).
    pub fn resume_thread(&self, thread: impl AsRef<str>) -> Result<btw::Thread> {
        let id = thread.as_ref().to_owned();
        let snapshot = self.require_thread(&id)?;
        lock(&self.inner.scheduling).threads.entry(id).or_default();
        Ok(snapshot)
    }

    /// Returns one immutable thread snapshot.
    pub fn thread(&self, thread: impl AsRef<str>) -> Result<btw::Thread> {
        self.require_thread(thread.as_ref())
    }

    /// Lists non-empty side threads in deterministic most-recently-updated
    /// order.
    #[must_use]
    pub fn list_threads(&self) -> Vec<btw::Summary> {
        self.inner.manager.list()
    }

    /// Queues an initial side prompt for a thread.
    pub fn enqueue_prompt(
        &self,
        thread: impl AsRef<str>,
        question: impl Into<String>,
    ) -> Result<QueueStatus> {
        self.enqueue(
            thread.as_ref(),
            question.into(),
            btw::QueuedQuestionKind::Prompt,
        )
    }

    /// Queues a side follow-up without allowing it to overtake earlier work.
    pub fn enqueue_follow_up(
        &self,
        thread: impl AsRef<str>,
        question: impl Into<String>,
    ) -> Result<QueueStatus> {
        self.enqueue(
            thread.as_ref(),
            question.into(),
            btw::QueuedQuestionKind::FollowUp,
        )
    }

    /// Returns whether a thread has a running request and how many questions
    /// still await dispatch.
    pub fn queue_status(&self, thread: impl AsRef<str>) -> Result<QueueStatus> {
        let id = thread.as_ref().to_owned();
        self.require_thread(&id)?;
        let scheduling = lock(&self.inner.scheduling);
        let thread_state = scheduling.threads.get(&id);
        Ok(QueueStatus {
            thread_id: id,
            queued: thread_state.map_or(0, |state| state.queue.len()),
            running: thread_state.is_some_and(|state| state.running.is_some()),
        })
    }

    /// Removes pending questions without affecting a currently running one.
    pub fn clear_queue(&self, thread: impl AsRef<str>) -> Result<usize> {
        let id = thread.as_ref().to_owned();
        self.require_thread(&id)?;
        let mut scheduling = lock(&self.inner.scheduling);
        let state = scheduling.threads.entry(id).or_default();
        let removed = state.queue.len();
        state.queue.clear();
        Ok(removed)
    }

    /// Cooperatively cancels a currently running request.
    ///
    /// This does not remove pending follow-ups. Use [`clear_queue`](Self::clear_queue)
    /// as well when closing a side-thread view should discard them.
    pub fn cancel(&self, thread: impl AsRef<str>) -> Result<bool> {
        let id = thread.as_ref().to_owned();
        self.require_thread(&id)?;
        let scheduling = lock(&self.inner.scheduling);
        let Some(cancellation) = scheduling
            .threads
            .get(&id)
            .and_then(|state| state.running.as_ref())
        else {
            return Ok(false);
        };
        cancellation.cancel();
        Ok(true)
    }

    /// Cancels every running request and drops every queued question, which
    /// is what Ctrl-C means in pi-btw ("Ctrl+C cancels the response and
    /// discards ... queued questions"). Completed turns stay. Returns how
    /// many requests were running.
    pub fn cancel_all(&self) -> usize {
        cancel_all_locked(&mut lock(&self.inner.scheduling))
    }

    /// Detaches the threads from the open session before it changes.
    ///
    /// Running requests are cancelled, queues are dropped, and nothing
    /// started earlier records or saves afterwards, so an answer can never
    /// land in the session switched to. The threads themselves stay, so a
    /// change that fails keeps them; a successful one follows with
    /// [`replace_threads`](Self::replace_threads) or
    /// [`discard_threads`](Self::discard_threads).
    pub fn detach(&self) {
        detach_locked(&mut lock(&self.inner.scheduling));
    }

    /// Makes `restored` the threads of the session that is now open, as
    /// after `/resume`, `/fork`, `/import`, or `/clone`.
    pub fn replace_threads(&self, restored: RestoredThreads) {
        let mut scheduling = lock(&self.inner.scheduling);
        detach_locked(&mut scheduling);
        scheduling.epoch = restored.epoch;
        self.inner.manager.replace_threads(restored.threads);
    }

    /// Discards every thread, as pi-btw does when the conversation starts
    /// over ("`/new`, `/resume`, `/fork`, `/reload`, and restart discard
    /// retained threads"), and records that so reopening the session does
    /// not bring them back.
    pub fn discard_threads(&self) {
        let mut scheduling = lock(&self.inner.scheduling);
        detach_locked(&mut scheduling);
        let started = self.inner.manager.has_started_threads();
        self.inner.manager.replace_threads(Vec::new());
        if started {
            scheduling.epoch = scheduling.epoch.saturating_add(1);
            if let Some(persist) = &self.inner.persist {
                persist(PersistEvent::Discard {
                    epoch: scheduling.epoch,
                });
            }
        }
    }

    /// Runs exactly one queued question for a thread.
    ///
    /// The caller owns scheduling: a UI may invoke this on a worker, then
    /// react to `queued` in the returned outcome by scheduling another call.
    /// The supplied `main_state` is read only. Its messages are used only for
    /// model selection and the context captured when the thread was created;
    /// no main-agent API is called here.
    pub fn run_next(
        &self,
        main_state: &agent::State,
        thread: impl AsRef<str>,
    ) -> Result<Option<DispatchOutcome>> {
        let id = thread.as_ref().to_owned();
        self.require_thread(&id)?;
        let Some((queued_question, cancellation, generation)) = self.start_next(&id)? else {
            return Ok(None);
        };

        let mut selection = self.resolve_selection(main_state);
        let prepared = {
            let scheduling = lock(&self.inner.scheduling);
            if scheduling.generation == generation {
                self.inner.manager.snapshot(&id).map(|thread| {
                    let level = btw::clamp_thinking_level(&selection.model, &thread.thinking_level);
                    // Holds by construction: the thread exists under this lock.
                    let _ = self.inner.manager.set_thinking_level(&id, level.clone());
                    (thread, level)
                })
            } else {
                None
            }
        };
        let Some((mut thread_for_request, thinking_level)) = prepared else {
            self.abandon(&id, generation);
            return Err(RuntimeError::UnknownThread(id));
        };
        thread_for_request.thinking_level = thinking_level.clone();
        selection.thinking_level = thinking_level;
        let context = btw::build_request_context(&thread_for_request, &queued_question.question);
        let responder_outcome = self.respond(
            &selection.model,
            &context,
            selection.thinking_level.clone(),
            self.request_session_id(&thread_for_request),
            cancellation,
        );

        // This lock is the linearization point between cancel, a session
        // change, and a completed response: the turn is recorded and saved
        // exactly once, or not at all.
        let mut scheduling = lock(&self.inner.scheduling);
        if scheduling.generation != generation {
            // The threads now belong to another session; this request's
            // thread and queue are no longer its to touch.
            return Ok(Some(DispatchOutcome {
                thread: thread_for_request,
                question: queued_question.question,
                question_kind: queued_question.kind,
                status: DispatchStatus::Cancelled,
                selection,
                queued: 0,
            }));
        }
        let (cancelled, queued) = {
            let state = scheduling.threads.entry(id.clone()).or_default();
            let cancelled = state
                .running
                .take()
                .is_none_or(|cancellation| cancellation.is_cancelled());
            (cancelled, state.queue.len())
        };
        let status = if cancelled {
            DispatchStatus::Cancelled
        } else {
            match responder_outcome {
                ResponderOutcome::Answered(response) => self
                    .inner
                    .manager
                    .record_answered(&id, queued_question.question.clone(), *response)
                    .map(|answer| DispatchStatus::Answered { answer })
                    .map_err(runtime_thread_error)?,
                ResponderOutcome::Failed(message) => self
                    .inner
                    .manager
                    .record_error(&id, queued_question.question.clone(), message.clone())
                    .map(|()| DispatchStatus::Failed { message })
                    .map_err(runtime_thread_error)?,
                ResponderOutcome::Cancelled => DispatchStatus::Cancelled,
            }
        };
        let thread = self.require_thread(&id)?;
        if status != DispatchStatus::Cancelled {
            self.persist_locked(&scheduling, &thread);
        } else if thread.turns.is_empty() && queued == 0 {
            // pi-btw retains a thread only once it has a result (btw.ts keeps
            // a state with a title and turns); a cancelled first question
            // leaves nothing to resume.
            self.inner.manager.remove(&id);
            scheduling.threads.remove(&id);
        }
        drop(scheduling);

        Ok(Some(DispatchOutcome {
            thread,
            question: queued_question.question,
            question_kind: queued_question.kind,
            status,
            selection,
            queued,
        }))
    }

    /// Changes a thread-local level and persists it only when the current
    /// `pi-btw.json` preference permits remembering such changes.
    ///
    /// A settings-write failure is returned in [`ThinkingLevelChange`] because
    /// the local thread change has already succeeded and should remain usable.
    pub fn set_thread_thinking_level(
        &self,
        main_state: &agent::State,
        thread: impl AsRef<str>,
        requested: impl AsRef<str>,
    ) -> Result<ThinkingLevelChange> {
        let id = thread.as_ref().to_owned();
        self.require_thread(&id)?;
        let requested = requested.as_ref().trim();
        if requested.is_empty() {
            return Err(RuntimeError::EmptyThinkingLevel);
        }

        let mut selection = self.resolve_selection(main_state);
        let thinking_level = btw::clamp_thinking_level(&selection.model, requested);
        {
            let scheduling = lock(&self.inner.scheduling);
            self.inner
                .manager
                .set_thinking_level(&id, thinking_level.clone())
                .map_err(runtime_thread_error)?;
            let thread = self.require_thread(&id)?;
            self.persist_locked(&scheduling, &thread);
        }
        selection.thinking_level = thinking_level.clone();

        let mut remembered = false;
        let mut persistence_error = None;
        if selection.remember_thinking_level_changes {
            let patch = btw::SettingsPatch {
                thinking_level: btw::SettingChange::Set(thinking_level.clone()),
                ..btw::SettingsPatch::default()
            };
            match btw::update_settings(self.settings_path(), patch) {
                Ok(_) => remembered = true,
                Err(error) => persistence_error = Some(error.to_string()),
            }
        }

        Ok(ThinkingLevelChange {
            thinking_level,
            remembered,
            persistence_error,
            selection,
        })
    }

    /// Selects successful turns using [`btw::BringSelection`] and produces the
    /// exact escaped main-context wrapper provided by [`crate::btw`].
    pub fn export(
        &self,
        thread: impl AsRef<str>,
        selection: btw::BringSelection,
    ) -> Result<BringOutput> {
        let thread = self.require_thread(thread.as_ref())?;
        let segments = btw::select_bring_segments(&thread, selection);
        if segments.is_empty() {
            return Err(RuntimeError::NoSuccessfulAnswer(thread.id));
        }
        let text = btw::format_bring_to_main(&segments);
        let estimated_tokens = btw::estimate_tokens(&segments);
        Ok(BringOutput {
            thread_id: thread.id,
            segments,
            text,
            estimated_tokens,
        })
    }

    /// Alias for [`export`](Self::export) used by a frontend's "bring to main"
    /// action.
    pub fn bring_to_main(
        &self,
        thread: impl AsRef<str>,
        selection: btw::BringSelection,
    ) -> Result<BringOutput> {
        self.export(thread, selection)
    }

    fn enqueue(
        &self,
        thread: &str,
        question: String,
        kind: btw::QueuedQuestionKind,
    ) -> Result<QueueStatus> {
        let id = thread.to_owned();
        self.require_thread(&id)?;
        let question = question.trim().to_owned();
        if question.is_empty() {
            return Err(RuntimeError::EmptyQuestion);
        }

        let mut scheduling = lock(&self.inner.scheduling);
        let state = scheduling.threads.entry(id.clone()).or_default();
        match kind {
            btw::QueuedQuestionKind::Prompt => state.queue.enqueue_prompt(question),
            btw::QueuedQuestionKind::FollowUp => state.queue.enqueue_follow_up(question),
        }
        Ok(QueueStatus {
            thread_id: id,
            queued: state.queue.len(),
            running: state.running.is_some(),
        })
    }

    fn start_next(
        &self,
        thread_id: &str,
    ) -> Result<Option<(btw::QueuedQuestion, agent::CancellationToken, u64)>> {
        let mut scheduling = lock(&self.inner.scheduling);
        let generation = scheduling.generation;
        let state = scheduling.threads.entry(thread_id.to_owned()).or_default();
        if state.running.is_some() {
            return Err(RuntimeError::ThreadBusy(thread_id.to_owned()));
        }
        let Some(question) = state.queue.dequeue() else {
            return Ok(None);
        };
        let cancellation = agent::CancellationToken::default();
        state.running = Some(cancellation.clone());
        Ok(Some((question, cancellation, generation)))
    }

    fn respond(
        &self,
        model: &llm::Model,
        context: &llm::Context,
        thinking_level: llm::ThinkingLevel,
        session_id: String,
        cancellation: agent::CancellationToken,
    ) -> ResponderOutcome {
        if cancellation.is_cancelled() {
            return ResponderOutcome::Cancelled;
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            (self.inner.responder)(
                model,
                context,
                agent::RequestOptions {
                    cancellation,
                    thinking_level,
                    thinking_budgets: None,
                    temperature: None,
                    max_tokens: None,
                    tool_choice: None,
                    cache_retention: None,
                    session_id,
                    assistant_event_listener: None,
                    required_auth: None,
                    has_steering: None,
                },
            )
        }));
        match result {
            Ok(Ok(response)) if response_was_cancelled(&response) => ResponderOutcome::Cancelled,
            Ok(Ok(response)) if response_was_error(&response) => {
                ResponderOutcome::Failed(response_error_message(&response))
            }
            Ok(Ok(response)) => ResponderOutcome::Answered(Box::new(response)),
            Ok(Err(error)) if error.trim().is_empty() => {
                ResponderOutcome::Failed("side responder returned an error".to_owned())
            }
            Ok(Err(error)) => ResponderOutcome::Failed(error),
            Err(_) => ResponderOutcome::Failed("side responder panicked".to_owned()),
        }
    }

    /// Releases a request that could not be sent, unless the session changed
    /// meanwhile and its state is no longer this request's.
    fn abandon(&self, thread_id: &str, generation: u64) {
        let mut scheduling = lock(&self.inner.scheduling);
        if scheduling.generation == generation
            && let Some(state) = scheduling.threads.get_mut(thread_id)
        {
            state.running = None;
        }
    }

    fn require_thread(&self, thread_id: &str) -> Result<btw::Thread> {
        self.inner
            .manager
            .snapshot(thread_id)
            .ok_or_else(|| RuntimeError::UnknownThread(thread_id.to_owned()))
    }

    fn request_session_id(&self, thread: &btw::Thread) -> String {
        let prefix = self.inner.side_session_id_prefix.trim();
        let prefix = if prefix.is_empty() { "btw" } else { prefix };
        format!("{prefix}:{}", thread.routing_id)
    }

    /// Hands one started thread to the persistence hook. The caller holds the
    /// scheduling lock, so a session change cannot happen between the check
    /// that the thread still belongs to the open session and the write.
    fn persist_locked(&self, scheduling: &Scheduling, thread: &btw::Thread) {
        if thread.turns.is_empty() {
            return;
        }
        if let Some(persist) = &self.inner.persist {
            persist(PersistEvent::Thread {
                thread: thread.clone(),
                epoch: scheduling.epoch,
            });
        }
    }
}

fn cancel_all_locked(scheduling: &mut Scheduling) -> usize {
    let mut running = 0;
    for state in scheduling.threads.values_mut() {
        state.queue.clear();
        if let Some(cancellation) = &state.running {
            cancellation.cancel();
            running += 1;
        }
    }
    running
}

fn detach_locked(scheduling: &mut Scheduling) {
    cancel_all_locked(scheduling);
    scheduling.threads.clear();
    scheduling.generation = scheduling.generation.wrapping_add(1);
}

fn runtime_thread_error(error: btw::ThreadError) -> RuntimeError {
    match error {
        btw::ThreadError::UnknownThread(id) => RuntimeError::UnknownThread(id),
    }
}

fn response_was_cancelled(response: &llm::AssistantMessage) -> bool {
    response.stop_reason.eq_ignore_ascii_case("aborted")
        || response.stop_reason.eq_ignore_ascii_case("cancelled")
}

fn response_was_error(response: &llm::AssistantMessage) -> bool {
    response.stop_reason.eq_ignore_ascii_case("error") || !response.error_message.trim().is_empty()
}

fn response_error_message(response: &llm::AssistantMessage) -> String {
    let message = response.error_message.trim();
    if message.is_empty() {
        "side model returned an error".to_owned()
    } else {
        message.to_owned()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use super::*;

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn test_directory(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after the epoch")
            .as_nanos();
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("goshcoder-btw-runtime-{label}-{nonce}-{sequence}"));
        fs::create_dir_all(&path).expect("create test directory");
        path
    }

    fn model(provider: &str, id: &str, reasoning: bool) -> llm::Model {
        llm::Model {
            id: id.to_owned(),
            name: id.to_owned(),
            api: "test".to_owned(),
            provider: provider.to_owned(),
            reasoning,
            ..llm::Model::default()
        }
    }

    fn assistant(text: &str) -> llm::AssistantMessage {
        llm::AssistantMessage {
            content: vec![llm::ContentBlock::text(text)],
            api: "test".to_owned(),
            provider: "test".to_owned(),
            model: "test-model".to_owned(),
            stop_reason: "stop".to_owned(),
            timestamp: 1,
            ..llm::AssistantMessage::default()
        }
    }

    fn user(text: impl Into<String>) -> llm::Message {
        llm::Message::User(llm::UserMessage::text(text, 1))
    }

    fn main_state(messages: Vec<llm::Message>) -> agent::State {
        agent::State {
            system_prompt: "main instructions".to_owned(),
            model: model("main", "current", true),
            thinking_level: llm::THINKING_MEDIUM.to_owned(),
            tools: Vec::new(),
            messages,
            compactions: Vec::new(),
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: Vec::new(),
            error_message: String::new(),
        }
    }

    fn options(path: PathBuf) -> Options {
        Options {
            settings_path: path,
            side_session_id_prefix: "test-side".to_owned(),
            ..Options::default()
        }
    }

    fn runtime_without_configured_model(
        responder: agent::AssistantResponder,
        path: PathBuf,
    ) -> Runtime {
        Runtime::new(
            responder,
            |_| Err("no configured side model".to_owned()),
            options(path),
        )
    }

    #[test]
    fn creates_resumes_lists_and_bounds_the_main_context() {
        let directory = test_directory("create");
        let settings_path = btw::settings_path(&directory);
        let state = main_state(vec![user("x".repeat(btw::MAX_CONTEXT_CHARS + 20))]);
        let responder: agent::AssistantResponder = Arc::new(|_, _, _| Ok(assistant("answer")));
        let runtime = runtime_without_configured_model(responder, settings_path.clone());

        let created = runtime.create_thread(&state);
        assert_eq!(created.thread.id, "btw-1");
        assert_eq!(created.thread.thinking_level, llm::THINKING_MEDIUM);
        assert!(
            created
                .thread
                .conversation_context
                .starts_with("[Earlier context omitted; showing the last")
        );
        let marker = format!(
            "[Earlier context omitted; showing the last {} characters.]\n",
            btw::MAX_CONTEXT_CHARS
        );
        assert_eq!(
            created.thread.conversation_context[marker.len()..]
                .chars()
                .count(),
            btw::MAX_CONTEXT_CHARS,
            "only the newest source context is retained"
        );
        assert!(
            !settings_path.exists(),
            "a settings read must not create a file"
        );
        assert!(runtime.list_threads().is_empty());

        let resumed = runtime
            .resume_thread(&created.thread)
            .expect("resume in-memory thread");
        assert_eq!(resumed.id, created.thread.id);
        runtime
            .enqueue_prompt(&created.thread, "  first question  ")
            .expect("queue prompt");
        let outcome = runtime
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("queued prompt");
        assert_eq!(outcome.question, "first question");
        assert_eq!(
            outcome.status,
            DispatchStatus::Answered {
                answer: "answer".to_owned()
            }
        );
        assert_eq!(runtime.list_threads()[0].id, created.thread.id);

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn selection_uses_pi_btw_settings_and_remembers_only_when_enabled() {
        let directory = test_directory("selection");
        let settings_path = btw::settings_path(&directory);
        fs::write(
            &settings_path,
            br#"{
  "model": "side/fast",
  "thinkingLevel": "high",
  "rememberThinkingLevelChanges": false
}"#,
        )
        .expect("write settings");
        let state = main_state(vec![user("main task")]);
        let resolved_references = Arc::new(Mutex::new(Vec::new()));
        let resolver_references = Arc::clone(&resolved_references);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let request_log = Arc::clone(&requests);
        let responder: agent::AssistantResponder = Arc::new(move |model, _, options| {
            lock(&request_log).push((
                model.provider.clone(),
                model.id.clone(),
                options.thinking_level,
                options.session_id,
            ));
            Ok(assistant("side answer"))
        });
        let runtime = Runtime::new(
            responder,
            move |reference| {
                lock(&resolver_references).push(reference.to_owned());
                Ok(model("side", "fast", true))
            },
            options(settings_path.clone()),
        );

        let created = runtime.create_thread(&state);
        assert_eq!(created.selection.model.provider, "side");
        assert_eq!(created.selection.model.id, "fast");
        assert_eq!(created.selection.thinking_level, llm::THINKING_HIGH);
        assert!(!created.selection.remember_thinking_level_changes);
        assert!(created.selection.warnings.is_empty());

        let changed = runtime
            .set_thread_thinking_level(&state, &created.thread, "low")
            .expect("change local side thinking");
        assert_eq!(changed.thinking_level, llm::THINKING_LOW);
        assert!(!changed.remembered);
        assert!(changed.persistence_error.is_none());
        assert_eq!(
            btw::read_settings(&settings_path).settings.thinking_level,
            llm::THINKING_HIGH,
            "remember=false must not rewrite the settings file"
        );

        runtime
            .enqueue_prompt(&created.thread, "use the configured model")
            .expect("queue question");
        let outcome = runtime
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("question");
        assert_eq!(outcome.selection.thinking_level, llm::THINKING_LOW);
        assert_eq!(
            lock(&requests).as_slice(),
            &[(
                "side".to_owned(),
                "fast".to_owned(),
                llm::THINKING_LOW.to_owned(),
                format!("test-side:{}", created.thread.routing_id)
            )]
        );
        assert!(
            !lock(&resolved_references).is_empty(),
            "configured model resolution should be requested"
        );

        fs::write(&settings_path, "{").expect("write invalid settings");
        let fallback = runtime.resolve_selection(&state);
        assert_eq!(fallback.model, state.model);
        assert_eq!(fallback.thinking_level, state.thinking_level);
        assert_eq!(fallback.warnings.len(), 1);
        assert!(fallback.warnings[0].starts_with("pi-btw settings ignored:"));

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn dispatch_is_isolated_from_the_main_agent_transcript() {
        let main_agent = agent::Agent::new(agent::AgentOptions {
            initial_state: agent::InitialState {
                model: model("main", "current", true),
                thinking_level: llm::THINKING_HIGH.to_owned(),
                messages: vec![
                    user("main request"),
                    llm::Message::Assistant(Box::new(assistant("main reply"))),
                ],
                ..agent::InitialState::default()
            },
            ..agent::AgentOptions::default()
        });
        let before = main_agent.state();
        let seen_contexts = Arc::new(Mutex::new(Vec::new()));
        let context_log = Arc::clone(&seen_contexts);
        let responder: agent::AssistantResponder = Arc::new(move |_, context, _| {
            lock(&context_log).push(context.clone());
            Ok(assistant("independent answer"))
        });
        let directory = test_directory("isolation");
        let runtime = runtime_without_configured_model(responder, btw::settings_path(&directory));

        let created = runtime.create_thread(&before);
        runtime
            .enqueue_prompt(&created.thread, "what is the next step?")
            .expect("queue");
        let outcome = runtime
            .run_next(&main_agent.state(), &created.thread)
            .expect("dispatch")
            .expect("question");
        assert!(matches!(outcome.status, DispatchStatus::Answered { .. }));

        let contexts = lock(&seen_contexts);
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].system_prompt, btw::SYSTEM_PROMPT);
        assert!(contexts[0].tools.is_empty());
        assert_eq!(contexts[0].messages.len(), 1);
        let prompt = contexts[0].messages[0].text_preview();
        assert!(prompt.contains("User: main request"));
        assert!(prompt.contains("Assistant: main reply"));
        assert!(prompt.contains("what is the next step?"));
        drop(contexts);

        let after = main_agent.state();
        assert_eq!(after.messages, before.messages);
        assert_eq!(after.model, before.model);
        assert_eq!(after.thinking_level, before.thinking_level);
        assert!(after.error_message.is_empty());
        assert_eq!(
            runtime
                .thread(&created.thread)
                .expect("side thread")
                .turns
                .len(),
            1
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn queued_follow_ups_are_fifo_and_replay_successful_turns() {
        let directory = test_directory("queue");
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let context_log = Arc::clone(&contexts);
        let calls = Arc::new(AtomicUsize::new(0));
        let call_count = Arc::clone(&calls);
        let responder: agent::AssistantResponder = Arc::new(move |_, context, _| {
            lock(&context_log).push(context.clone());
            let answer = if call_count.fetch_add(1, Ordering::Relaxed) == 0 {
                "first answer"
            } else {
                "second answer"
            };
            Ok(assistant(answer))
        });
        let runtime = runtime_without_configured_model(responder, btw::settings_path(&directory));
        let state = main_state(vec![user("main task")]);
        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "first")
            .expect("queue first");
        runtime
            .enqueue_follow_up(&created.thread, "second")
            .expect("queue second");

        let first = runtime
            .run_next(&state, &created.thread)
            .expect("run first")
            .expect("first result");
        assert_eq!(first.question_kind, btw::QueuedQuestionKind::Prompt);
        assert_eq!(first.queued, 1);
        let second = runtime
            .run_next(&state, &created.thread)
            .expect("run second")
            .expect("second result");
        assert_eq!(second.question_kind, btw::QueuedQuestionKind::FollowUp);
        assert_eq!(second.queued, 0);
        assert!(
            runtime
                .run_next(&state, &created.thread)
                .expect("empty queue")
                .is_none()
        );

        let contexts = lock(&contexts);
        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0].messages.len(), 1);
        assert_eq!(contexts[1].messages.len(), 3);
        assert!(
            contexts[1].messages[0]
                .text_preview()
                .contains("<conversation_context>")
        );
        assert_eq!(contexts[1].messages[1].text_preview(), "first answer");
        assert!(contexts[1].messages[2].text_preview().contains("second"));

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn responder_failures_are_recorded_and_excluded_from_follow_up_context() {
        let directory = test_directory("failure");
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let context_log = Arc::clone(&contexts);
        let calls = Arc::new(AtomicUsize::new(0));
        let call_count = Arc::clone(&calls);
        let responder: agent::AssistantResponder = Arc::new(move |_, context, _| {
            lock(&context_log).push(context.clone());
            if call_count.fetch_add(1, Ordering::Relaxed) == 0 {
                Err("provider unavailable".to_owned())
            } else {
                Ok(assistant("recovered"))
            }
        });
        let runtime = runtime_without_configured_model(responder, btw::settings_path(&directory));
        let state = main_state(vec![user("main task")]);
        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "failed question")
            .expect("queue failing question");
        runtime
            .enqueue_follow_up(&created.thread, "recovery question")
            .expect("queue recovery question");

        let failed = runtime
            .run_next(&state, &created.thread)
            .expect("run failure")
            .expect("failure result");
        assert_eq!(
            failed.status,
            DispatchStatus::Failed {
                message: "provider unavailable".to_owned()
            }
        );
        let recovered = runtime
            .run_next(&state, &created.thread)
            .expect("run recovery")
            .expect("recovery result");
        assert_eq!(
            recovered.status,
            DispatchStatus::Answered {
                answer: "recovered".to_owned()
            }
        );

        let snapshot = runtime.thread(&created.thread).expect("thread");
        assert_eq!(snapshot.turns.len(), 2);
        assert_eq!(snapshot.turns[0].kind, btw::TurnKind::Error);
        assert_eq!(snapshot.turns[1].kind, btw::TurnKind::Answered);
        assert_eq!(runtime.list_threads()[0].questions, 2);
        let contexts = lock(&contexts);
        assert_eq!(contexts[1].messages.len(), 1);
        assert!(
            contexts[1].messages[0]
                .text_preview()
                .contains("recovery question")
        );
        assert!(
            !contexts[1].messages[0]
                .text_preview()
                .contains("failed question"),
            "error turns must never be replayed"
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn cancellation_skips_the_turn_and_keeps_follow_ups_queued() {
        let directory = test_directory("cancel");
        let calls = Arc::new(AtomicUsize::new(0));
        let call_count = Arc::clone(&calls);
        let (started_sender, started_receiver) = mpsc::channel();
        let responder: agent::AssistantResponder = Arc::new(move |_, _, options| {
            if call_count.fetch_add(1, Ordering::Relaxed) == 0 {
                started_sender.send(()).expect("notify request start");
                while !options.cancellation.is_cancelled() {
                    thread::yield_now();
                }
                Err("responder observed cancellation".to_owned())
            } else {
                Ok(assistant("follow-up after cancellation"))
            }
        });
        let runtime = runtime_without_configured_model(responder, btw::settings_path(&directory));
        let state = main_state(vec![user("main task")]);
        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "cancel me")
            .expect("queue first");
        runtime
            .enqueue_follow_up(&created.thread, "still queued")
            .expect("queue follow-up");

        let worker_runtime = runtime.clone();
        let worker_state = state.clone();
        let thread_id = created.thread.id.clone();
        let worker = thread::spawn(move || worker_runtime.run_next(&worker_state, thread_id));
        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("responder should start");
        assert!(runtime.cancel(&created.thread).expect("cancel request"));

        let cancelled = worker
            .join()
            .expect("worker should not panic")
            .expect("runtime result")
            .expect("queued question");
        assert_eq!(cancelled.status, DispatchStatus::Cancelled);
        assert_eq!(cancelled.queued, 1);
        assert!(
            runtime
                .thread(&created.thread)
                .expect("thread")
                .turns
                .is_empty(),
            "cancellation must not create an error turn"
        );
        assert_eq!(
            runtime
                .queue_status(&created.thread)
                .expect("queue status")
                .queued,
            1
        );

        let follow_up = runtime
            .run_next(&state, &created.thread)
            .expect("run follow-up")
            .expect("follow-up result");
        assert_eq!(
            follow_up.status,
            DispatchStatus::Answered {
                answer: "follow-up after cancellation".to_owned()
            }
        );
        assert_eq!(
            runtime.thread(&created.thread).expect("thread").turns.len(),
            1
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn export_delegates_to_deterministic_btw_primitives() {
        let directory = test_directory("export");
        let calls = Arc::new(AtomicUsize::new(0));
        let call_count = Arc::clone(&calls);
        let responder: agent::AssistantResponder = Arc::new(move |_, _, _| {
            let answer = if call_count.fetch_add(1, Ordering::Relaxed) == 0 {
                "first answer"
            } else {
                "second answer"
            };
            Ok(assistant(answer))
        });
        let runtime = runtime_without_configured_model(responder, btw::settings_path(&directory));
        let state = main_state(vec![user("main task")]);
        let empty = runtime.create_thread(&state);
        assert!(matches!(
            runtime.export(&empty.thread, btw::BringSelection::Latest),
            Err(RuntimeError::NoSuccessfulAnswer(_))
        ));

        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "first")
            .expect("queue first");
        runtime
            .enqueue_follow_up(&created.thread, "second")
            .expect("queue second");
        runtime
            .run_next(&state, &created.thread)
            .expect("first dispatch");
        runtime
            .run_next(&state, &created.thread)
            .expect("second dispatch");

        let snapshot = runtime.thread(&created.thread).expect("thread");
        let all = runtime
            .export(&created.thread, btw::BringSelection::All)
            .expect("export all");
        let expected_segments = btw::select_bring_segments(&snapshot, btw::BringSelection::All);
        assert_eq!(all.segments, expected_segments);
        assert_eq!(all.text, btw::format_bring_to_main(&expected_segments));
        assert_eq!(
            all.estimated_tokens,
            btw::estimate_tokens(&expected_segments)
        );

        let latest = runtime
            .bring_to_main(&created.thread, btw::BringSelection::Latest)
            .expect("bring latest");
        assert_eq!(
            latest.segments,
            btw::select_bring_segments(&snapshot, btw::BringSelection::Latest)
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    /// Records every persistence event and, like a session, keeps the latest
    /// payload per custom type.
    #[derive(Clone, Default)]
    struct FakeSession {
        events: Arc<Mutex<Vec<PersistEvent>>>,
        custom: Arc<Mutex<BTreeMap<String, Value>>>,
    }

    impl FakeSession {
        fn hook(&self) -> PersistHook {
            let session = self.clone();
            Arc::new(move |event: PersistEvent| {
                let (custom_type, payload) = event.encode().expect("encode event");
                lock(&session.custom).insert(custom_type, payload);
                lock(&session.events).push(event);
            })
        }

        fn events(&self) -> Vec<PersistEvent> {
            lock(&self.events).clone()
        }

        fn restore(&self) -> RestoredThreads {
            restore_session_threads(lock(&self.custom).iter())
        }
    }

    fn saved_thread(event: &PersistEvent) -> &btw::Thread {
        match event {
            PersistEvent::Thread { thread, .. } => thread,
            PersistEvent::Discard { .. } => panic!("expected a thread event"),
        }
    }

    #[test]
    fn persistence_saves_only_the_changed_started_thread() {
        let directory = test_directory("persist");
        let calls = Arc::new(AtomicUsize::new(0));
        let call_count = Arc::clone(&calls);
        let responder: agent::AssistantResponder =
            Arc::new(
                move |_, _, _| match call_count.fetch_add(1, Ordering::Relaxed) {
                    0 | 3 => Ok(assistant("saved answer")),
                    1 => Err("provider unavailable".to_owned()),
                    _ => Ok(llm::AssistantMessage {
                        stop_reason: "aborted".to_owned(),
                        ..assistant("")
                    }),
                },
            );
        let session = FakeSession::default();
        let runtime = Runtime::new(
            responder,
            |_| Err("no configured side model".to_owned()),
            Options {
                persist: Some(session.hook()),
                ..options(btw::settings_path(&directory))
            },
        );
        let state = main_state(vec![user("main task")]);

        let created = runtime.create_thread(&state);
        let other = runtime.create_thread(&state);
        assert!(
            session.events().is_empty(),
            "a thread without a turn is not saved"
        );

        runtime
            .enqueue_prompt(&created.thread, "first")
            .expect("queue prompt");
        let answered = runtime
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("prompt");
        assert!(matches!(answered.status, DispatchStatus::Answered { .. }));
        let events = session.events();
        assert_eq!(events.len(), 1, "a completed turn saves its thread");
        assert_eq!(saved_thread(&events[0]).id, created.thread.id);
        assert_eq!(saved_thread(&events[0]).turns.len(), 1);

        runtime
            .set_thread_thinking_level(&state, &created.thread, "low")
            .expect("change thinking level");
        let events = session.events();
        assert_eq!(events.len(), 2, "a thinking-level change saves the thread");
        assert_eq!(saved_thread(&events[1]).thinking_level, llm::THINKING_LOW);
        runtime
            .set_thread_thinking_level(&state, &other.thread, "low")
            .expect("change an unstarted thread");
        assert_eq!(
            session.events().len(),
            2,
            "an unstarted thread stays unsaved"
        );

        runtime
            .enqueue_follow_up(&created.thread, "second")
            .expect("queue follow-up");
        let failed = runtime
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("follow-up");
        assert!(matches!(failed.status, DispatchStatus::Failed { .. }));
        assert_eq!(session.events().len(), 3, "a failed turn saves the thread");

        runtime
            .enqueue_follow_up(&created.thread, "third")
            .expect("queue follow-up");
        let cancelled = runtime
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("follow-up");
        assert_eq!(cancelled.status, DispatchStatus::Cancelled);
        assert_eq!(
            session.events().len(),
            3,
            "a cancelled request records no turn and saves nothing"
        );

        // A second thread's answer writes that thread alone: the first
        // thread's entry is not rewritten.
        runtime
            .enqueue_prompt(&other.thread, "other")
            .expect("queue other");
        runtime
            .run_next(&state, &other.thread)
            .expect("dispatch")
            .expect("other");
        let events = session.events();
        assert_eq!(events.len(), 4);
        assert_eq!(saved_thread(&events[3]).id, other.thread.id);
        let custom = lock(&session.custom).clone();
        assert_eq!(
            custom.keys().cloned().collect::<Vec<_>>(),
            [
                thread_custom_type(&created.thread.id),
                thread_custom_type(&other.thread.id)
            ]
        );
        let saved = &custom[&thread_custom_type(&created.thread.id)];
        assert_eq!(saved["version"], PAYLOAD_VERSION);
        assert_eq!(saved["thread"]["turns"][0]["answer"], "saved answer");
        assert!(
            saved["thread"]["turns"][0].get("response").is_none(),
            "only the answer text is saved, not the provider response"
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn a_cancelled_first_question_leaves_no_thread() {
        let directory = test_directory("cancel-first");
        let (started_sender, started_receiver) = mpsc::channel();
        let responder: agent::AssistantResponder = Arc::new(move |_, _, options| {
            started_sender.send(()).expect("notify request start");
            while !options.cancellation.is_cancelled() {
                thread::yield_now();
            }
            Err("cancelled".to_owned())
        });
        let session = FakeSession::default();
        let runtime = Runtime::new(
            responder,
            |_| Err("no configured side model".to_owned()),
            Options {
                persist: Some(session.hook()),
                ..options(btw::settings_path(&directory))
            },
        );
        let state = main_state(vec![user("main task")]);
        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "never mind")
            .expect("queue prompt");
        let worker_runtime = runtime.clone();
        let worker_state = state.clone();
        let id = created.thread.id.clone();
        let worker = thread::spawn(move || worker_runtime.run_next(&worker_state, id));
        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("responder should start");
        assert!(runtime.cancel(&created.thread).expect("cancel"));
        let outcome = worker
            .join()
            .expect("worker should not panic")
            .expect("runtime result")
            .expect("queued question");
        assert_eq!(outcome.status, DispatchStatus::Cancelled);
        assert!(matches!(
            runtime.thread(&created.thread),
            Err(RuntimeError::UnknownThread(_))
        ));
        assert!(session.events().is_empty());
        assert!(session.restore().threads.is_empty());

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn cancel_all_stops_running_requests_and_drops_queued_questions() {
        let directory = test_directory("cancel-all");
        let (started_sender, started_receiver) = mpsc::channel();
        let responder: agent::AssistantResponder = Arc::new(move |_, _, options| {
            started_sender.send(()).expect("notify request start");
            while !options.cancellation.is_cancelled() {
                thread::yield_now();
            }
            Err("cancelled".to_owned())
        });
        let runtime = runtime_without_configured_model(responder, btw::settings_path(&directory));
        let state = main_state(vec![user("main task")]);
        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "slow")
            .expect("queue prompt");
        runtime
            .enqueue_follow_up(&created.thread, "queued")
            .expect("queue follow-up");
        assert_eq!(runtime.cancel_all(), 0, "nothing is running yet");
        assert_eq!(
            runtime
                .queue_status(&created.thread)
                .expect("status")
                .queued,
            0,
            "queued questions are dropped even when nothing runs"
        );
        runtime
            .enqueue_prompt(&created.thread, "slow")
            .expect("queue prompt");
        runtime
            .enqueue_follow_up(&created.thread, "queued")
            .expect("queue follow-up");

        let worker_runtime = runtime.clone();
        let worker_state = state.clone();
        let id = created.thread.id.clone();
        let worker = thread::spawn(move || worker_runtime.run_next(&worker_state, id));
        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("responder should start");
        assert_eq!(runtime.cancel_all(), 1);
        let outcome = worker
            .join()
            .expect("worker should not panic")
            .expect("runtime result")
            .expect("queued question");
        assert_eq!(outcome.status, DispatchStatus::Cancelled);
        assert_eq!(outcome.queued, 0);
        assert!(
            runtime.thread(&created.thread).is_err(),
            "with its queue dropped, the cancelled first question leaves no thread"
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn replacing_threads_drops_a_late_answer_instead_of_saving_it_elsewhere() {
        let directory = test_directory("replace");
        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel::<()>();
        let release_receiver = Mutex::new(release_receiver);
        let responder: agent::AssistantResponder = Arc::new(move |_, _, _| {
            started_sender.send(()).expect("notify request start");
            // Ignores cancellation, like a provider that answers anyway.
            lock(&release_receiver)
                .recv_timeout(Duration::from_secs(5))
                .expect("release");
            Ok(assistant("late answer"))
        });
        let session = FakeSession::default();
        let runtime = Runtime::new(
            responder,
            |_| Err("no configured side model".to_owned()),
            Options {
                persist: Some(session.hook()),
                ..options(btw::settings_path(&directory))
            },
        );
        let state = main_state(vec![user("main task")]);
        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "slow question")
            .expect("queue prompt");
        let worker_runtime = runtime.clone();
        let worker_state = state.clone();
        let id = created.thread.id.clone();
        let worker = thread::spawn(move || worker_runtime.run_next(&worker_state, id));
        started_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("responder should start");

        // The other session has its own btw-1.
        let mut theirs = btw::Manager::new().new_thread("their context", llm::THINKING_OFF);
        theirs.turns.push(btw::Turn::answered(
            "their question",
            "their answer",
            assistant("their answer"),
        ));
        runtime.replace_threads(RestoredThreads {
            threads: vec![theirs.clone()],
            epoch: 3,
            warnings: Vec::new(),
        });
        release_sender.send(()).expect("release responder");
        let outcome = worker
            .join()
            .expect("worker should not panic")
            .expect("runtime result")
            .expect("queued question");
        assert_eq!(outcome.status, DispatchStatus::Cancelled);
        assert!(
            session.events().is_empty(),
            "nothing is saved for a detached request"
        );
        let kept = runtime.thread(&theirs.id).expect("replacement thread");
        assert_eq!(kept.turns.len(), 1);
        assert_eq!(kept.turns[0].answer, "their answer");

        // The replacement is usable at once, and saves under its own epoch.
        runtime
            .enqueue_follow_up(&theirs.id, "next")
            .expect("queue on replacement");
        release_sender.send(()).expect("release responder");
        let next = runtime
            .run_next(&state, &theirs.id)
            .expect("dispatch")
            .expect("question");
        assert!(matches!(next.status, DispatchStatus::Answered { .. }));
        assert!(matches!(
            session.events().as_slice(),
            [PersistEvent::Thread { epoch: 3, .. }]
        ));

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn detaching_keeps_threads_but_stops_work_started_before() {
        let directory = test_directory("detach");
        let responder: agent::AssistantResponder = Arc::new(|_, _, _| Ok(assistant("answer")));
        let runtime = runtime_without_configured_model(responder, btw::settings_path(&directory));
        let state = main_state(vec![user("main task")]);
        let created = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&created.thread, "first")
            .expect("queue prompt");
        runtime
            .run_next(&state, &created.thread)
            .expect("dispatch")
            .expect("question");
        runtime
            .enqueue_follow_up(&created.thread, "dropped")
            .expect("queue follow-up");
        runtime.detach();
        assert_eq!(
            runtime.list_threads().len(),
            1,
            "a failed switch keeps threads"
        );
        assert!(
            runtime
                .run_next(&state, &created.thread)
                .expect("dispatch")
                .is_none(),
            "questions queued before detaching are dropped"
        );

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn discarding_threads_records_an_epoch_that_hides_them_on_restore() {
        let directory = test_directory("discard");
        let responder: agent::AssistantResponder = Arc::new(|_, _, _| Ok(assistant("answer")));
        let session = FakeSession::default();
        let runtime = Runtime::new(
            Arc::clone(&responder),
            |_| Err("no configured side model".to_owned()),
            Options {
                persist: Some(session.hook()),
                ..options(btw::settings_path(&directory))
            },
        );
        let state = main_state(vec![user("main task")]);
        runtime.discard_threads();
        assert!(
            session.events().is_empty(),
            "with nothing started there is nothing to discard"
        );

        let old = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&old.thread, "old question")
            .expect("queue");
        runtime
            .run_next(&state, &old.thread)
            .expect("dispatch")
            .expect("question");
        runtime.discard_threads();
        assert!(runtime.list_threads().is_empty());
        assert!(matches!(
            session.events().last(),
            Some(PersistEvent::Discard { epoch: 1 })
        ));

        let new = runtime.create_thread(&state);
        assert_ne!(
            new.thread.id, old.thread.id,
            "IDs are not reused in-process"
        );
        runtime
            .enqueue_prompt(&new.thread, "new question")
            .expect("queue");
        runtime
            .run_next(&state, &new.thread)
            .expect("dispatch")
            .expect("question");

        let restored = session.restore();
        assert_eq!(restored.epoch, 1);
        assert_eq!(
            restored
                .threads
                .iter()
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>(),
            [new.thread.id.as_str()],
            "the discarded thread's entry is still on the path but ignored"
        );
        let reopened = Runtime::new(
            responder,
            |_| Err("no configured side model".to_owned()),
            Options {
                persist: Some(session.hook()),
                restored,
                ..options(btw::settings_path(&directory))
            },
        );
        let again = reopened.create_thread(&state);
        reopened
            .enqueue_prompt(&again.thread, "after reopening")
            .expect("queue");
        reopened
            .run_next(&state, &again.thread)
            .expect("dispatch")
            .expect("question");
        assert!(matches!(
            session.events().last(),
            Some(PersistEvent::Thread { epoch: 1, .. })
        ));

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn persisted_threads_restore_into_a_new_runtime_with_id_continuity() {
        let directory = test_directory("restore");
        let session = FakeSession::default();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let request_log = Arc::clone(&requests);
        let responder: agent::AssistantResponder = Arc::new(move |_, context, options| {
            lock(&request_log).push((context.clone(), options.session_id));
            Ok(assistant("answer"))
        });
        let runtime = Runtime::new(
            Arc::clone(&responder),
            |_| Err("no configured side model".to_owned()),
            Options {
                persist: Some(session.hook()),
                ..options(btw::settings_path(&directory))
            },
        );
        let state = main_state(vec![user("main task")]);
        let empty = runtime.create_thread(&state);
        let answered = runtime.create_thread(&state);
        runtime
            .enqueue_prompt(&answered.thread, "saved question")
            .expect("queue prompt");
        runtime
            .run_next(&state, &answered.thread)
            .expect("dispatch")
            .expect("prompt");
        let original = runtime.thread(&answered.thread).expect("thread");

        let restored = session.restore();
        assert!(restored.warnings.is_empty());
        let reopened = Runtime::new(
            responder,
            |_| Err("no configured side model".to_owned()),
            Options {
                restored,
                ..options(btw::settings_path(&directory))
            },
        );
        let summaries = reopened.list_threads();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, answered.thread.id);
        assert_eq!(summaries[0].questions, 1);
        assert!(
            reopened.thread(&empty.thread).is_err(),
            "a thread that never recorded a turn is not saved"
        );
        let resumed = reopened
            .resume_thread(&answered.thread)
            .expect("resume restored thread");
        assert_eq!(resumed.turns.len(), 1);
        assert_eq!(resumed.turns[0].question, "saved question");
        assert_eq!(resumed.turns[0].answer, "answer");
        assert_eq!(resumed.conversation_context, original.conversation_context);
        assert_eq!(resumed.thinking_level, original.thinking_level);
        assert_eq!(resumed.routing_id, original.routing_id);
        assert_eq!(reopened.create_thread(&state).thread.id, "btw-3");

        // A follow-up replays the restored text answer and keeps the
        // thread's routing id, so the provider sees one conversation.
        reopened
            .enqueue_follow_up(&answered.thread, "follow-up")
            .expect("queue follow-up");
        reopened
            .run_next(&state, &answered.thread)
            .expect("dispatch")
            .expect("follow-up");
        let requests = lock(&requests);
        assert_eq!(requests[0].1, requests[1].1);
        assert_eq!(requests[1].0.messages.len(), 3);
        assert_eq!(requests[1].0.messages[1].text_preview(), "answer");

        fs::remove_dir_all(directory).expect("remove test directory");
    }

    #[test]
    fn routing_ids_differ_between_threads_and_runtimes() {
        let directory = test_directory("routing");
        let session_ids = Arc::new(Mutex::new(Vec::new()));
        let session_log = Arc::clone(&session_ids);
        let responder: agent::AssistantResponder = Arc::new(move |_, _, options| {
            lock(&session_log).push(options.session_id);
            Ok(assistant("answer"))
        });
        let state = main_state(vec![user("main task")]);
        for _ in 0..2 {
            // Every process starts numbering at btw-1.
            let runtime = runtime_without_configured_model(
                Arc::clone(&responder),
                btw::settings_path(&directory),
            );
            let created = runtime.create_thread(&state);
            assert_eq!(created.thread.id, "btw-1");
            runtime
                .enqueue_prompt(&created.thread, "question")
                .expect("queue");
            runtime
                .run_next(&state, &created.thread)
                .expect("dispatch")
                .expect("question");
        }
        let session_ids = lock(&session_ids);
        assert_eq!(session_ids.len(), 2);
        assert_ne!(session_ids[0], session_ids[1]);
        assert!(session_ids.iter().all(|id| id.starts_with("test-side:")));
        assert!(!session_ids[0].ends_with("btw-1"));

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn legacy_snapshots_restore_and_newer_per_thread_entries_win() {
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let manager = btw::Manager::new();
        let first = manager.new_thread("context", llm::THINKING_OFF);
        manager
            .record_answered(&first, "legacy question", assistant("legacy answer"))
            .expect("record");
        let second = manager.new_thread("context", llm::THINKING_OFF);
        manager
            .record_answered(&second, "second question", assistant("second answer"))
            .expect("record");
        let unstarted = manager.new_thread("context", llm::THINKING_OFF);
        let mut legacy = manager.snapshot_threads();
        for thread in &mut legacy {
            thread.updated_at = base;
        }
        // The version-1 shape: every thread, full responses included.
        let snapshot = serde_json::json!({
            "version": 1,
            "threads": legacy
                .iter()
                .map(|thread| {
                    let mut value = serde_json::to_value(thread).expect("thread");
                    if let Some(turn) = thread.turns.first() {
                        value["turns"][0]["response"] =
                            serde_json::to_value(&turn.response).expect("response");
                    }
                    value
                })
                .collect::<Vec<_>>(),
        });

        let mut newer = manager.snapshot(&first).expect("first");
        newer.updated_at = base + Duration::from_secs(5);
        newer.turns.push(btw::Turn::answered(
            "newer question",
            "newer answer",
            assistant("newer answer"),
        ));
        let mut older = manager.snapshot(&second).expect("second");
        older.updated_at = base - Duration::from_secs(5);
        older.turns.clear();
        older
            .turns
            .push(btw::Turn::error("older question", "older"));

        let mut custom = BTreeMap::new();
        custom.insert(CUSTOM_TYPE.to_owned(), snapshot);
        for thread in [&newer, &older] {
            let (custom_type, payload) = PersistEvent::Thread {
                thread: thread.clone(),
                epoch: 0,
            }
            .encode()
            .expect("encode");
            custom.insert(custom_type, payload);
        }
        custom.insert(
            thread_custom_type("btw-99"),
            serde_json::json!({"version": 2, "thread": {"id": "btw-98"}}),
        );
        custom.insert("goshcoder.other".to_owned(), serde_json::json!({"x": 1}));

        let restored = restore_session_threads(custom.iter());
        let by_id = restored
            .threads
            .iter()
            .map(|thread| (thread.id.as_str(), thread))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(by_id.len(), 2, "the unstarted legacy thread is dropped");
        assert!(!by_id.contains_key(unstarted.id.as_str()));
        assert_eq!(by_id[first.id.as_str()].turns.len(), 2, "newer entry wins");
        assert_eq!(
            by_id[second.id.as_str()].turns[0].question,
            "second question",
            "an older per-thread entry does not replace the snapshot"
        );
        assert_eq!(
            by_id[second.id.as_str()].turns[0].response.content,
            assistant("second answer").content,
            "legacy responses are read back as saved"
        );
        assert_eq!(restored.warnings.len(), 1, "a mismatched entry is reported");
        assert!(restored.warnings[0].contains("btw-99"));

        custom.insert(
            CUSTOM_TYPE.to_owned(),
            serde_json::json!({"version": 99, "threads": []}),
        );
        let unsupported = restore_session_threads(custom.iter());
        assert!(
            unsupported
                .warnings
                .iter()
                .any(|warning| warning.contains("unsupported BTW payload version 99"))
        );
    }

    #[test]
    fn encoding_caps_turns_and_size_and_restoring_caps_threads() {
        let manager = btw::Manager::new();
        let thread = manager.new_thread("context", llm::THINKING_OFF);
        for index in 0..MAX_PERSISTED_TURNS + 25 {
            manager
                .record_answered(&thread, format!("turn {index}"), assistant("answer"))
                .expect("record");
        }
        let payload =
            encode_thread(&manager.snapshot(&thread).expect("thread"), 0).expect("encode");
        let turns = payload["thread"]["turns"].as_array().expect("turns");
        assert_eq!(turns.len(), MAX_PERSISTED_TURNS);
        assert_eq!(turns[0]["question"], "turn 25");

        let manager = btw::Manager::new();
        let thread = manager.new_thread("context", llm::THINKING_OFF);
        for index in 0..8 {
            manager
                .record_answered(
                    &thread,
                    format!("large {index}"),
                    assistant(&"y".repeat(64 << 10)),
                )
                .expect("record");
        }
        let payload =
            encode_thread(&manager.snapshot(&thread).expect("thread"), 0).expect("encode");
        assert!(serde_json::to_vec(&payload).expect("bytes").len() <= MAX_THREAD_PAYLOAD_BYTES);
        let turns = payload["thread"]["turns"].as_array().expect("turns");
        assert!(!turns.is_empty() && turns.len() < 8);
        assert_eq!(
            turns.last().expect("newest")["question"],
            "large 7",
            "the oldest turns are dropped first"
        );

        let manager = btw::Manager::new();
        let thread = manager.new_thread("context", llm::THINKING_OFF);
        manager
            .record_answered(&thread, "huge", assistant(&"z".repeat(300 << 10)))
            .expect("record");
        let error = encode_thread(&manager.snapshot(&thread).expect("thread"), 0)
            .expect_err("one oversized turn cannot be saved");
        assert!(error.contains("larger than 256 KiB"));

        let manager = btw::Manager::new();
        let mut custom = BTreeMap::new();
        for index in 0..MAX_PERSISTED_THREADS + 10 {
            let thread = manager.new_thread("context", llm::THINKING_OFF);
            manager
                .record_answered(&thread, format!("question {index}"), assistant("answer"))
                .expect("record");
            let mut thread = manager.snapshot(&thread).expect("thread");
            thread.updated_at = SystemTime::UNIX_EPOCH + Duration::from_secs(index as u64);
            let (custom_type, payload) = PersistEvent::Thread { thread, epoch: 0 }
                .encode()
                .expect("encode");
            custom.insert(custom_type, payload);
        }
        let restored = restore_session_threads(custom.iter());
        assert_eq!(restored.threads.len(), MAX_PERSISTED_THREADS);
        assert_eq!(
            restored.threads[0].id,
            format!("btw-{}", MAX_PERSISTED_THREADS + 10)
        );
        assert_eq!(restored.threads[MAX_PERSISTED_THREADS - 1].id, "btw-11");
    }
}
