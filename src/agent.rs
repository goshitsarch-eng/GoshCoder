//! Core coding-agent loop.
//!
//! The runtime owns the durable conversation state, queue semantics, tool
//! execution, cancellation, and lifecycle events independently of a provider
//! protocol or terminal frontend. Provider adapters can therefore stream into
//! the same state machine without coupling Ratatui to HTTP details.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Number, Value};

use crate::{llm, stream};

pub type Result<T> = std::result::Result<T, AgentError>;

/// Per-`(provider, model, api)` usage increment collected from assistant messages.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssistantModelUsageDelta {
    pub provider: String,
    pub model: String,
    pub api: String,
    pub auth_mechanism: Option<crate::catalog::AuthMechanism>,
    pub calls: u32,
    /// R7-19: Count of positive terminal completions for THIS exact `(provider, model, api, auth)`.
    pub succeeded_calls: u32,
    /// R7-19: Count of failed/aborted assistant messages for THIS exact target in the interval.
    pub failed_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub unknown_cost_calls: u32,
}

/// R22-P1-03: Single-lock mutually consistent transcript + usage + sequence snapshot returned
/// by [`Agent::executor_accounting_snapshot_since`] so `observe_turn_usage_from_agent` and
/// `try_flush_executor_usage` NEVER combine inconsistent reads across separate lock acquisitions.
/// R23-P0-05: Full identity of a positively sequenced assistant reply in the transcript,
/// captured atomically under `AgentInner.state` alongside session ID and message deltas.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SequencedExecutorReplyIdentity {
    pub journal_seq: u64,
    pub attempt_id: Option<String>,
    pub provider: String,
    pub model: String,
}

/// R38-P1-06: Individual unsequenced fallback assistant reply captured atomically under
/// `AgentInner.state` so Auto Mode settles exact per-attempt IDs & canonical billing digests,
/// deduplicates repeated same-batch attempt IDs, and fails closed on conflicting payloads.
#[derive(Clone, Debug)]
pub struct FallbackExecutorMessage {
    pub attempt_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub api: String,
    pub auth_mechanism: Option<crate::catalog::AuthMechanism>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub unknown_cost: bool,
}

#[derive(Clone, Debug)]
pub struct ExecutorAccountingAgentSnapshot {
    pub session_id: String,
    pub generation: u64,
    pub total_msgs: usize,
    pub model: llm::Model,
    pub required_auth: Option<crate::catalog::AuthMechanism>,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub cost_usd: f64,
    pub last_failed: bool,
    pub last_text: String,
    /// Untagged fallback model deltas (excluding positively sequenced replies and `excluded_attempt_ids`).
    pub fallback_model_deltas: Vec<AssistantModelUsageDelta>,
    /// R37-P1-08: Exact trimmed `accounting_attempt_id`s of any unsequenced assistant replies
    /// aggregated into `fallback_model_deltas` so concurrent journal appends between Read 1 and
    /// Read 2 are detected immediately and NEVER double-charged!
    pub fallback_attempt_ids: BTreeSet<String>,
    /// R38-P1-06: Individual unsequenced fallback messages (including per-message `attempt_id`)
    /// so Auto Mode can settle durable per-attempt identities & canonical billing digests in the
    /// same atomic state publication as budget counters and message watermark!
    pub fallback_messages: Vec<FallbackExecutorMessage>,
    /// R39-P1-08: Unsequenced transcript messages whose `attempt_id` was in `excluded_attempt_ids`
    /// so Auto Mode STILL validates their canonical billing digest against committed digests and
    /// fails closed on conflicting transcript replays (`$9.99` vs `$1.25`) instead of silently
    /// skipping them before digest validation!
    pub excluded_fallback_messages: Vec<FallbackExecutorMessage>,
    /// All assistant model deltas in `start_index..total_msgs` (used strictly for provider recovery signals).
    pub recovery_model_deltas: Vec<AssistantModelUsageDelta>,
    /// Every positively sequenced assistant reply `(journal_seq, attempt_id, provider, model)` in `start_index..total_msgs`.
    pub sequenced_replies: Vec<SequencedExecutorReplyIdentity>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentError {
    Busy,
    EmptyTranscript,
    CannotContinue(String),
    ResetWhileRunning,
    CompactWhileRunning,
    /// The transcript changed between the caller's snapshot and its compaction.
    StaleSnapshot {
        expected: usize,
        actual: usize,
    },
    /// Engine-level final executor-send authorization boundary blocked this turn (R9-01, R10-08).
    AuthorizationBlocked(String),
}

impl fmt::Display for AgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str(
                "agent is already processing a prompt; use steering or follow-up messages, or wait for completion",
            ),
            Self::EmptyTranscript => formatter.write_str("no messages to continue from"),
            Self::CannotContinue(role) => {
                write!(formatter, "cannot continue from message role: {role}")
            }
            Self::ResetWhileRunning => {
                formatter.write_str("agent is already processing; wait for completion before resetting")
            }
            Self::CompactWhileRunning => {
                formatter.write_str("agent is already processing; wait for completion before compacting")
            }
            Self::StaleSnapshot { expected, actual } => write!(
                formatter,
                "the transcript changed while compaction was being prepared (expected {expected} messages, found {actual})"
            ),
            Self::AuthorizationBlocked(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for AgentError {}

/// Cooperative cancellation shared by a running provider request and its
/// active tools.
#[derive(Clone, Default)]
pub struct CancellationToken(Arc<CancellationState>);

#[derive(Default)]
struct CancellationState {
    cancelled: AtomicBool,
    watchers: Mutex<CancellationWatchers>,
}

#[derive(Default)]
struct CancellationWatchers {
    next: u64,
    waiting: BTreeMap<u64, Box<dyn FnOnce() + Send>>,
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("CancellationToken")
            .field(&self.is_cancelled())
            .finish()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        // Taken out before they run, so a watcher may use the token.
        let waiting = std::mem::take(&mut lock(&self.0.watchers).waiting);
        for (_, wake) in waiting {
            wake();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// Runs `wake` once when the token is cancelled, on the cancelling
    /// thread, or at once when it already is: for a caller that blocks on a
    /// channel or a condition variable and must not look at the token in a
    /// loop. Dropping the returned watch withdraws `wake`.
    #[must_use = "the watch withdraws its callback when dropped"]
    pub fn on_cancel(&self, wake: impl FnOnce() + Send + 'static) -> CancellationWatch {
        let mut watchers = lock(&self.0.watchers);
        // Read under the lock `cancel` takes after setting the flag: a
        // cancellation either is seen here or finds the watcher registered.
        if self.is_cancelled() {
            drop(watchers);
            wake();
            return CancellationWatch(None);
        }
        let id = watchers.next;
        watchers.next += 1;
        watchers.waiting.insert(id, Box::new(wake));
        CancellationWatch(Some((Arc::downgrade(&self.0), id)))
    }
}

/// A callback registered with [`CancellationToken::on_cancel`], for as long
/// as this is kept.
pub struct CancellationWatch(Option<(Weak<CancellationState>, u64)>);

impl Drop for CancellationWatch {
    fn drop(&mut self) {
        if let Some((state, id)) = self.0.take()
            && let Some(state) = state.upgrade()
        {
            // R23-P1-01: Extract removed callback into a local before dropping it OUTSIDE
            // `state.watchers` so a destructor capturing another watch NEVER self-deadlocks!
            let removed = lock(&state.watchers).waiting.remove(&id);
            drop(removed);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

#[derive(Clone, Debug, Default)]
pub struct ToolResult {
    pub content: Vec<llm::ContentBlock>,
    pub details: Option<Value>,
    pub usage: Option<llm::Usage>,
    pub added_tool_names: Vec<String>,
    pub terminate: bool,
}

impl ToolResult {
    pub fn text(value: impl Into<String>) -> Self {
        Self {
            content: vec![llm::ContentBlock::text(value)],
            ..Self::default()
        }
    }
}

pub type ToolUpdate = Arc<dyn Fn(ToolResult) + Send + Sync + 'static>;
pub type ToolExecutor = Arc<
    dyn Fn(
            CancellationToken,
            String,
            BTreeMap<String, Value>,
            ToolUpdate,
        ) -> std::result::Result<ToolResult, String>
        + Send
        + Sync
        + 'static,
>;
pub type ToolArgumentPreparation =
    Arc<dyn Fn(BTreeMap<String, Value>) -> BTreeMap<String, Value> + Send + Sync + 'static>;

/// A model-facing tool definition with a schema and an executable handler.
#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub label: String,
    pub description: String,
    pub parameters: Value,
    pub prepare_arguments: Option<ToolArgumentPreparation>,
    pub execute: ToolExecutor,
    pub execution_mode: Option<ToolExecutionMode>,
}

impl fmt::Debug for Tool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Tool")
            .field("name", &self.name)
            .field("label", &self.label)
            .field("description", &self.description)
            .field("parameters", &self.parameters)
            .field("execution_mode", &self.execution_mode)
            .finish_non_exhaustive()
    }
}

impl Tool {
    pub fn new(
        name: impl Into<String>,
        label: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        execute: impl Fn(
            CancellationToken,
            String,
            BTreeMap<String, Value>,
            ToolUpdate,
        ) -> std::result::Result<ToolResult, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            label: label.into(),
            description: description.into(),
            parameters,
            prepare_arguments: None,
            execute: Arc::new(execute),
            execution_mode: None,
        }
    }

    pub fn llm_tool(&self) -> llm::Tool {
        llm::Tool {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            constrained_sampling: None,
        }
    }
}

/// Receives normalized provider events as they arrive.
pub type AssistantEventListener =
    Arc<dyn Fn(stream::AssistantMessageEvent) + Send + Sync + 'static>;

/// Controls whether a provider may retain a prompt for follow-up turns.
///
/// `Short` is the common provider default. Providers that do not offer prompt
/// caching ignore this setting.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CacheRetention {
    None,
    #[default]
    Short,
    Long,
}

/// The environment variables that choose long retention when a request does
/// not name one. `PI_CACHE_RETENTION` is pi's; `GOSHCODER_CACHE_RETENTION` is
/// GoshCoder's alias for it and is read first.
pub const CACHE_RETENTION_ENVIRONMENT: [&str; 2] =
    ["GOSHCODER_CACHE_RETENTION", "PI_CACHE_RETENTION"];

/// pi's `resolveCacheRetention`, shared by every protocol: an explicit choice
/// wins, otherwise `long` from the environment (`lookup` sees the provider's
/// resolved environment before the process one), otherwise `short`. As in pi,
/// only `long` is read from the environment; `none` is a per-request choice.
pub fn resolve_cache_retention(
    explicit: Option<CacheRetention>,
    lookup: impl Fn(&str) -> Option<String>,
) -> CacheRetention {
    if let Some(explicit) = explicit {
        return explicit;
    }
    let long = CACHE_RETENTION_ENVIRONMENT
        .iter()
        .any(|name| lookup(name).is_some_and(|value| value.trim().eq_ignore_ascii_case("long")));
    if long {
        CacheRetention::Long
    } else {
        CacheRetention::Short
    }
}

/// Per-request provider inputs that are not encoded in the transcript.
#[derive(Clone)]
pub struct RequestOptions {
    pub cancellation: CancellationToken,
    pub thinking_level: llm::ThinkingLevel,
    pub thinking_budgets: Option<llm::ThinkingBudgets>,
    /// Optional runtime override for a provider's response temperature.
    pub temperature: Option<f64>,
    /// Optional runtime override for the model's default response limit.
    pub max_tokens: Option<u64>,
    /// Optional provider-native tool-choice value.
    ///
    /// Protocol adapters validate or ignore values that their wire format does
    /// not support.
    pub tool_choice: Option<Value>,
    /// `None` leaves the choice to [`resolve_cache_retention`], which every
    /// protocol adapter applies with its provider environment.
    pub cache_retention: Option<CacheRetention>,
    pub session_id: String,
    /// Streaming responders call this for each normalized provider event.
    /// Responders that only return a completed message can leave it unused.
    pub assistant_event_listener: Option<AssistantEventListener>,
    /// The credential source this request must be sent with. A responder
    /// that resolves credentials itself refuses the request rather than use
    /// another; `None` takes whatever the provider resolves to.
    pub required_auth: Option<crate::catalog::AuthMechanism>,
    /// Reports whether the user has queued a message while a request is in
    /// progress, so a bridge waiting on a background command can end the wait
    /// and let the loop deliver the message at once.
    pub has_steering: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl fmt::Debug for RequestOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestOptions")
            .field("cancellation", &self.cancellation)
            .field("thinking_level", &self.thinking_level)
            .field("thinking_budgets", &self.thinking_budgets)
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("tool_choice", &self.tool_choice)
            .field("cache_retention", &self.cache_retention)
            .field("session_id", &self.session_id)
            .field(
                "has_assistant_event_listener",
                &self.assistant_event_listener.is_some(),
            )
            .field("required_auth", &self.required_auth)
            .field("has_steering", &self.has_steering.is_some())
            .finish()
    }
}

pub type AssistantResponder = Arc<
    dyn Fn(
            &llm::Model,
            &llm::Context,
            RequestOptions,
        ) -> std::result::Result<llm::AssistantMessage, String>
        + Send
        + Sync
        + 'static,
>;

/// The turn a loop has just finished, offered to
/// [`AgentOptions::prepare_next_turn`] before the following turn starts.
#[derive(Clone, Copy, Debug)]
pub struct CompletedTurn<'a> {
    pub message: &'a llm::AssistantMessage,
    pub tool_results: &'a [llm::Message],
    /// Every message the current run has produced so far.
    pub new_messages: &'a [llm::Message],
}

/// Runs on the loop thread between turns, mirroring pi's `prepareNextTurn`.
/// Installed with [`Agent::set_prepare_next_turn`].
///
/// The loop reads the agent's state afresh for each request, so the hook
/// adjusts the next turn by calling back into the agent: it may compact the
/// transcript, switch the model, or change the thinking level. It is not
/// invoked after the final turn of a run.
pub type PrepareNextTurn = Arc<dyn Fn(&Agent, &CompletedTurn<'_>) + Send + Sync + 'static>;

/// Runs on the loop thread before each model request, before the request's
/// tools and transcript are read: what it registers with [`Agent::set_tools`]
/// is offered in that request. It is given the model the request goes to and
/// the run's cancellation, may block (tools that are still being fetched),
/// and must return when the run is cancelled. Installed with
/// [`Agent::set_before_request`].
pub type BeforeRequest = Arc<dyn Fn(&llm::Model, &CancellationToken) + Send + Sync + 'static>;

/// Optional predicate consulted before draining queued follow-ups at the end
/// of a turn. When it returns `true` and steering is empty, the loop stops
/// cleanly without draining `follow_ups` so the caller (e.g. Auto Mode) can
/// inspect checkpoints and execute transactional transitions while the agent
/// is completely idle.
pub type YieldBeforeFollowUp = Arc<dyn Fn(&Agent) -> bool + Send + Sync + 'static>;

/// Opaque authorization binding returned by [`BeforeExecutorSend`] and verified
/// immediately before provider request admission by [`BeforeProviderRequest`] (R10-01 Round 15/17).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ValidatedSendBinding {
    /// Canonical fingerprint of the validated mission ID, authorization revision,
    /// config generation, scope policy digest, session ID, and active seed binding.
    pub auth_fingerprint: String,
    /// Canonical fingerprint of the validated logical turn's user messages (originating + trailing).
    pub trailing_users_digest: String,
    /// Exact `(transcript_index, user_message_digest)` entries validated under `auth_fingerprint`
    /// so unchanged logical-turn prefixes avoid redundant Jev calls while ANY steering or
    /// authorization change deterministically revalidates every unvalidated prompt (R10-01 Round 17).
    pub validated_user_entries: Vec<(usize, String)>,
}

/// Batch passed to the engine-level final executor-send guard distinguishing pre-existing
/// unanswered trailing user messages (with their immutable transcript indices and session ID)
/// from newly supplied messages (`prompt`, `prompt_messages`, steering, follow-ups) (R10-01).
#[derive(Clone, Debug, Default)]
pub struct PendingSendBatch {
    pub session_id: String,
    pub existing_trailing_users: Vec<(usize, llm::Message)>,
    /// R10-01 (Round 16/17): Earlier User message(s) belonging to the active in-progress
    /// logical tool-call turn BEFORE `existing_trailing_users`, collected ALWAYS (even when
    /// interleaved steering messages follow a tool result!) so steering can NEVER conceal an
    /// unauthorized originating prompt.
    pub originating_turn_users: Vec<(usize, llm::Message)>,
    pub new_messages: Vec<llm::Message>,
    /// Transcript length immediately before appending `new_messages`, used to compute exact
    /// post-append indices for `ValidatedSendBinding::validated_user_entries` (R10-01 Round 17).
    pub pre_append_len: usize,
    /// Prior validated authorization binding from the start of this run or previous
    /// turn iteration so mid-run authorization changes trigger immediate revalidation (R10-01).
    pub prior_validated: Option<ValidatedSendBinding>,
}

impl PendingSendBatch {
    pub fn new_only(session_id: String, new_messages: Vec<llm::Message>) -> Self {
        Self {
            session_id,
            existing_trailing_users: Vec::new(),
            originating_turn_users: Vec::new(),
            new_messages,
            pre_append_len: 0,
            prior_validated: None,
        }
    }
}

/// Computes a deterministic, injective SHA-256 fingerprint for one user message using
/// canonical length-prefixed framing across `dispatch_id`, `extra_user_guidance`, and ALL
/// provider-visible content blocks (text, images, thinking, tool calls) so neither non-text
/// attachments nor field-boundary collisions can EVER bypass authorization (R10-01, R22-P1-02, R23-P1-12).
pub fn single_user_message_digest(msg: &llm::Message) -> String {
    fn push_lp(buf: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
        buf.push(tag);
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    let mut raw = Vec::new();
    if let llm::Message::User(u) = msg {
        raw.push(b'U');
        match u.dispatch_id.as_deref() {
            Some(did) => push_lp(&mut raw, b'D', did.as_bytes()),
            None => raw.push(b'd'),
        }
        match u.extra_user_guidance.as_deref() {
            Some(extra) => push_lp(&mut raw, b'G', extra.as_bytes()),
            None => raw.push(b'g'),
        }
        match &u.content {
            llm::UserContent::Text(t) => push_lp(&mut raw, b'T', t.as_bytes()),
            llm::UserContent::Blocks(blocks) => {
                raw.push(b'B');
                raw.extend_from_slice(&(blocks.len() as u64).to_le_bytes());
                for b in blocks {
                    match b {
                        llm::ContentBlock::Text(t) => push_lp(&mut raw, b't', t.text.as_bytes()),
                        other => {
                            let serialized = serde_json::to_string(other)
                                .unwrap_or_else(|_| format!("{other:?}"));
                            push_lp(&mut raw, b'x', serialized.as_bytes());
                        }
                    }
                }
            }
        }
    } else {
        raw.push(b'O');
    }
    crate::presets::sha256_bytes_hex(&raw)
}

/// Computes a deterministic, injective SHA-256 fingerprint over `(session_id, logical_turn_users)`
/// using canonical length-prefixed framing so provider request admission verifies the exact
/// logical-turn user prompts validated by [`BeforeExecutorSend`] (R10-01, R23-P1-12).
pub fn trailing_users_digest(session_id: &str, trailing: &[(usize, llm::Message)]) -> String {
    let mut raw = Vec::new();
    raw.push(b'S');
    raw.extend_from_slice(&(session_id.len() as u64).to_le_bytes());
    raw.extend_from_slice(session_id.as_bytes());
    raw.extend_from_slice(&(trailing.len() as u64).to_le_bytes());
    for (idx, msg) in trailing {
        raw.extend_from_slice(&(*idx as u64).to_le_bytes());
        let d = single_user_message_digest(msg);
        raw.extend_from_slice(&(d.len() as u64).to_le_bytes());
        raw.extend_from_slice(d.as_bytes());
    }
    crate::presets::sha256_bytes_hex(&raw)
}

/// Final engine-level guard invoked immediately before recording pending user
/// messages and calling the executor assistant (covering prompts, streaming
/// steering, `/steer`, `/followup`, and queued follow-up drains; R9-01, R10-01).
pub type BeforeExecutorSend = Arc<
    dyn Fn(
            &PendingSendBatch,
            &CancellationToken,
        ) -> std::result::Result<ValidatedSendBinding, String>
        + Send
        + Sync
        + 'static,
>;

/// RAII executor provider-request budget lease held across each individual `request_assistant`
/// send (including post-tool continuations inside one turn; R11-02). Calling `settle` moves
/// the request atomically into unsettled expenditure BEFORE the in-flight slot is released.
#[allow(clippy::type_complexity)]
pub struct ExecutorRequestLease {
    attempt_id: Option<String>,
    finish: Option<
        Box<dyn FnOnce(Option<&llm::Usage>) -> std::result::Result<Option<u64>, String> + Send>,
    >,
}

impl ExecutorRequestLease {
    pub fn new(
        finish: impl FnOnce(Option<&llm::Usage>) -> std::result::Result<Option<u64>, String>
        + Send
        + 'static,
    ) -> Self {
        Self {
            attempt_id: None,
            finish: Some(Box::new(finish)),
        }
    }

    pub fn new_with_attempt_id(
        attempt_id: String,
        finish: impl FnOnce(Option<&llm::Usage>) -> std::result::Result<Option<u64>, String>
        + Send
        + 'static,
    ) -> Self {
        Self {
            attempt_id: Some(attempt_id),
            finish: Some(Box::new(finish)),
        }
    }

    pub fn attempt_id(&self) -> Option<&str> {
        self.attempt_id.as_deref()
    }

    pub fn noop() -> Self {
        Self {
            attempt_id: None,
            finish: None,
        }
    }

    pub fn settle(mut self, usage: &llm::Usage) -> std::result::Result<Option<u64>, String> {
        if let Some(finish) = self.finish.take() {
            finish(Some(usage))
        } else {
            Ok(None)
        }
    }
}

impl Drop for ExecutorRequestLease {
    fn drop(&mut self) {
        if let Some(finish) = self.finish.take() {
            let _ = finish(None);
        }
    }
}

/// Optional per-provider-request admission & budget gate invoked immediately before EVERY
/// `request_assistant` call (initial prompt AND every post-tool continuation; R10-01, R11-02).
/// Receives the validated send binding and snapshotted session ID so any concurrent mission
/// scope/policy change between `before_executor_send` and provider dispatch is rejected!
pub type BeforeProviderRequest = Arc<
    dyn Fn(
            &llm::Model,
            Option<crate::catalog::AuthMechanism>,
            Option<&ValidatedSendBinding>,
            &str,
            &CancellationToken,
        ) -> std::result::Result<ExecutorRequestLease, String>
        + Send
        + Sync
        + 'static,
>;

#[derive(Clone)]
pub struct InitialState {
    pub system_prompt: String,
    pub model: llm::Model,
    pub thinking_level: llm::ThinkingLevel,
    pub tools: Vec<Tool>,
    pub messages: Vec<llm::Message>,
    /// Metadata for the compaction marker at the start of `messages`.
    pub compactions: Vec<CompactionInfo>,
}

impl Default for InitialState {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            model: llm::Model::default(),
            thinking_level: llm::THINKING_OFF.to_owned(),
            tools: Vec::new(),
            messages: Vec::new(),
            compactions: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct AgentOptions {
    pub initial_state: InitialState,
    pub responder: Option<AssistantResponder>,
    pub steering_mode: QueueMode,
    pub follow_up_mode: QueueMode,
    pub tool_execution: ToolExecutionMode,
    pub session_id: String,
    /// Prompt-cache retention for every request this agent makes; `None`
    /// defers to the environment (see [`resolve_cache_retention`]).
    pub cache_retention: Option<CacheRetention>,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            initial_state: InitialState::default(),
            responder: None,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            tool_execution: ToolExecutionMode::Parallel,
            session_id: String::new(),
            cache_retention: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct State {
    pub system_prompt: String,
    pub model: llm::Model,
    pub thinking_level: llm::ThinkingLevel,
    pub tools: Vec<Tool>,
    pub messages: Vec<llm::Message>,
    /// Persisted context-compaction metadata for the visible marker.
    pub compactions: Vec<CompactionInfo>,
    pub is_streaming: bool,
    pub streaming_message: Option<llm::Message>,
    pub pending_tool_calls: Vec<String>,
    pub error_message: String,
}

/// The agent's state as one caller last saw it, kept so that the next look
/// copies only what is new. See [`Agent::refresh`].
#[derive(Debug, Default)]
pub struct Snapshot {
    state: Option<State>,
    /// Which message list `state` holds the start of: it changes whenever
    /// the agent's list is replaced, cut or cleared rather than added to.
    generation: u64,
}

impl Snapshot {
    /// The state, once [`Agent::refresh`] has filled it in.
    pub fn state(&self) -> Option<&State> {
        self.state.as_ref()
    }

    /// Names the finished messages held: equal keys mean the same messages,
    /// so anything worked out from them alone need not be worked out again.
    pub fn messages_key(&self) -> (u64, usize) {
        (
            self.generation,
            self.state.as_ref().map_or(0, |state| state.messages.len()),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventKind {
    AgentStart,
    AgentEnd,
    TurnStart,
    TurnEnd,
    MessageStart,
    MessageUpdate,
    MessageEnd,
    ToolExecutionStart,
    ToolExecutionUpdate,
    ToolExecutionEnd,
    ModelChange,
    ThinkingLevelChange,
    ContextCompacted,
    TranscriptReset,
    /// [`Agent::omit_last_assistant`] took `message` out of the context.
    ContextOmitted,
}

/// Metadata carried with a durable transcript compaction event.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionInfo {
    pub summary: String,
    pub tokens_before: u64,
    pub cost_before: f64,
    pub retained_messages: usize,
    pub timestamp: i64,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub kind: EventKind,
    /// The message a lifecycle event concerns.
    ///
    /// Streamed assistant notifications (a `MessageStart` raised by a stream
    /// and every `MessageUpdate`) leave this empty: their current snapshot is
    /// `assistant_event.partial`, shared with the provider rather than copied
    /// for every delta.
    pub message: Option<llm::Message>,
    /// The normalized provider event underlying a streamed assistant update.
    /// Present only for streamed message lifecycle notifications.
    pub assistant_event: Option<stream::AssistantMessageEvent>,
    /// Whether a completed assistant message was delivered incrementally.
    pub assistant_was_streamed: bool,
    pub messages: Vec<llm::Message>,
    pub kept: Vec<llm::Message>,
    pub compaction: Option<CompactionInfo>,
    pub tool_call_id: String,
    pub tool_name: String,
    pub arguments: BTreeMap<String, Value>,
    pub result: Option<ToolResult>,
    pub is_error: bool,
    pub provider: String,
    pub model_id: String,
    pub thinking_level: String,
    pub reason: String,
    /// R29-P1-04: Originating session ID stamped when the event was created/emitted so
    /// deferred delivery can NEVER append session A's log entries into a later session B!
    pub session_id: String,
    /// R31-P1-04: True once the event's originating `session_id` was explicitly captured at
    /// mutation/creation time (including an explicitly empty `""` origin!) so `Agent::emit()`
    /// NEVER overwrites an empty origin with a later attached session ID!
    pub(crate) session_id_captured: bool,
    /// R29-P1-04: Set to `true` when Stage 7 already durably recorded this compaction into
    /// the originating session JSONL while holding `LifecycleTransitionGuard`, preventing
    /// duplicate JSONL writes during post-release listener delivery.
    pub(crate) recorded_in_session_log: bool,
}

impl Event {
    fn kind(kind: EventKind) -> Self {
        Self {
            kind,
            message: None,
            assistant_event: None,
            assistant_was_streamed: false,
            messages: Vec::new(),
            kept: Vec::new(),
            compaction: None,
            tool_call_id: String::new(),
            tool_name: String::new(),
            arguments: BTreeMap::new(),
            result: None,
            is_error: false,
            provider: String::new(),
            model_id: String::new(),
            thinking_level: String::new(),
            reason: String::new(),
            session_id: String::new(),
            session_id_captured: false,
            recorded_in_session_log: false,
        }
    }
}

/// Observes lifecycle events. One event is built per emission and shared by
/// every listener, so a listener that needs to keep an event clones it.
pub type Listener = Arc<dyn Fn(&Event) + Send + Sync + 'static>;

/// Keeps a listener registered for its lifetime.
pub struct Subscription {
    agent: Weak<AgentInner>,
    id: usize,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(agent) = self.agent.upgrade() {
            // R23-P1-01: Drop removed listener strictly OUTSIDE `agent.listeners` so a
            // listener owning another `Subscription` can NEVER self-deadlock on drop!
            let removed = lock(&agent.listeners).remove(&self.id);
            drop(removed);
        }
    }
}

#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

/// A non-owning queue handle for extensions that schedule a follow-up turn.
///
/// Tool executors are retained by an agent's tool list, so an extension must
/// not capture an [`Agent`] strongly merely to queue work: that would create
/// an `Agent → Tool → Queue → Agent` reference cycle.
#[derive(Clone)]
pub struct WeakFollowUpQueue {
    inner: Weak<AgentInner>,
}

impl WeakFollowUpQueue {
    /// Queues a message while the owning agent is still alive.
    ///
    /// Dropping an extension after its session has closed is intentionally a
    /// harmless no-op rather than a panic from a stale tool closure.
    pub fn follow_up(&self, message: llm::Message) {
        if let Some(agent) = self.inner.upgrade() {
            lock(&agent.state).follow_ups.push(message);
        }
    }

    /// Reports whether the live agent has pending steering or follow-up work.
    #[must_use]
    pub fn has_queued_messages(&self) -> bool {
        self.inner.upgrade().is_some_and(|agent| {
            let state = lock(&agent.state);
            !state.steering.is_empty() || !state.follow_ups.is_empty()
        })
    }

    /// The model the live agent is on, for an extension that behaves
    /// differently for a model that runs its own tools.
    #[must_use]
    pub fn model(&self) -> Option<llm::Model> {
        self.inner
            .upgrade()
            .map(|agent| lock(&agent.state).model.clone())
    }

    /// The token [`Agent::abort`] cancels for the run in progress
    /// ([`Agent::run_cancellation`]), for an extension that does something
    /// slow of its own while the run is open: a review at the end of a turn
    /// must stop when the user stops the run. With no agent or nothing
    /// running it is a token nothing will cancel.
    #[must_use]
    pub fn run_cancellation(&self) -> CancellationToken {
        self.inner
            .upgrade()
            .and_then(|agent| lock(&agent.state).cancellation.clone())
            .unwrap_or_default()
    }
}

struct AgentInner {
    state: Mutex<InnerState>,
    /// Bumped by every [`Agent::abort`].
    aborts: AtomicU64,
    idle: Condvar,
    listeners: Mutex<BTreeMap<usize, Listener>>,
    next_listener_id: AtomicUsize,
    /// A broken listener panics on every event; reporting it once keeps a
    /// terminal frontend readable.
    listener_panic_reported: AtomicBool,
    responder: AssistantResponder,
    prepare_next_turn: Mutex<Option<PrepareNextTurn>>,
    before_request: Mutex<Option<BeforeRequest>>,
    before_executor_send: Mutex<Option<BeforeExecutorSend>>,
    before_provider_request: Mutex<Option<BeforeProviderRequest>>,
    yield_before_follow_up: Mutex<Option<YieldBeforeFollowUp>>,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
    tool_execution: ToolExecutionMode,
    /// The session requests belong to. It follows the session file the agent
    /// is attached to, so a switch moves prompt-cache keys and session
    /// headers along with it.
    session_id: SessionId,
    cache_retention: Option<CacheRetention>,
    /// Tool families run outside this process; see
    /// [`Agent::set_external_tools`].
    external_tools: Mutex<Vec<Tool>>,
    /// Unified live activity tracker for executor & compaction states.
    activity: Mutex<Option<crate::activity::ActivityTracker>>,
    /// R28-P1-01 + R28-P1-04 + R29-P1-04 + R30-P1-04: Per-thread event-deferral state tracking
    /// active guard ownership AND chronological buffered events so nested, out-of-order, and
    /// mixed commit/discard deferral guards isolate uncommitted rollback events while preserving
    /// independent committed frames in exact chronological order.
    event_deferrals: Mutex<std::collections::HashMap<ThreadId, ThreadDeferState>>,
    next_defer_guard_id: AtomicU64,
    /// R37-P0-06: Leaf-only publication lock and monotonic trust/base-prompt generation shared
    /// across Advisor, Ralph, and Planner prompt writers so stale pre-revocation snapshots can
    /// NEVER overwrite a newer trust revocation!
    prompt_publish_lock: Mutex<()>,
    prompt_trust_generation: AtomicU64,
}

#[derive(Default)]
struct ThreadDeferState {
    active_guards: Vec<u64>,
    entries: Vec<DeferredEntry>,
    /// R31-P1-04: True while this thread is draining committed deferred events to listeners so
    /// any reentrant `Agent::emit()` (or nested guard flush) appends behind the remaining batch
    /// instead of overtaking buffered events out of chronological FIFO order.
    flushing: bool,
    flush_queue: std::collections::VecDeque<Event>,
}

struct DeferredEntry {
    /// `Some(guard_id)` while the owning guard is still active/uncommitted; `None` once committed.
    owner_guard_id: Option<u64>,
    event: Event,
}

/// R31-P1-04: Ensures `ThreadDeferState.flushing` is ALWAYS cleared (and empty entries reclaimed)
/// when `drain_thread_flush_queue` exits normally or via unwind.
struct FlushQueueCleanupGuard {
    inner: Arc<AgentInner>,
    thread_id: ThreadId,
}

impl Drop for FlushQueueCleanupGuard {
    fn drop(&mut self) {
        let mut map = lock(&self.inner.event_deferrals);
        let mut remove_entry = false;
        if let Some(state) = map.get_mut(&self.thread_id) {
            state.flushing = false;
            if state.active_guards.is_empty()
                && state.entries.is_empty()
                && state.flush_queue.is_empty()
            {
                remove_entry = true;
            }
        }
        if remove_entry {
            map.remove(&self.thread_id);
        }
    }
}

/// R28-P1-01 + R28-P1-04 + R29-P1-04: Scoped RAII guard deferring synchronous [`Agent`] event
/// emission on the current thread until committed and flushed strictly outside ranked locks.
/// Uncommitted guards automatically discard ONLY their own frame's buffered events on drop.
pub(crate) struct AgentEventDeferGuard {
    agent: Agent,
    thread_id: ThreadId,
    guard_id: u64,
    committed: bool,
    finished: bool,
    _not_send_sync: std::marker::PhantomData<*mut ()>,
}

impl AgentEventDeferGuard {
    /// Marks this guard's buffered events as durably committed so [`Self::flush`] (or drop)
    /// will deliver them to listeners once the outermost deferral guard exits.
    pub(crate) fn commit(&mut self) {
        self.committed = true;
    }

    /// Explicitly discards all events buffered by THIS guard.
    /// R30-P1-04 + R31-P1-04: Never discards committed sibling entries or another active guard's
    /// entries! If discarding this guard leaves ZERO active guards on the current thread, moves
    /// all remaining committed entries into the thread's FIFO `flush_queue` and drains them
    /// strictly outside internal locks (or defers to an already-active outer drain loop).
    pub(crate) fn discard(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.committed = false;
        let should_drain = {
            let mut map = lock(&self.agent.inner.event_deferrals);
            let mut start_drain = false;
            let mut remove_entry = false;
            if let Some(state) = map.get_mut(&self.thread_id) {
                if let Some(pos) = state
                    .active_guards
                    .iter()
                    .rposition(|&id| id == self.guard_id)
                {
                    state.active_guards.remove(pos);
                }
                state
                    .entries
                    .retain(|e| e.owner_guard_id != Some(self.guard_id));
                if state.active_guards.is_empty() {
                    state
                        .flush_queue
                        .extend(state.entries.drain(..).map(|e| e.event));
                    if !state.flushing {
                        if state.flush_queue.is_empty() {
                            remove_entry = true;
                        } else {
                            state.flushing = true;
                            start_drain = true;
                        }
                    }
                }
            }
            if remove_entry {
                map.remove(&self.thread_id);
            }
            start_drain
        };
        if should_drain {
            self.agent.drain_thread_flush_queue(self.thread_id);
        }
    }

    /// Commits and releases this guard; if no other active guard remains on the current thread,
    /// enqueues all committed events onto the thread's FIFO `flush_queue` and delivers them in
    /// exact chronological order OUTSIDE all internal/ranked locks (preserving strict FIFO order
    /// even when a listener reentrantly emits another event or opens a nested deferral guard!).
    /// Otherwise promotes THIS guard's entries to committed (`owner=None`) without merging them
    /// into any uncommitted sibling guard (R30-P1-04 + R31-P1-04)!
    pub(crate) fn flush(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.committed = true;
        let should_drain = {
            let mut map = lock(&self.agent.inner.event_deferrals);
            let mut start_drain = false;
            let mut remove_entry = false;
            if let Some(state) = map.get_mut(&self.thread_id) {
                if let Some(pos) = state
                    .active_guards
                    .iter()
                    .rposition(|&id| id == self.guard_id)
                {
                    state.active_guards.remove(pos);
                }
                for entry in &mut state.entries {
                    if entry.owner_guard_id == Some(self.guard_id) {
                        entry.owner_guard_id = None;
                    }
                }
                if state.active_guards.is_empty() {
                    state
                        .flush_queue
                        .extend(state.entries.drain(..).map(|e| e.event));
                    if !state.flushing {
                        if state.flush_queue.is_empty() {
                            remove_entry = true;
                        } else {
                            state.flushing = true;
                            start_drain = true;
                        }
                    }
                }
            }
            if remove_entry {
                map.remove(&self.thread_id);
            }
            start_drain
        };
        if should_drain {
            self.agent.drain_thread_flush_queue(self.thread_id);
        }
    }
}

impl Drop for AgentEventDeferGuard {
    fn drop(&mut self) {
        if !self.finished {
            if self.committed {
                self.flush();
            } else {
                self.discard();
            }
        }
    }
}

/// A shared, updatable session id. Listeners that outlive a session switch
/// hold one of these rather than a copy of the id they started with.
#[derive(Clone, Default)]
pub struct SessionId(Arc<Mutex<String>>);

impl SessionId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(Arc::new(Mutex::new(id.into())))
    }

    pub fn get(&self) -> String {
        lock(&self.0).clone()
    }

    fn set(&self, id: impl Into<String>) {
        *lock(&self.0) = id.into();
    }
}

/// A message that has started but not yet joined the transcript.
enum StreamingMessage {
    /// A complete message between its start and end events.
    Whole(llm::Message),
    /// The provider's shared streaming snapshot. It is materialized as a
    /// message only for a state snapshot, never once per delta.
    Partial(stream::SharedAssistantMessage),
}

impl StreamingMessage {
    fn to_message(&self) -> llm::Message {
        match self {
            Self::Whole(message) => message.clone(),
            Self::Partial(partial) => {
                llm::Message::Assistant(Box::new(llm::AssistantMessage::clone(partial)))
            }
        }
    }
}

struct InnerState {
    /// R23-P1-04: Authoritative session ID stored inside `InnerState` alongside `messages`,
    /// `model`, `required_auth`, and `generation` so session switches publish one atomic
    /// accounting context snapshot with zero torn `(session_id, messages)` windows!
    session_id: String,
    system_prompt: String,
    model: llm::Model,
    thinking_level: llm::ThinkingLevel,
    /// B07: Optional explicit authentication pin enforced on every request from this agent.
    required_auth: Option<crate::catalog::AuthMechanism>,
    tools: Vec<Tool>,
    /// R22-P0-07: Monotonic version enabling lock-free optimistic CAS in `update_tools`
    /// so ZERO mutexes are held while invoking caller tool-mutation closures!
    tools_version: u64,
    messages: Vec<llm::Message>,
    /// Counts every change to `messages` other than adding to its end, so
    /// a [`Snapshot`] knows whether what it holds is still the start of it.
    generation: u64,
    compactions: Vec<CompactionInfo>,
    streaming_message: Option<StreamingMessage>,
    pending_tool_calls: BTreeSet<String>,
    error_message: String,
    /// Present while the loop is streaming or executing tools; it is cleared
    /// before `AgentEnd` so that listeners observe an idle stream state.
    cancellation: Option<CancellationToken>,
    /// Held from the start of a run until its `AgentEnd` listeners settle:
    /// like pi's `activeRun`, the agent stays busy while they run.
    run_active: bool,
    /// R23-P1-02: Thread owning the active run so a synchronous `AgentEnd` (or in-run)
    /// listener calling `wait_for_idle()` returns immediately instead of deadlocking forever
    /// waiting for its own `ActiveRun` destructor to run!
    run_owner: Option<ThreadId>,
    /// R24-P1-02: Scoped parallel tool worker threads currently being joined by `run_loop`,
    /// so a `ToolExecutionUpdate` / `ToolExecutionEnd` listener calling `wait_for_idle()` on
    /// a parallel tool worker thread returns immediately instead of deadlocking against the
    /// run owner's `handle.join()`!
    active_run_threads: std::collections::HashSet<ThreadId>,
    /// The loop thread while `prepare_next_turn` runs. Only that thread may
    /// compact the transcript in the middle of a run.
    turn_preparation: Option<ThreadId>,
    /// A durable transcript rewrite whose event has not reached every listener
    /// yet. Runs are refused until it clears, so a recorder never sees a
    /// prompt land before the cut it must follow, and a listener that calls
    /// back into the agent gets `Busy` instead of a deadlock.
    lifecycle_transition: bool,
    lifecycle_transition_owner: Option<ThreadId>,
    /// R25-P1-06: Monotonic session-adoption generation bumped strictly by
    /// `set_session_context_atomic`, checked by `record_message` against the active run's
    /// originating session generation so stale responses can never land in another session!
    session_generation: u64,
    active_run_session_generation: Option<u64>,
    steering: Vec<llm::Message>,
    follow_ups: Vec<llm::Message>,
    /// R10-01 (Round 16): Last validated authorization binding retained across retryable
    /// failures (`omit_last_assistant` -> `continue_run`) so automatic retry cannot drop
    /// authorization continuity when mission scope changes during backoff!
    last_turn_validated_binding: Option<ValidatedSendBinding>,
}

impl InnerState {
    /// R27-P1-01: Run-state compaction eligibility independent of lifecycle-transition
    /// ownership, so a verified holder of `LifecycleTransitionGuard` can compact cleanly
    /// while still rejecting active/streaming runs!
    fn accepts_compaction_run_state(&self) -> bool {
        !self.run_active || self.turn_preparation == Some(thread::current().id())
    }

    /// Compaction is safe when nothing is in flight: while idle, or between
    /// turns on the loop thread itself.
    fn accepts_compaction(&self) -> bool {
        !self.lifecycle_transition && self.accepts_compaction_run_state()
    }
}

/// How a run begins: pi's `runAgentLoop` for prompts, `runAgentLoopContinue`
/// when `messages` is empty.
struct RunStart {
    messages: Vec<llm::Message>,
    /// Set when the prompt itself came from the steering queue, so the loop
    /// must not immediately poll that queue again: in one-at-a-time mode the
    /// poll would deliver a second message in the same turn.
    skip_initial_steering_poll: bool,
}

/// Releases the run slot even if the loop unwinds twice, which would
/// otherwise leave the agent permanently busy.
struct ActiveRun<'a> {
    agent: &'a Agent,
}

impl Drop for ActiveRun<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.agent.inner.state);
        state.streaming_message = None;
        state.pending_tool_calls.clear();
        state.cancellation = None;
        state.turn_preparation = None;
        state.run_active = false;
        state.run_owner = None;
        state.active_run_threads.clear();
        state.active_run_session_generation = None;
        self.agent.inner.idle.notify_all();
    }
}

/// R25-P1-06: RAII lifecycle transition reservation holding `AgentInner.state.lifecycle_transition`
/// across session switching, cloning, forking, importing, rotation, reset, and compaction so
/// concurrent runs cannot start while a session adoption is in progress (and panic-safe on drop).
pub struct LifecycleTransitionGuard {
    inner: Arc<AgentInner>,
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl Drop for LifecycleTransitionGuard {
    fn drop(&mut self) {
        let mut state = lock(&self.inner.state);
        state.lifecycle_transition = false;
        state.lifecycle_transition_owner = None;
        self.inner.idle.notify_all();
    }
}

thread_local! {
    static AGENT_TOOLS_TLS_WRITES: std::cell::RefCell<BTreeMap<usize, u64>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

fn agent_tools_tls_write_count(key: usize) -> u64 {
    AGENT_TOOLS_TLS_WRITES.with(|m| m.borrow().get(&key).copied().unwrap_or(0))
}

fn bump_agent_tools_tls_write(key: usize) {
    AGENT_TOOLS_TLS_WRITES.with(|m| {
        let mut map = m.borrow_mut();
        let entry = map.entry(key).or_insert(0);
        *entry = entry.wrapping_add(1);
    });
}

impl Agent {
    pub fn new(options: AgentOptions) -> Self {
        let initial = options.initial_state;
        let responder = options.responder.unwrap_or_else(|| {
            Arc::new(|model, _, _| {
                Err(format!(
                    "no provider streamer is registered for api {:?}",
                    model.api
                ))
            })
        });
        let initial_session_id = options.session_id;
        Self {
            inner: Arc::new(AgentInner {
                aborts: AtomicU64::new(0),
                state: Mutex::new(InnerState {
                    session_id: initial_session_id.clone(),
                    system_prompt: initial.system_prompt,
                    model: initial.model,
                    thinking_level: initial.thinking_level,
                    required_auth: None,
                    tools: initial.tools,
                    tools_version: 0,
                    messages: initial.messages,
                    generation: 0,
                    compactions: initial.compactions,
                    streaming_message: None,
                    pending_tool_calls: BTreeSet::new(),
                    error_message: String::new(),
                    cancellation: None,
                    run_active: false,
                    run_owner: None,
                    active_run_threads: std::collections::HashSet::new(),
                    turn_preparation: None,
                    lifecycle_transition: false,
                    lifecycle_transition_owner: None,
                    session_generation: 0,
                    active_run_session_generation: None,
                    steering: Vec::new(),
                    follow_ups: Vec::new(),
                    last_turn_validated_binding: None,
                }),
                idle: Condvar::new(),
                listeners: Mutex::new(BTreeMap::new()),
                next_listener_id: AtomicUsize::new(1),
                listener_panic_reported: AtomicBool::new(false),
                responder,
                prepare_next_turn: Mutex::new(None),
                before_request: Mutex::new(None),
                before_executor_send: Mutex::new(None),
                before_provider_request: Mutex::new(None),
                yield_before_follow_up: Mutex::new(None),
                steering_mode: options.steering_mode,
                follow_up_mode: options.follow_up_mode,
                tool_execution: options.tool_execution,
                session_id: SessionId::new(initial_session_id),
                cache_retention: options.cache_retention,
                external_tools: Mutex::new(Vec::new()),
                activity: Mutex::new(None),
                event_deferrals: Mutex::new(std::collections::HashMap::new()),
                next_defer_guard_id: AtomicU64::new(1),
                prompt_publish_lock: Mutex::new(()),
                prompt_trust_generation: AtomicU64::new(0),
            }),
        }
    }

    /// R28-P1-01 + R28-P1-04 + R29-P1-04: Defers synchronous event delivery (`ModelChange`,
    /// `ThinkingLevelChange`, `ContextCompacted`, etc.) on the current thread until the
    /// returned guard is committed and flushed outside all ranked locks (or discarded on rollback).
    pub(crate) fn defer_events(&self) -> AgentEventDeferGuard {
        let thread_id = std::thread::current().id();
        let guard_id = self
            .inner
            .next_defer_guard_id
            .fetch_add(1, Ordering::Relaxed);
        {
            let mut map = lock(&self.inner.event_deferrals);
            map.entry(thread_id)
                .or_default()
                .active_guards
                .push(guard_id);
        }
        AgentEventDeferGuard {
            agent: self.clone(),
            thread_id,
            guard_id,
            committed: false,
            finished: false,
            _not_send_sync: std::marker::PhantomData,
        }
    }

    /// R29-P1-04 + R31-P1-04: Marks any buffered `ContextCompacted` event on the current thread
    /// matching `(timestamp, summary)` as already durably recorded into its originating session JSONL.
    pub(crate) fn mark_deferred_compaction_recorded(&self, timestamp: i64, summary: &str) {
        let tid = std::thread::current().id();
        let mut map = lock(&self.inner.event_deferrals);
        if let Some(state) = map.get_mut(&tid) {
            for entry in &mut state.entries {
                let ev = &mut entry.event;
                if ev.kind == EventKind::ContextCompacted
                    && ev
                        .compaction
                        .as_ref()
                        .is_some_and(|c| c.timestamp == timestamp && c.summary == summary)
                {
                    ev.recorded_in_session_log = true;
                }
            }
            for ev in &mut state.flush_queue {
                if ev.kind == EventKind::ContextCompacted
                    && ev
                        .compaction
                        .as_ref()
                        .is_some_and(|c| c.timestamp == timestamp && c.summary == summary)
                {
                    ev.recorded_in_session_log = true;
                }
            }
        }
    }

    /// Attaches the session's unified live [`crate::activity::ActivityTracker`].
    pub fn set_activity_tracker(&self, tracker: crate::activity::ActivityTracker) {
        *lock(&self.inner.activity) = Some(tracker);
    }

    /// Returns a clone of the attached [`crate::activity::ActivityTracker`], if any.
    pub fn activity_tracker(&self) -> Option<crate::activity::ActivityTracker> {
        lock(&self.inner.activity).clone()
    }

    pub fn state(&self) -> State {
        self.state_with_identity().0
    }

    /// R48A-2-08: Atomically returns `(State, session_id, generation)` under one `AgentInner.state`
    /// critical section so asynchronous compaction can bind its snapshot to exact session identity
    /// and transcript generation rather than message length alone.
    pub fn state_with_identity(&self) -> (State, String, u64) {
        let state = lock(&self.inner.state);
        (
            State {
                system_prompt: state.system_prompt.clone(),
                model: state.model.clone(),
                thinking_level: state.thinking_level.clone(),
                tools: state.tools.clone(),
                messages: state.messages.clone(),
                compactions: state.compactions.clone(),
                is_streaming: state.cancellation.is_some(),
                streaming_message: state
                    .streaming_message
                    .as_ref()
                    .map(StreamingMessage::to_message),
                pending_tool_calls: state.pending_tool_calls.iter().cloned().collect(),
                error_message: state.error_message.clone(),
            },
            state.session_id.clone(),
            state.generation,
        )
    }

    /// Lightweight metadata snapshot that avoids cloning the full transcript
    /// (`Vec<llm::Message>`), preventing per-frame UI-thread stalls.
    pub fn model_and_streaming_meta(&self) -> (llm::Model, String, bool, usize) {
        let state = lock(&self.inner.state);
        (
            state.model.clone(),
            state.thinking_level.clone(),
            state.cancellation.is_some(),
            state.messages.len(),
        )
    }

    /// Sums input (including cache read/write), output, and metered USD cost
    /// across EVERY assistant message added at or after `start_index`, along
    /// with the latest assistant message's text, failure flag, and the new
    /// message count watermark. Fixes multi-tool turn cost truncation.
    pub fn assistant_usage_since(
        &self,
        start_index: usize,
    ) -> (u64, u64, f64, bool, String, usize, llm::Model) {
        self.assistant_usage_since_excluding(start_index, None, 0)
    }

    /// R11-02 (Round 13/15): Sums assistant usage from `start_index` onward, skipping token/cost
    /// accumulation for any assistant message whose `accounting_journal_seq <= reconciled_journal_hwm`
    /// OR whose legacy `accounting_attempt_id` is in `excluded_attempt_ids` (already durably
    /// reconciled from the executor attempt journal) while still tracking terminal `failed`
    /// status, `last_text`, and `total_msgs`.
    pub fn assistant_usage_since_excluding(
        &self,
        start_index: usize,
        excluded_attempt_ids: Option<&std::collections::BTreeSet<String>>,
        reconciled_journal_hwm: u64,
    ) -> (u64, u64, f64, bool, String, usize, llm::Model) {
        let state = lock(&self.inner.state);
        let total_msgs = state.messages.len();
        let from = start_index.min(total_msgs);
        let mut in_tokens = 0u64;
        let mut out_tokens = 0u64;
        let mut cost_usd = 0.0f64;
        let mut last_failed = false;
        let mut last_text = String::new();
        for msg in &state.messages[from..] {
            if let llm::Message::Assistant(a) = msg {
                // R20-P0-04: When journal-aware reconciliation is active (`excluded_attempt_ids.is_some()`),
                // ANY message carrying a positive `accounting_journal_seq` belongs exclusively to the
                // sequenced executor journal (never charged via untagged transcript fallback, so a
                // missing sequence gap followed by repair can NEVER double-charge that sequence!).
                let already_accounted = a.accounting_journal_seq.is_some_and(|seq| {
                    seq > 0 && (excluded_attempt_ids.is_some() || seq <= reconciled_journal_hwm)
                }) || excluded_attempt_ids.is_some_and(|excl| {
                    a.accounting_attempt_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .is_some_and(|id| excl.contains(id))
                });
                if !already_accounted {
                    in_tokens = in_tokens
                        .saturating_add(a.usage.input)
                        .saturating_add(a.usage.cache_read)
                        .saturating_add(a.usage.cache_write);
                    out_tokens = out_tokens.saturating_add(a.usage.output);
                    if a.usage.cost.total.is_finite() && a.usage.cost.total > 0.0 {
                        cost_usd += a.usage.cost.total;
                    }
                }
                last_failed = !a.error_message.is_empty()
                    || matches!(a.stop_reason.as_str(), "error" | "aborted");
                let text = a
                    .content
                    .iter()
                    .filter_map(llm::ContentBlock::plain_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.trim().is_empty() {
                    last_text = text;
                }
            }
        }
        // Fallback: if no assistant message existed after `from`, still check the
        // very last assistant message for text/failure without re-counting usage.
        if last_text.is_empty()
            && let Some(a) = state.messages.iter().rev().find_map(|m| match m {
                llm::Message::Assistant(a) => Some(a),
                _ => None,
            })
        {
            last_failed = last_failed
                || !a.error_message.is_empty()
                || matches!(a.stop_reason.as_str(), "error" | "aborted");
            last_text = a
                .content
                .iter()
                .filter_map(llm::ContentBlock::plain_text)
                .collect::<Vec<_>>()
                .join("\n");
        }
        (
            in_tokens,
            out_tokens,
            cost_usd,
            last_failed,
            last_text,
            total_msgs,
            state.model.clone(),
        )
    }

    /// Lightweight aggregate of current-session tokens and metered cost without
    /// cloning `Vec<llm::Message>`. Returns `(total_tokens, cost_usd, has_unknown_cost)`.
    pub fn session_usage_totals(&self) -> (u64, f64, bool) {
        let state = lock(&self.inner.state);
        let mut tokens = 0u64;
        let mut cost = 0.0f64;
        let mut has_unknown = false;
        for msg in &state.messages {
            if let llm::Message::Assistant(a) = msg {
                let msg_tokens = a
                    .usage
                    .input
                    .saturating_add(a.usage.output)
                    .saturating_add(a.usage.cache_read)
                    .saturating_add(a.usage.cache_write);
                tokens = tokens.saturating_add(msg_tokens);
                if a.usage.cost.total.is_finite() && a.usage.cost.total > 0.0 {
                    cost += a.usage.cost.total;
                } else if msg_tokens > 0 && !crate::agents::is_agent_api(&a.api) {
                    has_unknown = true;
                }
            }
        }
        (tokens, cost, has_unknown)
    }

    /// Current transcript message count, used to advance watermarks after
    /// in-place compaction without cloning `Vec<llm::Message>`.
    pub fn message_count(&self) -> usize {
        lock(&self.inner.state).messages.len()
    }

    /// Returns per-`(provider, model, api)` usage deltas across all assistant
    /// messages at or after `start_index` without cloning the transcript.
    pub fn assistant_model_usage_since(
        &self,
        start_index: usize,
    ) -> (Vec<AssistantModelUsageDelta>, usize) {
        self.assistant_model_usage_since_excluding(start_index, None, 0)
    }

    /// R11-02 (Round 13/15): Per-model assistant deltas from `start_index` onward, optionally
    /// excluding messages whose `accounting_journal_seq <= reconciled_journal_hwm` OR whose
    /// legacy `accounting_attempt_id` was already durably accounted via the executor attempt
    /// journal so mixed historical + live transcripts NEVER double-count or suppress one another.
    pub fn assistant_model_usage_since_excluding(
        &self,
        start_index: usize,
        excluded_attempt_ids: Option<&std::collections::BTreeSet<String>>,
        reconciled_journal_hwm: u64,
    ) -> (Vec<AssistantModelUsageDelta>, usize) {
        let state = lock(&self.inner.state);
        let total_msgs = state.messages.len();
        let from = start_index.min(total_msgs);
        let mut grouped: BTreeMap<
            (
                String,
                String,
                String,
                Option<crate::catalog::AuthMechanism>,
            ),
            AssistantModelUsageDelta,
        > = BTreeMap::new();
        for msg in &state.messages[from..] {
            if let llm::Message::Assistant(a) = msg {
                // R20-P0-04: When journal-aware reconciliation is active (`excluded_attempt_ids.is_some()`),
                // ANY message carrying a positive `accounting_journal_seq` belongs exclusively to the
                // sequenced executor journal (never charged via untagged transcript fallback, so a
                // missing sequence gap followed by repair can NEVER double-charge that sequence!).
                if a.accounting_journal_seq.is_some_and(|seq| {
                    seq > 0 && (excluded_attempt_ids.is_some() || seq <= reconciled_journal_hwm)
                }) || excluded_attempt_ids.is_some_and(|excl| {
                    a.accounting_attempt_id
                        .as_deref()
                        .is_some_and(|id| excl.contains(id))
                }) {
                    continue;
                }
                let in_tok = a
                    .usage
                    .input
                    .saturating_add(a.usage.cache_read)
                    .saturating_add(a.usage.cache_write);
                let out_tok = a.usage.output;
                let msg_tokens = in_tok.saturating_add(out_tok);
                let cost = if a.usage.cost.total.is_finite() && a.usage.cost.total > 0.0 {
                    a.usage.cost.total
                } else {
                    0.0
                };
                let unknown = u32::from(
                    cost == 0.0 && msg_tokens > 0 && !crate::agents::is_agent_api(&a.api),
                );
                let parsed_auth = a
                    .auth_mechanism
                    .as_deref()
                    .and_then(crate::catalog::AuthMechanism::parse);
                let key = (
                    a.provider.clone(),
                    a.model.clone(),
                    a.api.clone(),
                    parsed_auth,
                );
                let entry = grouped
                    .entry(key)
                    .or_insert_with(|| AssistantModelUsageDelta {
                        provider: a.provider.clone(),
                        model: a.model.clone(),
                        api: a.api.clone(),
                        auth_mechanism: parsed_auth,
                        calls: 0,
                        succeeded_calls: 0,
                        failed_calls: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        cost_usd: 0.0,
                        unknown_cost_calls: 0,
                    });
                let stop_norm = a.stop_reason.trim().to_ascii_lowercase();
                let msg_failed = !a.error_message.is_empty()
                    || matches!(stop_norm.as_str(), "error" | "aborted");
                // R8-18: Require a POSITIVE terminal success (`stop`, `end_turn`, `tooluse`,
                // `tool_use`, `length`, `max_tokens`) with empty `error_message` before counting
                // a call as a positive recovery! Nonterminal/empty/unknown stop reasons do NOT
                // count as recovery.
                let msg_positive_success = a.error_message.is_empty()
                    && matches!(
                        stop_norm.as_str(),
                        "stop" | "end_turn" | "tooluse" | "tool_use" | "length" | "max_tokens"
                    );
                entry.calls = entry.calls.saturating_add(1);
                if msg_failed {
                    entry.failed_calls = entry.failed_calls.saturating_add(1);
                } else if msg_positive_success {
                    entry.succeeded_calls = entry.succeeded_calls.saturating_add(1);
                }
                entry.input_tokens = entry.input_tokens.saturating_add(in_tok);
                entry.output_tokens = entry.output_tokens.saturating_add(out_tok);
                entry.cost_usd += cost;
                entry.unknown_cost_calls = entry.unknown_cost_calls.saturating_add(unknown);
            }
        }
        (grouped.into_values().collect(), total_msgs)
    }

    /// R21-P0-03: Atomically inspects the transcript from `start_index` onward, returning:
    /// 1. Untagged fallback model-usage deltas (excluding positively sequenced replies and
    ///    `excluded_attempt_ids`),
    /// 2. Every positively sequenced assistant reply `(journal_seq, accounting_attempt_id)` in
    ///    `start_index..total_msgs` so the caller can detect missing terminal journal entries
    ///    even when the journal is empty (no later journal sequence to expose a forward gap!),
    /// 3. The current transcript message count.
    #[allow(clippy::type_complexity)]
    pub fn assistant_model_usage_and_seqs_since_excluding(
        &self,
        start_index: usize,
        excluded_attempt_ids: Option<&BTreeSet<String>>,
        reconciled_journal_hwm: u64,
    ) -> (
        Vec<AssistantModelUsageDelta>,
        Vec<(u64, Option<String>)>,
        usize,
    ) {
        let state = lock(&self.inner.state);
        let total_msgs = state.messages.len();
        let from = start_index.min(total_msgs);
        let mut sequenced_replies: Vec<(u64, Option<String>)> = Vec::new();
        let mut grouped: BTreeMap<
            (
                String,
                String,
                String,
                Option<crate::catalog::AuthMechanism>,
            ),
            AssistantModelUsageDelta,
        > = BTreeMap::new();
        for msg in &state.messages[from..] {
            if let llm::Message::Assistant(a) = msg {
                if let Some(seq) = a.accounting_journal_seq
                    && seq > 0
                {
                    sequenced_replies.push((seq, a.accounting_attempt_id.clone()));
                }
                if a.accounting_journal_seq.is_some_and(|seq| {
                    seq > 0 && (excluded_attempt_ids.is_some() || seq <= reconciled_journal_hwm)
                }) || excluded_attempt_ids.is_some_and(|excl| {
                    a.accounting_attempt_id
                        .as_deref()
                        .is_some_and(|id| excl.contains(id))
                }) {
                    continue;
                }
                let in_tok = a
                    .usage
                    .input
                    .saturating_add(a.usage.cache_read)
                    .saturating_add(a.usage.cache_write);
                let out_tok = a.usage.output;
                let msg_tokens = in_tok.saturating_add(out_tok);
                let cost = if a.usage.cost.total.is_finite() && a.usage.cost.total > 0.0 {
                    a.usage.cost.total
                } else {
                    0.0
                };
                let unknown = u32::from(
                    cost == 0.0 && msg_tokens > 0 && !crate::agents::is_agent_api(&a.api),
                );
                let parsed_auth = a
                    .auth_mechanism
                    .as_deref()
                    .and_then(crate::catalog::AuthMechanism::parse);
                let key = (
                    a.provider.clone(),
                    a.model.clone(),
                    a.api.clone(),
                    parsed_auth,
                );
                let entry = grouped
                    .entry(key)
                    .or_insert_with(|| AssistantModelUsageDelta {
                        provider: a.provider.clone(),
                        model: a.model.clone(),
                        api: a.api.clone(),
                        auth_mechanism: parsed_auth,
                        calls: 0,
                        succeeded_calls: 0,
                        failed_calls: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        cost_usd: 0.0,
                        unknown_cost_calls: 0,
                    });
                let stop_norm = a.stop_reason.trim().to_ascii_lowercase();
                let msg_failed = !a.error_message.is_empty()
                    || matches!(stop_norm.as_str(), "error" | "aborted");
                let msg_positive_success = a.error_message.is_empty()
                    && matches!(
                        stop_norm.as_str(),
                        "stop" | "end_turn" | "tooluse" | "tool_use" | "length" | "max_tokens"
                    );
                entry.calls = entry.calls.saturating_add(1);
                if msg_failed {
                    entry.failed_calls = entry.failed_calls.saturating_add(1);
                } else if msg_positive_success {
                    entry.succeeded_calls = entry.succeeded_calls.saturating_add(1);
                }
                entry.input_tokens = entry.input_tokens.saturating_add(in_tok);
                entry.output_tokens = entry.output_tokens.saturating_add(out_tok);
                entry.cost_usd += cost;
                entry.unknown_cost_calls = entry.unknown_cost_calls.saturating_add(unknown);
            }
        }
        (
            grouped.into_values().collect(),
            sequenced_replies,
            total_msgs,
        )
    }

    /// R23-P0-05B: Atomically captures `(session_id, sequenced_replies)` across the ENTIRE
    /// currently loaded transcript for startup executor-journal identity verification!
    pub fn sequenced_executor_replies_snapshot(
        &self,
    ) -> (String, Vec<SequencedExecutorReplyIdentity>) {
        let state = lock(&self.inner.state);
        let mut replies = Vec::new();
        for msg in &state.messages {
            if let llm::Message::Assistant(a) = msg
                && let Some(seq) = a.accounting_journal_seq
                && seq > 0
            {
                replies.push(SequencedExecutorReplyIdentity {
                    journal_seq: seq,
                    attempt_id: a.accounting_attempt_id.clone(),
                    provider: a
                        .accounting_provider
                        .clone()
                        .unwrap_or_else(|| a.provider.clone()),
                    model: a
                        .accounting_model
                        .clone()
                        .unwrap_or_else(|| a.model.clone()),
                });
            }
        }
        (state.session_id.clone(), replies)
    }

    /// R22-P1-03 + R23-P0-05 + R23-P1-04: Atomically captures session ID, required_auth,
    /// transcript generation, aggregate fallback usage, fallback model deltas, full recovery
    /// model deltas, positively sequenced reply identities `(seq, attempt_id, provider, model)`,
    /// last reply text/failure, model, and total message count under ONE SINGLE `AgentInner.state` lock!
    pub fn executor_accounting_snapshot_since(
        &self,
        start_index: usize,
        excluded_attempt_ids: Option<&BTreeSet<String>>,
        reconciled_journal_hwm: u64,
    ) -> ExecutorAccountingAgentSnapshot {
        let state = lock(&self.inner.state);
        let session_id = state.session_id.clone();
        let required_auth = state.required_auth;
        let generation = state.generation;
        let total_msgs = state.messages.len();
        let from = start_index.min(total_msgs);
        let mut in_tokens = 0u64;
        let mut out_tokens = 0u64;
        let mut cost_usd = 0.0f64;
        let mut last_failed = false;
        let mut last_text = String::new();
        let mut sequenced_replies: Vec<SequencedExecutorReplyIdentity> = Vec::new();
        let mut fallback_attempt_ids: BTreeSet<String> = BTreeSet::new();
        let mut fallback_messages: Vec<FallbackExecutorMessage> = Vec::new();
        let mut excluded_fallback_messages: Vec<FallbackExecutorMessage> = Vec::new();
        let mut fallback_grouped: BTreeMap<
            (
                String,
                String,
                String,
                Option<crate::catalog::AuthMechanism>,
            ),
            AssistantModelUsageDelta,
        > = BTreeMap::new();
        let mut recovery_grouped: BTreeMap<
            (
                String,
                String,
                String,
                Option<crate::catalog::AuthMechanism>,
            ),
            AssistantModelUsageDelta,
        > = BTreeMap::new();

        // R40-P1-04: Also inspect the watermark prefix `[0..from]` for any unsequenced fallback
        // assistant messages carrying an already-excluded `attempt_id` so mutated/conflicting
        // replays inside the prefix NEVER escape billing-digest validation when the session ID and
        // message count stay unchanged!
        if let Some(excl) = excluded_attempt_ids {
            for msg in &state.messages[..from] {
                if let llm::Message::Assistant(a) = msg {
                    let is_sequenced = a.accounting_journal_seq.is_some_and(|seq| seq > 0);
                    if is_sequenced {
                        continue;
                    }
                    let Some(trimmed_aid) = a
                        .accounting_attempt_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                    else {
                        continue;
                    };
                    if !excl.contains(&trimmed_aid) {
                        continue;
                    }
                    let in_tok = a
                        .usage
                        .input
                        .saturating_add(a.usage.cache_read)
                        .saturating_add(a.usage.cache_write);
                    let out_tok = a.usage.output;
                    let cost = if a.usage.cost.total.is_finite() && a.usage.cost.total > 0.0 {
                        a.usage.cost.total
                    } else {
                        0.0
                    };
                    let msg_tokens = in_tok.saturating_add(out_tok);
                    let unknown = u32::from(
                        cost == 0.0 && msg_tokens > 0 && !crate::agents::is_agent_api(&a.api),
                    );
                    let logical_prov = a
                        .accounting_provider
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&a.provider);
                    let logical_mdl = a
                        .accounting_model
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&a.model);
                    let parsed_auth = a
                        .auth_mechanism
                        .as_deref()
                        .and_then(crate::catalog::AuthMechanism::parse);
                    excluded_fallback_messages.push(FallbackExecutorMessage {
                        attempt_id: Some(trimmed_aid),
                        provider: logical_prov.to_owned(),
                        model: logical_mdl.to_owned(),
                        api: a.api.clone(),
                        auth_mechanism: parsed_auth,
                        input_tokens: in_tok,
                        output_tokens: out_tok,
                        cost_usd: cost,
                        unknown_cost: unknown > 0,
                    });
                }
            }
        }

        for msg in &state.messages[from..] {
            if let llm::Message::Assistant(a) = msg {
                if let Some(seq) = a.accounting_journal_seq
                    && seq > 0
                {
                    sequenced_replies.push(SequencedExecutorReplyIdentity {
                        journal_seq: seq,
                        attempt_id: a.accounting_attempt_id.clone(),
                        provider: a
                            .accounting_provider
                            .clone()
                            .unwrap_or_else(|| a.provider.clone()),
                        model: a
                            .accounting_model
                            .clone()
                            .unwrap_or_else(|| a.model.clone()),
                    });
                }
                let in_tok = a
                    .usage
                    .input
                    .saturating_add(a.usage.cache_read)
                    .saturating_add(a.usage.cache_write);
                let out_tok = a.usage.output;
                let msg_tokens = in_tok.saturating_add(out_tok);
                let cost = if a.usage.cost.total.is_finite() && a.usage.cost.total > 0.0 {
                    a.usage.cost.total
                } else {
                    0.0
                };
                let unknown = u32::from(
                    cost == 0.0 && msg_tokens > 0 && !crate::agents::is_agent_api(&a.api),
                );
                let parsed_auth = a
                    .auth_mechanism
                    .as_deref()
                    .and_then(crate::catalog::AuthMechanism::parse);
                let stop_norm = a.stop_reason.trim().to_ascii_lowercase();
                let msg_failed = !a.error_message.is_empty()
                    || matches!(stop_norm.as_str(), "error" | "aborted");
                let msg_positive_success = a.error_message.is_empty()
                    && matches!(
                        stop_norm.as_str(),
                        "stop" | "end_turn" | "tooluse" | "tool_use" | "length" | "max_tokens"
                    );
                last_failed = msg_failed;
                let text = a
                    .content
                    .iter()
                    .filter_map(llm::ContentBlock::plain_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.trim().is_empty() {
                    last_text = text;
                }
                // R25-P1-05: Prefer canonical logical `(accounting_provider, accounting_model)`
                // for failover recovery tracking too so gateway-rewritten wire model names
                // (e.g. Aperture `claude` -> `anthropic/claude`) map back to the configured target!
                let logical_prov = a
                    .accounting_provider
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&a.provider);
                let logical_mdl = a
                    .accounting_model
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&a.model);
                let key = (
                    logical_prov.to_owned(),
                    logical_mdl.to_owned(),
                    a.api.clone(),
                    parsed_auth,
                );
                let rec_entry = recovery_grouped.entry(key.clone()).or_insert_with(|| {
                    AssistantModelUsageDelta {
                        provider: logical_prov.to_owned(),
                        model: logical_mdl.to_owned(),
                        api: a.api.clone(),
                        auth_mechanism: parsed_auth,
                        calls: 0,
                        succeeded_calls: 0,
                        failed_calls: 0,
                        input_tokens: 0,
                        output_tokens: 0,
                        cost_usd: 0.0,
                        unknown_cost_calls: 0,
                    }
                });
                rec_entry.calls = rec_entry.calls.saturating_add(1);
                if msg_failed {
                    rec_entry.failed_calls = rec_entry.failed_calls.saturating_add(1);
                } else if msg_positive_success {
                    rec_entry.succeeded_calls = rec_entry.succeeded_calls.saturating_add(1);
                }
                rec_entry.input_tokens = rec_entry.input_tokens.saturating_add(in_tok);
                rec_entry.output_tokens = rec_entry.output_tokens.saturating_add(out_tok);
                rec_entry.cost_usd += cost;
                rec_entry.unknown_cost_calls = rec_entry.unknown_cost_calls.saturating_add(unknown);

                let is_sequenced = a.accounting_journal_seq.is_some_and(|seq| {
                    seq > 0 && (excluded_attempt_ids.is_some() || seq <= reconciled_journal_hwm)
                });
                let trimmed_aid = a
                    .accounting_attempt_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                let excluded_by_id = !is_sequenced
                    && excluded_attempt_ids.is_some_and(|excl| {
                        trimmed_aid.as_deref().is_some_and(|id| excl.contains(id))
                    });
                let already_accounted = is_sequenced || excluded_by_id;
                if excluded_by_id {
                    excluded_fallback_messages.push(FallbackExecutorMessage {
                        attempt_id: trimmed_aid.clone(),
                        provider: logical_prov.to_owned(),
                        model: logical_mdl.to_owned(),
                        api: a.api.clone(),
                        auth_mechanism: parsed_auth,
                        input_tokens: in_tok,
                        output_tokens: out_tok,
                        cost_usd: cost,
                        unknown_cost: unknown > 0,
                    });
                }
                if !already_accounted {
                    if let Some(ref tid) = trimmed_aid {
                        fallback_attempt_ids.insert(tid.clone());
                    }
                    fallback_messages.push(FallbackExecutorMessage {
                        attempt_id: trimmed_aid,
                        provider: logical_prov.to_owned(),
                        model: logical_mdl.to_owned(),
                        api: a.api.clone(),
                        auth_mechanism: parsed_auth,
                        input_tokens: in_tok,
                        output_tokens: out_tok,
                        cost_usd: cost,
                        unknown_cost: unknown > 0,
                    });
                    in_tokens = in_tokens.saturating_add(in_tok);
                    out_tokens = out_tokens.saturating_add(out_tok);
                    cost_usd += cost;
                    let fb_entry =
                        fallback_grouped
                            .entry(key)
                            .or_insert_with(|| AssistantModelUsageDelta {
                                provider: a.provider.clone(),
                                model: a.model.clone(),
                                api: a.api.clone(),
                                auth_mechanism: parsed_auth,
                                calls: 0,
                                succeeded_calls: 0,
                                failed_calls: 0,
                                input_tokens: 0,
                                output_tokens: 0,
                                cost_usd: 0.0,
                                unknown_cost_calls: 0,
                            });
                    fb_entry.calls = fb_entry.calls.saturating_add(1);
                    if msg_failed {
                        fb_entry.failed_calls = fb_entry.failed_calls.saturating_add(1);
                    } else if msg_positive_success {
                        fb_entry.succeeded_calls = fb_entry.succeeded_calls.saturating_add(1);
                    }
                    fb_entry.input_tokens = fb_entry.input_tokens.saturating_add(in_tok);
                    fb_entry.output_tokens = fb_entry.output_tokens.saturating_add(out_tok);
                    fb_entry.cost_usd += cost;
                    fb_entry.unknown_cost_calls =
                        fb_entry.unknown_cost_calls.saturating_add(unknown);
                }
            }
        }
        if last_text.is_empty()
            && let Some(a) = state.messages.iter().rev().find_map(|m| match m {
                llm::Message::Assistant(a) => Some(a),
                _ => None,
            })
        {
            last_failed = last_failed
                || !a.error_message.is_empty()
                || matches!(a.stop_reason.as_str(), "error" | "aborted");
            last_text = a
                .content
                .iter()
                .filter_map(llm::ContentBlock::plain_text)
                .collect::<Vec<_>>()
                .join("\n");
        }
        ExecutorAccountingAgentSnapshot {
            session_id,
            generation,
            total_msgs,
            model: state.model.clone(),
            required_auth,
            in_tokens,
            out_tokens,
            cost_usd,
            last_failed,
            last_text,
            fallback_model_deltas: fallback_grouped.into_values().collect(),
            fallback_attempt_ids,
            fallback_messages,
            excluded_fallback_messages,
            recovery_model_deltas: recovery_grouped.into_values().collect(),
            sequenced_replies,
        }
    }

    /// Brings `snapshot` up to date with the agent. [`Self::state`] copies
    /// the whole conversation each time it is called, which a caller that
    /// asks many times a second cannot afford on a long one; this copies
    /// only the messages added since `snapshot` was last brought up to date,
    /// and everything when the list was changed in any other way.
    pub fn refresh(&self, snapshot: &mut Snapshot) {
        let state = lock(&self.inner.state);
        let streaming_message = state
            .streaming_message
            .as_ref()
            .map(StreamingMessage::to_message);
        let pending_tool_calls = state.pending_tool_calls.iter().cloned().collect();
        match snapshot.state.as_mut() {
            Some(known)
                if snapshot.generation == state.generation
                    && known.messages.len() <= state.messages.len() =>
            {
                let seen = known.messages.len();
                known.messages.extend_from_slice(&state.messages[seen..]);
                if known.system_prompt != state.system_prompt {
                    known.system_prompt.clone_from(&state.system_prompt);
                }
                known.model.clone_from(&state.model);
                known.thinking_level.clone_from(&state.thinking_level);
                // Tools are compared by name: a set with the same names in
                // the same order is the same set to anyone drawing it.
                if known.tools.len() != state.tools.len()
                    || known
                        .tools
                        .iter()
                        .zip(&state.tools)
                        .any(|(known, tool)| known.name != tool.name)
                {
                    known.tools.clone_from(&state.tools);
                }
                if known.compactions.len() != state.compactions.len() {
                    known.compactions.clone_from(&state.compactions);
                }
                known.is_streaming = state.cancellation.is_some();
                known.streaming_message = streaming_message;
                known.pending_tool_calls = pending_tool_calls;
                known.error_message.clone_from(&state.error_message);
            }
            _ => {
                snapshot.state = Some(State {
                    system_prompt: state.system_prompt.clone(),
                    model: state.model.clone(),
                    thinking_level: state.thinking_level.clone(),
                    tools: state.tools.clone(),
                    messages: state.messages.clone(),
                    compactions: state.compactions.clone(),
                    is_streaming: state.cancellation.is_some(),
                    streaming_message,
                    pending_tool_calls,
                    error_message: state.error_message.clone(),
                });
                snapshot.generation = state.generation;
            }
        }
    }

    pub fn subscribe(&self, listener: impl Fn(&Event) + Send + Sync + 'static) -> Subscription {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.listeners).insert(id, Arc::new(listener));
        Subscription {
            agent: Arc::downgrade(&self.inner),
            id,
        }
    }

    pub fn set_system_prompt(&self, system_prompt: impl Into<String>) {
        let _pub_guard = lock(&self.inner.prompt_publish_lock);
        lock(&self.inner.state).system_prompt = system_prompt.into();
    }

    /// R37-P0-06: Monotonically advances the authoritative trust/base-prompt generation so any
    /// older in-flight Advisor, Ralph, or Planner prompt snapshot is rejected at publication.
    pub fn advance_prompt_generation(&self) -> u64 {
        self.inner
            .prompt_trust_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    }

    /// R37-P0-06: Returns the current authoritative trust/base-prompt generation.
    pub fn current_prompt_generation(&self) -> u64 {
        self.inner.prompt_trust_generation.load(Ordering::Acquire)
    }

    /// R37-P0-06: Atomically installs `system_prompt` ONLY IF `generation` is at least the
    /// agent's current `prompt_trust_generation`. Returns `false` (leaving the installed prompt
    /// untouched) when a newer trust change or resource reload superseded `generation`.
    pub fn set_system_prompt_for_generation(
        &self,
        generation: u64,
        system_prompt: impl Into<String>,
    ) -> bool {
        let _pub_guard = lock(&self.inner.prompt_publish_lock);
        if generation < self.inner.prompt_trust_generation.load(Ordering::Acquire) {
            return false;
        }
        lock(&self.inner.state).system_prompt = system_prompt.into();
        true
    }

    pub fn set_model(&self, model: llm::Model) {
        let (changed, origin_sid) = {
            let mut state = lock(&self.inner.state);
            let changed = state.model.provider != model.provider || state.model.id != model.id;
            state.model = model.clone();
            if changed {
                state.required_auth = None;
            }
            (changed, state.session_id.clone())
        };
        if changed {
            let mut event = Event::kind(EventKind::ModelChange);
            event.provider = model.provider;
            event.model_id = model.id;
            event.session_id = origin_sid;
            event.session_id_captured = true;
            self.emit(&event);
        }
    }

    /// Atomically installs both the model AND its pinned authentication mechanism
    /// under a single critical section so model and auth can NEVER tear or drop
    /// across profile switches, failover transitions, or rollbacks (B07/B09).
    pub fn set_model_and_auth(
        &self,
        model: llm::Model,
        auth: Option<crate::catalog::AuthMechanism>,
    ) {
        let (changed, origin_sid) = {
            let mut state = lock(&self.inner.state);
            let changed = state.model.provider != model.provider || state.model.id != model.id;
            state.model = model.clone();
            state.required_auth = auth;
            (changed, state.session_id.clone())
        };
        if changed {
            let mut event = Event::kind(EventKind::ModelChange);
            event.provider = model.provider;
            event.model_id = model.id;
            event.session_id = origin_sid;
            event.session_id_captured = true;
            self.emit(&event);
        }
    }

    /// Atomically captures `(model, thinking_level, required_auth)` under one lock
    /// for transactional snapshot/verification/rollback (B07/B09).
    pub fn model_thinking_and_auth(
        &self,
    ) -> (llm::Model, String, Option<crate::catalog::AuthMechanism>) {
        let state = lock(&self.inner.state);
        (
            state.model.clone(),
            state.thinking_level.clone(),
            state.required_auth,
        )
    }

    /// Pins the required authentication mechanism for subsequent requests from
    /// this agent (B07: preserves configured auth pins end-to-end into provider transport).
    pub fn set_required_auth(&self, auth: Option<crate::catalog::AuthMechanism>) {
        lock(&self.inner.state).required_auth = auth;
    }

    /// Returns the currently pinned authentication mechanism, if any.
    pub fn required_auth(&self) -> Option<crate::catalog::AuthMechanism> {
        lock(&self.inner.state).required_auth
    }

    pub fn set_thinking_level(&self, thinking_level: impl Into<String>) {
        let thinking_level = thinking_level.into();
        let (changed, origin_sid) = {
            let mut state = lock(&self.inner.state);
            let changed = state.thinking_level != thinking_level;
            state.thinking_level = thinking_level.clone();
            (changed, state.session_id.clone())
        };
        if changed {
            let mut event = Event::kind(EventKind::ThinkingLevelChange);
            event.thinking_level = thinking_level;
            event.session_id = origin_sid;
            event.session_id_captured = true;
            self.emit(&event);
        }
    }

    pub fn set_tools(&self, tools: Vec<Tool>) {
        // R24-P1-03: Drop replaced tool executors strictly OUTSIDE `self.inner.state`!
        let prev = {
            let mut state = lock(&self.inner.state);
            let prev = std::mem::replace(&mut state.tools, tools);
            state.tools_version = state.tools_version.wrapping_add(1);
            prev
        };
        drop(prev);
        bump_agent_tools_tls_write(Arc::as_ptr(&self.inner) as usize);
    }

    /// Changes the tools in one step, so that two threads adding theirs
    /// cannot lose each other's, and without copying the transcript the
    /// way reading [`Self::state`] first would.
    ///
    /// R22-P0-07 + R23-P1-10 + R24-P1-03: Uses lock-free optimistic CAS over `tools_version` so
    /// **ZERO** mutexes are held while invoking `change` or dropping replaced tools, AND tracks
    /// same-thread self-mutations so an unconditionally reentrant closure converges cleanly!
    pub fn update_tools(&self, mut change: impl FnMut(&mut Vec<Tool>)) {
        let key = Arc::as_ptr(&self.inner) as usize;
        let mut self_mutated_retries = 0usize;
        let mut external_retries = 0usize;
        loop {
            let (mut tools, ver) = {
                let state = lock(&self.inner.state);
                (state.tools.clone(), state.tools_version)
            };
            let local_before = agent_tools_tls_write_count(key);
            change(&mut tools);
            let local_after = agent_tools_tls_write_count(key);
            let committed_prev = {
                let mut state = lock(&self.inner.state);
                if state.tools_version == ver {
                    let prev = std::mem::replace(&mut state.tools, tools);
                    state.tools_version = state.tools_version.wrapping_add(1);
                    Some(prev)
                } else {
                    None
                }
            };
            if let Some(prev) = committed_prev {
                drop(prev);
                bump_agent_tools_tls_write(key);
                return;
            }
            if local_after != local_before {
                // The callback itself mutated THIS Agent's tools reentrantly! Allow one
                // retry for one-shot nested initializers, then terminate cleanly to prevent
                // livelock on unconditional reentrant mutation.
                self_mutated_retries += 1;
                if self_mutated_retries >= 2 {
                    return;
                }
            } else {
                external_retries += 1;
                if external_retries >= 16 {
                    thread::yield_now();
                }
            }
        }
    }

    /// Registers tool families that something other than this process runs:
    /// an agent GoshCoder drives reports the calls it makes, and they are
    /// recorded here as ordinary tool calls so the transcript, the session
    /// log and every listener see them.
    ///
    /// Each entry's `name` is a prefix. A call whose name starts with it goes
    /// to that entry's executor, which waits for the outcome instead of
    /// producing it; the arguments are a record of what ran and are not
    /// validated. A family is matched before the session's own tools, so a
    /// reported `bash` can never start a local one, and it is never offered
    /// to a model: [`State::tools`] does not include it.
    pub fn set_external_tools(&self, tools: Vec<Tool>) {
        // R24-P1-03: Drop replaced tool closures strictly OUTSIDE mutexes!
        let prev = std::mem::replace(&mut *lock(&self.inner.external_tools), tools);
        drop(prev);
    }

    /// Installs or removes the between-turn hook; see [`PrepareNextTurn`].
    ///
    /// A hook installed during a run applies from that run's next turn.
    pub fn set_prepare_next_turn(&self, hook: Option<PrepareNextTurn>) {
        let prev = std::mem::replace(&mut *lock(&self.inner.prepare_next_turn), hook);
        drop(prev);
    }

    /// Installs or removes the hook that runs before each model request;
    /// see [`BeforeRequest`].
    pub fn set_before_request(&self, hook: Option<BeforeRequest>) {
        let prev = std::mem::replace(&mut *lock(&self.inner.before_request), hook);
        drop(prev);
    }

    /// Installs or removes the engine-level final executor-send authorization
    /// hook (R9-01). Invoked immediately before every user/steering/follow-up
    /// batch is recorded or sent to the assistant.
    pub fn set_before_executor_send(&self, hook: Option<BeforeExecutorSend>) {
        let prev = std::mem::replace(&mut *lock(&self.inner.before_executor_send), hook);
        drop(prev);
    }

    /// Installs or removes the per-provider-request executor/audit/specialist budget gate
    /// invoked immediately before EVERY `request_assistant` call, including post-tool
    /// continuations inside one turn (R11-02).
    pub fn set_before_provider_request(&self, hook: Option<BeforeProviderRequest>) {
        let prev = std::mem::replace(&mut *lock(&self.inner.before_provider_request), hook);
        drop(prev);
    }

    /// Installs or removes the hook consulted before draining queued
    /// follow-ups at turn end; see [`YieldBeforeFollowUp`].
    pub fn set_yield_before_follow_up(&self, hook: Option<YieldBeforeFollowUp>) {
        let prev = std::mem::replace(&mut *lock(&self.inner.yield_before_follow_up), hook);
        drop(prev);
    }

    /// Returns true when steering is empty, at least one non-advisor-gate
    /// follow-up is queued, and the installed [`YieldBeforeFollowUp`] hook asks
    /// to pause before draining follow-ups.
    ///
    /// R9-01: Uses ONLY the typed `UserMessage::internal_advisor_gate` marker
    /// (NEVER user-forgeable textual prefixes like `"Advisor gate:"`!).
    pub fn should_yield_before_follow_up(&self) -> bool {
        let Some(hook) = lock(&self.inner.yield_before_follow_up).clone() else {
            return false;
        };
        let can_yield = {
            let state = lock(&self.inner.state);
            if !state.steering.is_empty() || state.follow_ups.is_empty() {
                false
            } else {
                let next_is_advisor_gate = matches!(
                    state.follow_ups.first(),
                    Some(llm::Message::User(user)) if user.internal_advisor_gate
                );
                !next_is_advisor_gate
            }
        };
        can_yield && hook(self)
    }

    /// Replaces both context messages and their retained compaction metadata.
    ///
    /// This is intentionally event-free because it is used while restoring a
    /// session before its recorder begins accepting lifecycle events.
    pub fn set_context(&self, messages: Vec<llm::Message>, compactions: Vec<CompactionInfo>) {
        let mut state = lock(&self.inner.state);
        state.messages = messages;
        state.generation += 1;
        state.compactions = compactions;
        state.last_turn_validated_binding = None;
    }

    #[cfg(test)]
    pub fn session_generation_for_test(&self) -> u64 {
        lock(&self.inner.state).session_generation
    }

    /// R23-P1-04 + R26-P1-05: Atomically switches `(session_id, messages, compactions, model,
    /// required_auth, thinking_level)` AND clears session-scoped `steering` + `follow_ups` queues
    /// under ONE single `AgentInner.state` critical section so concurrent accounting flushes
    /// NEVER observe a mixed `(old_session_id, new_messages)` or torn model/auth AND queued
    /// messages from Session A can NEVER leak into Session B!
    /// Returns `(model_changed, thinking_changed)` so the caller can emit change events AFTER
    /// swapping the session recorder.
    pub fn set_session_context_atomic(
        &self,
        session_id: String,
        messages: Vec<llm::Message>,
        compactions: Vec<CompactionInfo>,
        model_and_thinking: Option<(llm::Model, Option<crate::catalog::AuthMechanism>, String)>,
    ) -> (bool, bool) {
        let mut state = lock(&self.inner.state);
        state.session_id = session_id.clone();
        self.inner.session_id.set(session_id);
        state.messages = messages;
        state.generation += 1;
        state.session_generation = state.session_generation.wrapping_add(1);
        state.compactions = compactions;
        state.last_turn_validated_binding = None;
        // R26-P1-05: Never carry Session A's queued steering or follow-up messages into Session B!
        state.steering.clear();
        state.follow_ups.clear();
        let mut model_changed = false;
        let mut thinking_changed = false;
        if let Some((model, auth, thinking)) = model_and_thinking {
            model_changed = state.model.provider != model.provider || state.model.id != model.id;
            state.model = model;
            state.required_auth = auth;
            thinking_changed = state.thinking_level != thinking;
            state.thinking_level = thinking;
        }
        (model_changed, thinking_changed)
    }

    /// R26-P1-04 + R26-P1-05: Atomically restores an in-memory session snapshot (advancing
    /// `session_generation` so any late response from a rolled-back destination cannot enter the
    /// restored session's transcript!) along with its original model/auth/thinking and queues.
    pub fn restore_session_context_atomic(
        &self,
        session_id: String,
        messages: Vec<llm::Message>,
        compactions: Vec<CompactionInfo>,
        model_and_thinking: Option<(llm::Model, Option<crate::catalog::AuthMechanism>, String)>,
        queues: (Vec<llm::Message>, Vec<llm::Message>),
    ) {
        let mut state = lock(&self.inner.state);
        state.session_id = session_id.clone();
        self.inner.session_id.set(session_id);
        state.messages = messages;
        state.generation += 1;
        state.session_generation = state.session_generation.wrapping_add(1);
        state.compactions = compactions;
        state.last_turn_validated_binding = None;
        state.steering = queues.0;
        state.follow_ups = queues.1;
        if let Some((model, auth, thinking)) = model_and_thinking {
            state.model = model;
            state.required_auth = auth;
            state.thinking_level = thinking;
        }
    }

    /// Emits `ModelChange` / `ThinkingLevelChange` lifecycle events after an atomic session
    /// context switch once the destination recorder is installed.
    pub fn emit_session_switch_model_events(
        &self,
        session_id: String,
        model: llm::Model,
        model_changed: bool,
        thinking_level: String,
        thinking_changed: bool,
    ) {
        if model_changed {
            let mut event = Event::kind(EventKind::ModelChange);
            event.provider = model.provider;
            event.model_id = model.id;
            event.session_id = session_id.clone();
            event.session_id_captured = true;
            self.emit(&event);
        }
        if thinking_changed {
            let mut event = Event::kind(EventKind::ThinkingLevelChange);
            event.thinking_level = thinking_level;
            event.session_id = session_id;
            event.session_id_captured = true;
            self.emit(&event);
        }
    }

    /// Takes a trailing assistant message out of the context, for a retry or
    /// a compact-and-retry that abandons it, and reports it so a session
    /// recorder can persist the omission (pi's `_omitRecoveryAttempt`, which
    /// writes a `context_edit`). Returns whether a message was removed.
    pub fn omit_last_assistant(&self) -> bool {
        let (removed, origin_sid) = {
            let mut state = lock(&self.inner.state);
            if state.run_active
                || state.lifecycle_transition
                || !matches!(state.messages.last(), Some(llm::Message::Assistant(_)))
            {
                return false;
            }
            state.generation += 1;
            let removed = state.messages.pop();
            (removed, state.session_id.clone())
        };
        let mut event = Event::kind(EventKind::ContextOmitted);
        event.message = removed;
        event.session_id = origin_sid;
        event.session_id_captured = true;
        self.emit(&event);
        true
    }

    /// R49A2-F07: Session- and generation-bound variant of [`Self::omit_last_assistant`].
    /// Removes the trailing assistant message ONLY when `(session_id, generation, messages.len())`
    /// STILL match the exact originating failed turn, returning `Some(new_generation)` on success
    /// or `None` if `/resume B`, reset, or another mutation intervened during retry backoff!
    pub fn omit_last_assistant_if_unchanged(
        &self,
        expected_session_id: &str,
        expected_generation: u64,
        expected_messages: usize,
    ) -> Option<u64> {
        let (removed, origin_sid, new_generation, local_guard) = {
            let mut state = lock(&self.inner.state);
            if state.run_active
                || state.lifecycle_transition
                || state.session_id != expected_session_id
                || state.generation != expected_generation
                || state.messages.len() != expected_messages
                || !matches!(state.messages.last(), Some(llm::Message::Assistant(_)))
            {
                return None;
            }
            state.generation += 1;
            let new_gen = state.generation;
            let removed = state.messages.pop();
            let origin_sid = state.session_id.clone();
            state.lifecycle_transition = true;
            state.lifecycle_transition_owner = Some(thread::current().id());
            let guard = LifecycleTransitionGuard {
                inner: Arc::clone(&self.inner),
                _not_send: std::marker::PhantomData,
            };
            (removed, origin_sid, new_gen, guard)
        };
        let mut event = Event::kind(EventKind::ContextOmitted);
        event.message = removed;
        event.session_id = origin_sid;
        event.session_id_captured = true;
        self.emit(&event);
        drop(local_guard);
        Some(new_generation)
    }

    /// Returns the responder backing this agent.
    ///
    /// Internal services such as context compaction use this to create an
    /// isolated, unrecorded helper turn without changing the live transcript.
    pub fn responder(&self) -> AssistantResponder {
        Arc::clone(&self.inner.responder)
    }

    /// The session id the next request carries.
    pub fn session_id(&self) -> String {
        lock(&self.inner.state).session_id.clone()
    }

    /// A live view of the session id, for listeners that must follow a
    /// session switch.
    pub fn session_id_source(&self) -> SessionId {
        self.inner.session_id.clone()
    }

    /// Moves later requests to another session, as a switch to another
    /// session file does.
    pub fn set_session_id(&self, id: impl Into<String>) {
        let id = id.into();
        let mut state = lock(&self.inner.state);
        if state.session_id != id {
            state.session_id = id.clone();
            state.generation += 1;
        }
        self.inner.session_id.set(id);
    }

    /// Returns a queue handle that does not keep this agent alive.
    #[must_use]
    pub fn weak_follow_up_queue(&self) -> WeakFollowUpQueue {
        WeakFollowUpQueue {
            inner: Arc::downgrade(&self.inner),
        }
    }

    pub fn steer(&self, message: llm::Message) {
        lock(&self.inner.state).steering.push(message);
    }

    pub fn follow_up(&self, message: llm::Message) {
        lock(&self.inner.state).follow_ups.push(message);
    }

    pub fn clear_steering_queue(&self) {
        lock(&self.inner.state).steering.clear();
    }

    pub fn clear_follow_up_queue(&self) {
        lock(&self.inner.state).follow_ups.clear();
    }

    /// Snapshots queued follow-up messages without mutating the queue (for atomic
    /// rollback if session rotation or audit restart fails; R8-17).
    pub fn snapshot_follow_ups(&self) -> Vec<llm::Message> {
        lock(&self.inner.state).follow_ups.clone()
    }

    /// Restores previously snapshotted follow-up messages on failed session rotation (R8-17).
    pub fn restore_follow_ups(&self, follow_ups: Vec<llm::Message>) {
        lock(&self.inner.state).follow_ups = follow_ups;
    }

    /// R26-P1-05: Atomically snapshots BOTH session-scoped queues `(steering, follow_ups)`.
    pub fn snapshot_queues(&self) -> (Vec<llm::Message>, Vec<llm::Message>) {
        let state = lock(&self.inner.state);
        (state.steering.clone(), state.follow_ups.clone())
    }

    /// R26-P1-05: Atomically restores BOTH session-scoped queues `(steering, follow_ups)`.
    pub fn restore_queues(&self, queues: (Vec<llm::Message>, Vec<llm::Message>)) {
        let mut state = lock(&self.inner.state);
        state.steering = queues.0;
        state.follow_ups = queues.1;
    }

    /// R26-P1-05: Atomically clears BOTH session-scoped queues (`steering` + `follow_ups`).
    pub fn clear_all_queues(&self) {
        let mut state = lock(&self.inner.state);
        state.steering.clear();
        state.follow_ups.clear();
    }

    /// Removes and returns queued follow-up messages respecting `follow_up_mode`.
    pub fn take_follow_ups(&self) -> Vec<llm::Message> {
        self.drain_follow_ups()
    }

    /// Pops only the next queued follow-up message, leaving any subsequent
    /// queued follow-ups intact for later turns.
    pub fn pop_next_follow_up(&self) -> Option<llm::Message> {
        let mut state = lock(&self.inner.state);
        if state.follow_ups.is_empty() {
            None
        } else {
            Some(state.follow_ups.remove(0))
        }
    }

    /// Empties both queues and returns what they held, steering first, so an
    /// interface can hand the text back to the user on abort (pi's
    /// `clearQueue`) instead of letting it run after the interrupted turn.
    pub fn take_queued_messages(&self) -> Vec<llm::Message> {
        let mut state = lock(&self.inner.state);
        let mut messages = std::mem::take(&mut state.steering);
        messages.append(&mut state.follow_ups);
        messages
    }

    pub fn has_queued_messages(&self) -> bool {
        let state = lock(&self.inner.state);
        !state.steering.is_empty() || !state.follow_ups.is_empty()
    }

    /// Copies both queues, steering first, without emptying them: an
    /// interface shows what is waiting (pi's pending-messages strip).
    pub fn queued_messages(&self) -> Vec<llm::Message> {
        let state = lock(&self.inner.state);
        state
            .steering
            .iter()
            .chain(state.follow_ups.iter())
            .cloned()
            .collect()
    }

    pub fn queued_message_count(&self) -> usize {
        let state = lock(&self.inner.state);
        state.steering.len() + state.follow_ups.len()
    }

    pub fn abort(&self) {
        // Counted even with nothing running: a caller waiting between runs
        // (a retry's backoff) has no token to cancel but must still stop.
        self.inner.aborts.fetch_add(1, Ordering::SeqCst);
        let cancellation = lock(&self.inner.state).cancellation.clone();
        if let Some(cancellation) = cancellation {
            cancellation.cancel();
        }
    }

    /// The token [`Agent::abort`] cancels for the run in progress, for a
    /// listener that waits on something of its own while the run is still
    /// open. With nothing running it is a token nothing will cancel.
    pub fn run_cancellation(&self) -> CancellationToken {
        lock(&self.inner.state)
            .cancellation
            .clone()
            .unwrap_or_default()
    }

    /// How many times [`Agent::abort`] has been called; a change since an
    /// earlier reading means the user asked to stop in between.
    pub fn abort_count(&self) -> u64 {
        self.inner.aborts.load(Ordering::SeqCst)
    }

    /// Sleeps for `delay`, returning early once [`Agent::abort`] is called.
    pub fn pause(&self, delay: Duration) {
        let since = self.abort_count();
        let deadline = Instant::now() + delay;
        while self.abort_count() == since {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    /// Blocks until the current run, including its `AgentEnd` listeners, has
    /// finished. Returns immediately while idle or when invoked synchronously on
    /// the run's own thread (e.g. from an `AgentEnd` listener, R23-P1-02) OR from
    /// a scoped parallel tool worker thread joined by the active run (R24-P1-02).
    /// R25-P1-06: Reserves an exclusive idle lifecycle transition slot, rejecting concurrent
    /// `prompt`/`continue_run`/compaction/reset/session-switch calls with `AgentError::Busy`
    /// until the returned RAII guard drops.
    pub fn reserve_idle_lifecycle_transition(&self) -> Result<LifecycleTransitionGuard> {
        let mut state = lock(&self.inner.state);
        if state.run_active || state.lifecycle_transition {
            return Err(AgentError::Busy);
        }
        state.lifecycle_transition = true;
        state.lifecycle_transition_owner = Some(thread::current().id());
        Ok(LifecycleTransitionGuard {
            inner: Arc::clone(&self.inner),
            _not_send: std::marker::PhantomData,
        })
    }

    pub fn wait_for_idle(&self) {
        let me = thread::current().id();
        let mut state = lock(&self.inner.state);
        while (state.run_active
            && state.run_owner != Some(me)
            && !state.active_run_threads.contains(&me))
            || (state.lifecycle_transition && state.lifecycle_transition_owner != Some(me))
        {
            state = self
                .inner
                .idle
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    /// Reports whether [`Agent::compact`] would be accepted right now.
    ///
    /// Compaction is allowed while idle and, for a [`PrepareNextTurn`] hook,
    /// on the loop thread between turns. Checking first spares the caller an
    /// expensive summary request that the agent would then refuse.
    #[must_use]
    pub fn can_compact(&self) -> bool {
        lock(&self.inner.state).accepts_compaction()
    }

    pub fn reset(&self) -> Result<()> {
        self.reset_with_reason("")
    }

    pub fn reset_with_reason(&self, reason: impl Into<String>) -> Result<()> {
        let origin_sid = {
            let mut state = lock(&self.inner.state);
            if state.run_active {
                return Err(AgentError::ResetWhileRunning);
            }
            if state.lifecycle_transition {
                return Err(AgentError::Busy);
            }
            state.messages.clear();
            state.generation += 1;
            state.compactions.clear();
            state.steering.clear();
            state.follow_ups.clear();
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.error_message.clear();
            state.last_turn_validated_binding = None;
            state.lifecycle_transition = true;
            state.lifecycle_transition_owner = Some(thread::current().id());
            state.session_id.clone()
        };
        let _guard = LifecycleTransitionGuard {
            inner: Arc::clone(&self.inner),
            _not_send: std::marker::PhantomData,
        };
        let mut event = Event::kind(EventKind::TranscriptReset);
        event.reason = reason.into();
        event.session_id = origin_sid;
        event.session_id_captured = true;
        self.emit(&event);
        Ok(())
    }

    /// Replaces the transcript with a summary marker and retained messages.
    ///
    /// The change is emitted as a single lifecycle event so session recorders
    /// can persist the exact cut rather than replaying the discarded prefix on
    /// the next resume. Like reset, compaction is refused during a live turn,
    /// except from a [`PrepareNextTurn`] hook between turns.
    ///
    /// Callers that computed `kept` from a state snapshot should prefer
    /// [`Agent::compact_if_unchanged`], which refuses to apply a cut that no
    /// longer matches the transcript.
    pub fn compact(
        &self,
        marker: llm::Message,
        kept: Vec<llm::Message>,
        info: CompactionInfo,
    ) -> Result<()> {
        self.apply_compaction(None, None, None, None, marker, kept, info)
    }

    /// [`Agent::compact`] guarded by the transcript length the cut was
    /// computed from. A run that completed in between changes the length, and
    /// applying the stale cut would silently drop its messages.
    pub fn compact_if_unchanged(
        &self,
        expected_messages: usize,
        marker: llm::Message,
        kept: Vec<llm::Message>,
        info: CompactionInfo,
    ) -> Result<()> {
        self.apply_compaction(
            Some(expected_messages),
            None,
            None,
            None,
            marker,
            kept,
            info,
        )
    }

    /// R48A-2-08: Compacts ONLY if the active session identity, transcript generation, AND
    /// message count ALL still match the exact snapshot captured before asynchronous summarization
    /// started (preventing `/resume B` during `/compact` in session A from overwriting session B!).
    pub fn compact_if_unchanged_for_session(
        &self,
        expected_session_id: &str,
        expected_generation: u64,
        expected_messages: usize,
        marker: llm::Message,
        kept: Vec<llm::Message>,
        info: CompactionInfo,
    ) -> Result<()> {
        self.apply_compaction(
            Some(expected_messages),
            Some(expected_session_id),
            Some(expected_generation),
            None,
            marker,
            kept,
            info,
        )
    }

    /// R26-P1-04: Performs [`Agent::compact_if_unchanged`] while the caller ALREADY owns an
    /// active [`LifecycleTransitionGuard`] for this exact agent (keeping the outer transition
    /// reservation intact across compaction, event emission, and any subsequent rollback!).
    pub fn compact_if_unchanged_with_guard(
        &self,
        guard: &LifecycleTransitionGuard,
        expected_messages: usize,
        marker: llm::Message,
        kept: Vec<llm::Message>,
        info: CompactionInfo,
    ) -> Result<()> {
        self.apply_compaction(
            Some(expected_messages),
            None,
            None,
            Some(guard),
            marker,
            kept,
            info,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_compaction(
        &self,
        expected_messages: Option<usize>,
        expected_session_id: Option<&str>,
        expected_generation: Option<u64>,
        held_guard: Option<&LifecycleTransitionGuard>,
        marker: llm::Message,
        kept: Vec<llm::Message>,
        info: CompactionInfo,
    ) -> Result<()> {
        let (local_guard, origin_sid) = {
            let mut state = lock(&self.inner.state);
            if let Some(guard) = held_guard {
                if !Arc::ptr_eq(&guard.inner, &self.inner)
                    || !state.lifecycle_transition
                    || state.lifecycle_transition_owner != Some(thread::current().id())
                {
                    return Err(AgentError::Busy);
                }
            } else if state.lifecycle_transition {
                return Err(AgentError::Busy);
            }
            if !state.accepts_compaction_run_state() {
                return Err(AgentError::CompactWhileRunning);
            }
            if let Some(exp_sid) = expected_session_id
                && state.session_id != exp_sid
            {
                return Err(AgentError::StaleSnapshot {
                    expected: expected_messages.unwrap_or(state.messages.len()),
                    actual: state.messages.len(),
                });
            }
            if let Some(exp_gen) = expected_generation
                && state.generation != exp_gen
            {
                return Err(AgentError::StaleSnapshot {
                    expected: expected_messages.unwrap_or(state.messages.len()),
                    actual: state.messages.len(),
                });
            }
            if let Some(expected) = expected_messages
                && expected != state.messages.len()
            {
                return Err(AgentError::StaleSnapshot {
                    expected,
                    actual: state.messages.len(),
                });
            }
            let mut compacted = Vec::with_capacity(kept.len() + 1);
            compacted.push(marker.clone());
            compacted.extend(kept.iter().cloned());
            state.messages = compacted;
            state.generation += 1;
            state.compactions = vec![info.clone()];
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.error_message.clear();
            state.last_turn_validated_binding = None;
            let origin_sid = state.session_id.clone();
            let guard = if held_guard.is_none() {
                state.lifecycle_transition = true;
                state.lifecycle_transition_owner = Some(thread::current().id());
                Some(LifecycleTransitionGuard {
                    inner: Arc::clone(&self.inner),
                    _not_send: std::marker::PhantomData,
                })
            } else {
                None
            };
            (guard, origin_sid)
        };
        let mut event = Event::kind(EventKind::ContextCompacted);
        event.message = Some(marker);
        event.kept = kept;
        event.compaction = Some(info);
        event.session_id = origin_sid;
        event.session_id_captured = true;
        self.emit(&event);
        drop(local_guard);
        Ok(())
    }

    pub fn prompt(&self, prompt: impl Into<String>) -> Result<()> {
        self.prompt_messages(vec![llm::Message::User(llm::UserMessage::text(
            prompt,
            now_millis(),
        ))])
    }

    /// Sends a staged Auto Mode lifecycle prompt stamped with its exact persisted
    /// `dispatch_id` for crash-safe exactly-once startup recovery (R9-01, R9-08).
    pub fn prompt_with_dispatch_id(
        &self,
        prompt: impl Into<String>,
        dispatch_id: impl Into<String>,
    ) -> Result<()> {
        self.prompt_messages(vec![llm::Message::User(
            llm::UserMessage::text(prompt, now_millis()).with_dispatch_id(dispatch_id),
        )])
    }

    /// Runs a prompt, then any messages queued while it ran but left behind.
    ///
    /// This blocks until the whole sequence, including `AgentEnd` listeners,
    /// has settled, matching `await agent.prompt(...)` followed by pi's
    /// post-run `continue()` loop.
    pub fn prompt_messages(&self, messages: Vec<llm::Message>) -> Result<()> {
        self.run_with(|_| {
            Ok(Some(RunStart {
                messages,
                skip_initial_steering_poll: false,
            }))
        })?;
        self.run_queued_messages()
    }

    /// R49A2-F08: Session- and generation-bound variant of [`Self::prompt_messages`], rejecting
    /// stale submissions with `AgentError::StaleSnapshot` if `/resume B` switched sessions before
    /// the turn started or during pre-turn automatic compaction.
    pub fn prompt_messages_for_session(
        &self,
        expected_session_id: &str,
        expected_generation: u64,
        messages: Vec<llm::Message>,
    ) -> Result<()> {
        self.run_with(|state| {
            if state.session_id != expected_session_id || state.generation != expected_generation {
                return Err(AgentError::StaleSnapshot {
                    expected: state.messages.len(),
                    actual: state.messages.len(),
                });
            }
            Ok(Some(RunStart {
                messages,
                skip_initial_steering_poll: false,
            }))
        })?;
        self.run_queued_messages()
    }

    /// Continues from the current transcript, as pi's `Agent.continue()`.
    ///
    /// After an assistant message the queued steering messages, then the
    /// follow-ups, become the prompt; any other tail resumes as it stands.
    pub fn continue_run(&self) -> Result<()> {
        let steering_mode = self.inner.steering_mode;
        let follow_up_mode = self.inner.follow_up_mode;
        self.run_with(|state| continuation(state, steering_mode, follow_up_mode).map(Some))?;
        self.run_queued_messages()
    }

    /// R49A2-F07: Session- and generation-bound variant of [`Self::continue_run`], ensuring a
    /// delayed retry or overflow recovery never continues a different resumed session!
    pub fn continue_run_for_session(
        &self,
        expected_session_id: &str,
        expected_generation: u64,
    ) -> Result<()> {
        let steering_mode = self.inner.steering_mode;
        let follow_up_mode = self.inner.follow_up_mode;
        self.run_with(|state| {
            if state.session_id != expected_session_id || state.generation != expected_generation {
                return Err(AgentError::StaleSnapshot {
                    expected: state.messages.len(),
                    actual: state.messages.len(),
                });
            }
            continuation(state, steering_mode, follow_up_mode).map(Some)
        })?;
        self.run_queued_messages()
    }

    /// pi's session loops on `agent.continue()` once `prompt()` resolves: the
    /// loop leaves queued messages behind when it stops on an error or abort,
    /// and `AgentEnd` listeners may queue more, so they would otherwise wait
    /// for the next prompt.
    fn run_queued_messages(&self) -> Result<()> {
        let steering_mode = self.inner.steering_mode;
        let follow_up_mode = self.inner.follow_up_mode;
        loop {
            if !lock(&self.inner.state).error_message.is_empty() {
                return Ok(());
            }
            if self.should_yield_before_follow_up() {
                return Ok(());
            }
            let started = self.run_with(|state| {
                if state.steering.is_empty() && state.follow_ups.is_empty() {
                    return Ok(None);
                }
                continuation(state, steering_mode, follow_up_mode).map(Some)
            })?;
            if !started {
                return Ok(());
            }
        }
    }

    /// Claims the run slot and starts a run in one step.
    ///
    /// `prepare` decides what to run while the state is still locked, so a
    /// continuation that drains a queue cannot lose its messages to a busy
    /// agent. Returns `Ok(false)` when `prepare` found nothing to run.
    fn run_with(
        &self,
        prepare: impl FnOnce(&mut InnerState) -> Result<Option<RunStart>>,
    ) -> Result<bool> {
        let (start, cancellation) = {
            let mut state = lock(&self.inner.state);
            if state.run_active || state.lifecycle_transition {
                return Err(AgentError::Busy);
            }
            let Some(start) = prepare(&mut state)? else {
                return Ok(false);
            };
            let cancellation = CancellationToken::default();
            state.run_active = true;
            state.run_owner = Some(thread::current().id());
            state.active_run_session_generation = Some(state.session_generation);
            state.cancellation = Some(cancellation.clone());
            state.streaming_message = None;
            state.error_message.clear();
            (start, cancellation)
        };
        let active = ActiveRun { agent: self };

        let (messages, auth_blocked) = match catch_unwind(AssertUnwindSafe(|| {
            self.run_loop(start, cancellation.clone())
        })) {
            Ok(pair) => pair,
            Err(_) => {
                // pi's handleRunFailure: the failure is reported as a complete
                // final turn so turn-oriented listeners settle their state.
                let mut error = self.error_message("the agent runtime panicked");
                if cancellation.is_cancelled() {
                    error.stop_reason = stream::STOP_ABORTED.to_owned();
                }
                let message = llm::Message::Assistant(Box::new(error));
                self.record_message(message.clone());
                let mut turn_end = Event::kind(EventKind::TurnEnd);
                turn_end.message = Some(message.clone());
                self.emit(&turn_end);
                (vec![message], None)
            }
        };

        // Listeners observing the end of a run see an idle stream state, while
        // the run slot stays claimed until they settle (pi's finishRun).
        {
            let mut state = lock(&self.inner.state);
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.cancellation = None;
        }
        let mut event = Event::kind(EventKind::AgentEnd);
        event.messages = messages;
        self.emit(&event);
        drop(active);
        if let Some(reason) = auth_blocked {
            return Err(AgentError::AuthorizationBlocked(reason));
        }
        Ok(true)
    }

    fn run_loop(
        &self,
        start: RunStart,
        cancellation: CancellationToken,
    ) -> (Vec<llm::Message>, Option<String>) {
        let mut new_messages = Vec::new();
        self.emit(&Event::kind(EventKind::AgentStart));
        self.emit(&Event::kind(EventKind::TurnStart));
        // R10-01: ALWAYS authorize the COMPLETE unanswered trailing User-message suffix in
        // `state.messages` (with exact immutable transcript indices and session ID) TOGETHER with
        // newly supplied `start.messages` on EVERY run entry (`prompt`, `prompt_messages`, AND
        // `continue_run`) so an existing preloaded unauthorized user prompt can NEVER ride into
        // provider context behind a benign new prompt AND newly supplied text can NEVER inherit a
        // historical session seed exemption!
        let is_non_terminal_tool_assistant = |a: &llm::AssistantMessage| -> bool {
            a.content
                .iter()
                .any(|b| matches!(b, llm::ContentBlock::ToolCall(_)))
                || a.stop_reason == "toolUse"
        };
        let collect_trailing_users = |messages: &[llm::Message]| -> Vec<(usize, llm::Message)> {
            let tail_start = messages
                .iter()
                .rposition(|m| matches!(m, llm::Message::Assistant(_)))
                .map_or(0, |idx| idx + 1);
            messages[tail_start..]
                .iter()
                .enumerate()
                .filter(|(_, m)| matches!(m, llm::Message::User(_)))
                .map(|(offset, m)| (tail_start + offset, m.clone()))
                .collect()
        };
        // R10-01 (Round 17): Walk back across the ENTIRE active logical turn — including
        // interleaved User steering messages, ToolResults, and tool-calling Assistants —
        // stopping only at a prior terminal (non-tool) Assistant response! Returns all
        // earlier User prompts in the active logical turn BEFORE `tail_start`.
        let collect_originating_turn_users =
            |messages: &[llm::Message]| -> Vec<(usize, llm::Message)> {
                let tail_start = messages
                    .iter()
                    .rposition(|m| matches!(m, llm::Message::Assistant(_)))
                    .map_or(0, |idx| idx + 1);
                let mut i = messages.len();
                while i > 0 {
                    match &messages[i - 1] {
                        llm::Message::User(_) | llm::Message::ToolResult(_) => i -= 1,
                        llm::Message::Assistant(a) if is_non_terminal_tool_assistant(a) => {
                            i -= 1;
                        }
                        _ => break,
                    }
                }
                let logical_start = i;
                (logical_start..tail_start)
                    .filter(|&idx| matches!(messages[idx], llm::Message::User(_)))
                    .map(|idx| (idx, messages[idx].clone()))
                    .collect()
            };
        let collect_logical_turn_users = |messages: &[llm::Message]| -> Vec<(usize, llm::Message)> {
            let mut out = collect_originating_turn_users(messages);
            out.extend(collect_trailing_users(messages));
            out
        };
        let expected_logical_digest = |sid: &str,
                                       originating: &[(usize, llm::Message)],
                                       existing_trailing: &[(usize, llm::Message)],
                                       pre_len: usize,
                                       appended: &[llm::Message]|
         -> String {
            let mut expected =
                Vec::with_capacity(originating.len() + existing_trailing.len() + appended.len());
            expected.extend(originating.iter().cloned());
            expected.extend(existing_trailing.iter().cloned());
            for (offset, msg) in appended.iter().enumerate() {
                match msg {
                    llm::Message::User(_) => expected.push((pre_len + offset, msg.clone())),
                    llm::Message::Assistant(a) if !is_non_terminal_tool_assistant(a) => {
                        expected.clear();
                    }
                    _ => {}
                }
            }
            trailing_users_digest(sid, &expected)
        };
        let (initial_batch, initial_pre_gen, initial_pre_len) = {
            let state = lock(&self.inner.state);
            let existing_trailing = collect_trailing_users(&state.messages);
            let originating = collect_originating_turn_users(&state.messages);
            let has_in_progress_turn = !originating.is_empty()
                || (start.messages.is_empty() && existing_trailing.is_empty());
            let prior = if has_in_progress_turn {
                state.last_turn_validated_binding.clone()
            } else {
                None
            };
            (
                PendingSendBatch {
                    session_id: state.session_id.clone(),
                    existing_trailing_users: existing_trailing,
                    originating_turn_users: originating,
                    new_messages: start.messages.clone(),
                    pre_append_len: state.messages.len(),
                    prior_validated: prior,
                },
                state.generation,
                state.messages.len(),
            )
        };
        // Round 17 P1 fix: clone the hook into a separate local BEFORE `if let` so the
        // `before_executor_send` mutex guard drops BEFORE calling the hook or emitting `TurnEnd`
        // (eliminating reentrant hook self-deadlock!).
        let initial_send_hook = lock(&self.inner.before_executor_send).clone();
        let mut last_validated_binding: Option<ValidatedSendBinding> =
            if let Some(hook) = initial_send_hook {
                match hook(&initial_batch, &cancellation) {
                    Ok(binding) => Some(binding),
                    Err(reason) => {
                        // R9-01 + R10-01 + R10-08: Engine-level final authorization boundary rejected
                        // `start.messages` (INCLUDING empty continuations when an outstanding scope
                        // block exists!). Record ZERO messages, perform ZERO executor calls, and return
                        // an explicit AuthorizationBlocked failure!
                        lock(&self.inner.state).error_message = reason.clone();
                        let mut blocked = self.error_message(&reason);
                        blocked.stop_reason = stream::STOP_ABORTED.to_owned();
                        let mut turn_end = Event::kind(EventKind::TurnEnd);
                        turn_end.message = Some(llm::Message::Assistant(Box::new(blocked.clone())));
                        self.emit(&turn_end);
                        new_messages.push(llm::Message::Assistant(Box::new(blocked)));
                        return (new_messages, Some(reason));
                    }
                }
            } else {
                None
            };
        let mut validated_generation: Option<u64> = None;
        // R10-01 (Round 16/17): Compute expected post-append logical-turn digest deterministically
        // from the validated batch BEFORE emitting synchronous `record_message` callbacks so
        // any listener calling `set_context` cannot overwrite the validated binding digest!
        let expected_initial_digest = expected_logical_digest(
            &initial_batch.session_id,
            &initial_batch.originating_turn_users,
            &initial_batch.existing_trailing_users,
            initial_pre_len,
            &start.messages,
        );
        for message in start.messages {
            self.record_message(message.clone());
            new_messages.push(message);
        }
        if let Some(ref mut binding) = last_validated_binding {
            let (live_gen, live_sid, live_digest) = {
                let state = lock(&self.inner.state);
                let sid = state.session_id.clone();
                let logical = collect_logical_turn_users(&state.messages);
                let digest = trailing_users_digest(&sid, &logical);
                (state.generation, sid, digest)
            };
            if live_gen != initial_pre_gen
                || live_sid != initial_batch.session_id
                || live_digest != expected_initial_digest
            {
                let reason = "Executor request blocked: transcript was replaced or mutated concurrently while recording authorized prompt messages.".to_owned();
                lock(&self.inner.state).error_message = reason.clone();
                let mut blocked = self.error_message(&reason);
                blocked.stop_reason = stream::STOP_ABORTED.to_owned();
                let mut turn_end = Event::kind(EventKind::TurnEnd);
                turn_end.message = Some(llm::Message::Assistant(Box::new(blocked.clone())));
                self.emit(&turn_end);
                new_messages.push(llm::Message::Assistant(Box::new(blocked)));
                return (new_messages, Some(reason));
            }
            binding.trailing_users_digest = expected_initial_digest;
            lock(&self.inner.state).last_turn_validated_binding = Some(binding.clone());
            validated_generation = Some(initial_pre_gen);
        }
        // A message steered while the prompt was being submitted rides along
        // with it rather than waiting for the first response.
        let mut pending = if start.skip_initial_steering_poll {
            Vec::new()
        } else {
            self.drain_steering()
        };
        let mut last_turn: Option<(llm::Message, Vec<llm::Message>)> = None;

        // Outer loop: resumes when follow-ups arrive after the agent would stop.
        loop {
            let mut has_more_tool_calls = true;

            // Inner loop: tool calls and steering messages.
            while has_more_tool_calls || !pending.is_empty() {
                if let Some((message, tool_results)) = last_turn.take() {
                    if let llm::Message::Assistant(message) = &message {
                        self.prepare_next_turn(&CompletedTurn {
                            message,
                            tool_results: &tool_results,
                            new_messages: &new_messages,
                        });
                    }
                    // Preparation can be long-running (compaction, say), so
                    // pick up steering queued meanwhile. Only poll again when
                    // the earlier poll came back empty: one-at-a-time mode
                    // would otherwise deliver two messages in this turn.
                    if pending.is_empty() {
                        pending = self.drain_steering();
                    }
                    self.emit(&Event::kind(EventKind::TurnStart));
                }
                // R10-01 (Round 15/16/17) + R10-08: Run `before_executor_send` BEFORE EVERY
                // `request_assistant` call WITH the complete logical turn's originating + trailing
                // user messages AND invalidate any local `last_validated_binding` if `set_context`
                // bumped `state.generation` or cleared `state.last_turn_validated_binding` in a
                // post-tool `ToolResult` or `TurnEnd` callback!
                let (loop_pre_gen, loop_sid, expected_loop_digest) = {
                    let state = lock(&self.inner.state);
                    let sid = state.session_id.clone();
                    if validated_generation != Some(state.generation)
                        || state.last_turn_validated_binding.is_none()
                    {
                        last_validated_binding = None;
                        validated_generation = None;
                    }
                    let existing_trailing = collect_trailing_users(&state.messages);
                    let originating = collect_originating_turn_users(&state.messages);
                    let pre_len = state.messages.len();
                    let exp_digest = expected_logical_digest(
                        &sid,
                        &originating,
                        &existing_trailing,
                        pre_len,
                        &pending,
                    );
                    let tx_gen = state.generation;
                    drop(state);
                    // Round 17 P1 fix: clone hook BEFORE `if let` so mutex drops before callback/TurnEnd!
                    let loop_send_hook = lock(&self.inner.before_executor_send).clone();
                    if let Some(hook) = loop_send_hook {
                        let loop_batch = PendingSendBatch {
                            session_id: sid.clone(),
                            existing_trailing_users: existing_trailing,
                            originating_turn_users: originating,
                            new_messages: pending.clone(),
                            pre_append_len: pre_len,
                            prior_validated: last_validated_binding.clone(),
                        };
                        match hook(&loop_batch, &cancellation) {
                            Ok(binding) => {
                                last_validated_binding = Some(binding);
                            }
                            Err(reason) => {
                                lock(&self.inner.state).error_message = reason.clone();
                                let mut blocked = self.error_message(&reason);
                                blocked.stop_reason = stream::STOP_ABORTED.to_owned();
                                let mut turn_end = Event::kind(EventKind::TurnEnd);
                                turn_end.message =
                                    Some(llm::Message::Assistant(Box::new(blocked.clone())));
                                self.emit(&turn_end);
                                new_messages.push(llm::Message::Assistant(Box::new(blocked)));
                                return (new_messages, Some(reason));
                            }
                        }
                    }
                    (tx_gen, sid, exp_digest)
                };
                for message in pending.drain(..) {
                    self.record_message(message.clone());
                    new_messages.push(message);
                }
                if let Some(ref mut binding) = last_validated_binding {
                    let (live_gen, live_sid, live_digest) = {
                        let state = lock(&self.inner.state);
                        let sid = state.session_id.clone();
                        let logical = collect_logical_turn_users(&state.messages);
                        let digest = trailing_users_digest(&sid, &logical);
                        (state.generation, sid, digest)
                    };
                    if live_gen != loop_pre_gen
                        || live_sid != loop_sid
                        || live_digest != expected_loop_digest
                    {
                        let reason = "Executor request blocked: transcript was replaced or mutated concurrently while recording turn messages.".to_owned();
                        lock(&self.inner.state).error_message = reason.clone();
                        let mut blocked = self.error_message(&reason);
                        blocked.stop_reason = stream::STOP_ABORTED.to_owned();
                        let mut turn_end = Event::kind(EventKind::TurnEnd);
                        turn_end.message = Some(llm::Message::Assistant(Box::new(blocked.clone())));
                        self.emit(&turn_end);
                        new_messages.push(llm::Message::Assistant(Box::new(blocked)));
                        return (new_messages, Some(reason));
                    }
                    binding.trailing_users_digest = expected_loop_digest;
                    lock(&self.inner.state).last_turn_validated_binding = Some(binding.clone());
                    validated_generation = Some(loop_pre_gen);
                }

                let assistant = if cancellation.is_cancelled() {
                    let mut aborted = self.error_message("Request was aborted");
                    aborted.stop_reason = stream::STOP_ABORTED.to_owned();
                    aborted
                } else {
                    // Run `before_request` (tool refresh) BEFORE freezing the exact request
                    // snapshot and verifying admission/budget so NO mutation can slip between
                    // authorization binding verification and `responder(...)` (R10-01 Round 15/16)!
                    let before_request = lock(&self.inner.before_request).clone();
                    if let Some(hook) = before_request {
                        let model = lock(&self.inner.state).model.clone();
                        let _ = catch_unwind(AssertUnwindSafe(|| hook(&model, &cancellation)));
                    }
                    let (
                        req_model,
                        req_context,
                        req_thinking,
                        req_auth,
                        req_session_id,
                        req_trailing_digest,
                        req_gen,
                    ) = {
                        let s = lock(&self.inner.state);
                        let sid = s.session_id.clone();
                        let logical = collect_logical_turn_users(&s.messages);
                        let digest = trailing_users_digest(&sid, &logical);
                        (
                            s.model.clone(),
                            llm::Context {
                                system_prompt: s.system_prompt.clone(),
                                messages: s.messages.clone(),
                                tools: s.tools.iter().map(Tool::llm_tool).collect(),
                            },
                            s.thinking_level.clone(),
                            s.required_auth,
                            sid,
                            digest,
                            s.generation,
                        )
                    };
                    if let Some(ref binding) = last_validated_binding
                        && (req_gen != loop_pre_gen
                            || req_session_id != loop_sid
                            || binding.trailing_users_digest != req_trailing_digest)
                    {
                        let reason = "Executor request blocked: transcript or session changed concurrently between authorization and provider admission.".to_owned();
                        lock(&self.inner.state).error_message = reason.clone();
                        let mut blocked = self.error_message(&reason);
                        blocked.stop_reason = stream::STOP_ABORTED.to_owned();
                        let mut turn_end = Event::kind(EventKind::TurnEnd);
                        turn_end.message = Some(llm::Message::Assistant(Box::new(blocked.clone())));
                        self.emit(&turn_end);
                        new_messages.push(llm::Message::Assistant(Box::new(blocked)));
                        return (new_messages, Some(reason));
                    }
                    // R10-01 + R11-02: Verify mission authorization revision binding AND reserve
                    // executor/audit/specialist request budget immediately before EVERY
                    // `request_assistant` send (including post-tool continuations inside one turn!)
                    // and settle usage atomically upon return!
                    // Round 17 P1 fix: clone hook BEFORE `if let` so mutex drops before hook/TurnEnd!
                    let req_hook_opt = lock(&self.inner.before_provider_request).clone();
                    let request_lease = if let Some(req_hook) = req_hook_opt {
                        match req_hook(
                            &req_model,
                            req_auth,
                            last_validated_binding.as_ref(),
                            &req_session_id,
                            &cancellation,
                        ) {
                            Ok(lease) => Some(lease),
                            Err(reason) => {
                                lock(&self.inner.state).error_message = reason.clone();
                                let mut blocked = self.error_message(&reason);
                                blocked.stop_reason = stream::STOP_ABORTED.to_owned();
                                let mut turn_end = Event::kind(EventKind::TurnEnd);
                                turn_end.message =
                                    Some(llm::Message::Assistant(Box::new(blocked.clone())));
                                self.emit(&turn_end);
                                new_messages.push(llm::Message::Assistant(Box::new(blocked)));
                                return (new_messages, Some(reason));
                            }
                        }
                    } else {
                        None
                    };
                    let req_accounting_provider = req_model.provider.clone();
                    let req_accounting_model = req_model.id.clone();
                    let mut msg = self.request_assistant_with_snapshot(
                        req_model,
                        req_context,
                        req_thinking,
                        req_auth,
                        req_session_id,
                        cancellation.clone(),
                    );
                    if let Some(lease) = request_lease {
                        // R24-P1-01: Stamp canonical logical `(provider, model)` matching the
                        // executor accounting lease/journal so gateway-routed wire model rewrites
                        // (e.g., Aperture `claude` -> `anthropic/claude`) reconcile identically!
                        msg.accounting_provider = Some(req_accounting_provider);
                        msg.accounting_model = Some(req_accounting_model);
                        if let Some(att_id) = lease.attempt_id() {
                            msg.accounting_attempt_id = Some(att_id.to_owned());
                        }
                        match lease.settle(&msg.usage) {
                            Ok(seq_opt) => {
                                msg.accounting_journal_seq = seq_opt;
                            }
                            Err(settle_err) => {
                                // R11-02: Durable executor attempt journal write failed!
                                // Stop immediately with non-retryable `STOP_ABORTED` so
                                // `turns::run_message` NEVER strips the attempt or retries
                                // without durable accounting!
                                lock(&self.inner.state).error_message = settle_err.clone();
                                msg.stop_reason = stream::STOP_ABORTED.to_owned();
                                msg.error_message = settle_err.clone();
                                self.record_message(llm::Message::Assistant(Box::new(msg.clone())));
                                new_messages.push(llm::Message::Assistant(Box::new(msg.clone())));
                                let mut turn_end = Event::kind(EventKind::TurnEnd);
                                turn_end.message = Some(llm::Message::Assistant(Box::new(msg)));
                                self.emit(&turn_end);
                                return (new_messages, Some(settle_err));
                            }
                        }
                    }
                    msg
                };
                let is_terminal = matches!(
                    assistant.stop_reason.as_str(),
                    stream::STOP_ERROR | stream::STOP_ABORTED
                );
                self.record_message(llm::Message::Assistant(Box::new(assistant.clone())));
                new_messages.push(llm::Message::Assistant(Box::new(assistant.clone())));

                let mut tool_results = Vec::new();
                has_more_tool_calls = false;
                if !is_terminal {
                    let calls = tool_calls(&assistant);
                    if !calls.is_empty() {
                        let outcomes = if assistant.stop_reason == stream::STOP_LENGTH {
                            self.fail_truncated_tool_calls(calls)
                        } else {
                            self.execute_tool_calls(calls, cancellation.clone())
                        };
                        // A batch ends the run only when every result asked
                        // for it; an error result is the model's cue to retry.
                        has_more_tool_calls =
                            !outcomes.iter().all(|outcome| outcome.result.terminate);
                        for outcome in outcomes {
                            let message = outcome.as_message();
                            self.record_message(message.clone());
                            new_messages.push(message.clone());
                            tool_results.push(message);
                        }
                    }
                }

                let mut turn_end = Event::kind(EventKind::TurnEnd);
                turn_end.message = Some(llm::Message::Assistant(Box::new(assistant)));
                turn_end.messages = tool_results;
                self.emit(&turn_end);
                // Stopping here rather than at the next request spares an
                // already-cancelled run a wasted round trip and a spurious
                // empty assistant message.
                if is_terminal || cancellation.is_cancelled() {
                    return (new_messages, None);
                }
                last_turn = turn_end
                    .message
                    .take()
                    .map(|message| (message, std::mem::take(&mut turn_end.messages)));
                pending = self.drain_steering();
            }

            // The agent would stop here; follow-ups reopen the inner loop unless
            // a caller-installed yield hook (e.g. Auto Mode mid-Ralph checkpoints)
            // asks to inspect them while the agent is idle.
            if self.should_yield_before_follow_up() {
                break;
            }
            let follow_ups = self.drain_follow_ups();
            if follow_ups.is_empty() {
                break;
            }
            pending = follow_ups;
        }
        // Clear retained turn binding once the logical turn has completed cleanly without error.
        lock(&self.inner.state).last_turn_validated_binding = None;
        (new_messages, None)
    }

    fn prepare_next_turn(&self, turn: &CompletedTurn<'_>) {
        let Some(hook) = lock(&self.inner.prepare_next_turn).clone() else {
            return;
        };
        lock(&self.inner.state).turn_preparation = Some(thread::current().id());
        let outcome = catch_unwind(AssertUnwindSafe(|| hook(self, turn)));
        lock(&self.inner.state).turn_preparation = None;
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    }

    fn request_assistant_with_snapshot(
        &self,
        model: llm::Model,
        context: llm::Context,
        thinking_level: String,
        required_auth: Option<crate::catalog::AuthMechanism>,
        session_id: String,
        cancellation: CancellationToken,
    ) -> llm::AssistantMessage {
        let event_agent = self.clone();
        let assistant_event_listener: AssistantEventListener = Arc::new(move |event| {
            event_agent.forward_assistant_event(event);
        });
        let steering_agent = self.clone();
        let has_steering: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || steering_agent.has_queued_messages());
        let activity = self.activity_tracker();
        let response = catch_unwind(AssertUnwindSafe(|| {
            crate::providers::with_activity_tracker(activity, || {
                (self.inner.responder)(
                    &model,
                    &context,
                    RequestOptions {
                        cancellation: cancellation.clone(),
                        thinking_level,
                        thinking_budgets: None,
                        temperature: None,
                        max_tokens: None,
                        tool_choice: None,
                        cache_retention: self.inner.cache_retention,
                        session_id,
                        assistant_event_listener: Some(assistant_event_listener),
                        required_auth,
                        has_steering: Some(has_steering),
                    },
                )
            })
        }));
        match response {
            Ok(Ok(mut message)) => {
                if message.auth_mechanism.is_none() {
                    message.auth_mechanism = required_auth.map(|m| m.as_str().to_owned());
                }
                message
            }
            Ok(Err(error)) => self.error_message(&error),
            Err(_) => self.error_message("provider streamer panicked"),
        }
    }

    /// pi's `failToolCallsFromTruncatedMessage`: streamed arguments are
    /// finalized by a lenient JSON salvage parser, so a `length` stop can
    /// yield calls that parse and validate yet are silently incomplete. None
    /// of them is safe to run; each gets an error result so the model
    /// re-issues them.
    fn fail_truncated_tool_calls(&self, calls: Vec<llm::ToolCall>) -> Vec<ToolOutcome> {
        calls
            .into_iter()
            .map(|call| {
                self.tool_started(&call);
                let message = format!(
                    "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                    call.name
                );
                let outcome = ToolOutcome::error(call, message);
                self.tool_ended(&outcome);
                outcome
            })
            .collect()
    }

    fn execute_tool_calls(
        &self,
        calls: Vec<llm::ToolCall>,
        cancellation: CancellationToken,
    ) -> Vec<ToolOutcome> {
        if calls.is_empty() {
            return Vec::new();
        }
        let tools = lock(&self.inner.state).tools.clone();
        let external = lock(&self.inner.external_tools).clone();
        let mut prepared = Vec::new();
        let mut outcomes = Vec::new();
        let is_file_edit_tool = |name: &str| {
            let low = name.to_ascii_lowercase();
            matches!(
                low.as_str(),
                "write"
                    | "edit"
                    | "multiedit"
                    | "notebookedit"
                    | "patch"
                    | "apply_patch"
                    | "create_file"
                    | "write_file"
                    | "edit_file"
                    | "replace_file_content"
                    | "multi_replace_file_content"
            ) || low.ends_with("_write")
                || low.ends_with("_edit")
                || low.ends_with("_multiedit")
                || low.contains("file_change")
                || low.contains("filechange")
        };
        let has_batched_edits = calls.len() > 1 && calls.iter().any(|c| is_file_edit_tool(&c.name));
        let sequential = has_batched_edits
            || self.inner.tool_execution == ToolExecutionMode::Sequential
            || calls.iter().any(|call| {
                // A call an outside agent made is its family's, whatever
                // tool of this session shares its name.
                external
                    .iter()
                    .find(|family| !family.name.is_empty() && call.name.starts_with(&family.name))
                    .or_else(|| tools.iter().find(|tool| tool.name == call.name))
                    .is_some_and(|tool| tool.execution_mode == Some(ToolExecutionMode::Sequential))
            });

        if sequential {
            // B01: Emit `tool_started` IMMEDIATELY before executing EACH sequential tool call
            // (never batching all starts upfront!) so pre-edit ownership checks validate the
            // actual on-disk preimage right before each mutation!
            for (index, call) in calls.into_iter().enumerate() {
                self.tool_started(&call);
                match prepare_tool_call(&tools, &external, call) {
                    Ok(prepared_call) => {
                        let outcome =
                            self.execute_prepared_tool(prepared_call, cancellation.clone());
                        self.tool_ended(&outcome);
                        outcomes.push((index, outcome));
                    }
                    Err(outcome) => {
                        self.tool_ended(&outcome);
                        outcomes.push((index, *outcome));
                    }
                }
            }
        } else {
            for (index, call) in calls.into_iter().enumerate() {
                self.tool_started(&call);
                match prepare_tool_call(&tools, &external, call) {
                    Ok(prepared_call) => prepared.push((index, prepared_call)),
                    Err(outcome) => {
                        self.tool_ended(&outcome);
                        outcomes.push((index, *outcome));
                    }
                }
            }
            struct ParallelToolThreadGuard {
                agent: Agent,
                tid: ThreadId,
            }
            impl Drop for ParallelToolThreadGuard {
                fn drop(&mut self) {
                    lock(&self.agent.inner.state)
                        .active_run_threads
                        .remove(&self.tid);
                }
            }
            let mut handles = Vec::new();
            for (index, prepared_call) in prepared {
                let agent = self.clone();
                let cancellation = cancellation.clone();
                handles.push((
                    index,
                    thread::spawn(move || {
                        // R24-P1-02: Register this worker thread so listeners on `ToolExecutionUpdate`
                        // / `ToolExecutionEnd` calling `wait_for_idle()` return immediately instead
                        // of deadlocking against the run owner's `handle.join()`!
                        let tid = thread::current().id();
                        lock(&agent.inner.state).active_run_threads.insert(tid);
                        let _run_thread_guard = ParallelToolThreadGuard {
                            agent: agent.clone(),
                            tid,
                        };
                        let outcome = agent.execute_prepared_tool(prepared_call, cancellation);
                        agent.tool_ended(&outcome);
                        outcome
                    }),
                ));
            }
            for (index, handle) in handles {
                let outcome = handle.join().unwrap_or_else(|_| {
                    ToolOutcome::error(
                        llm::ToolCall {
                            id: "unknown".to_owned(),
                            name: "unknown".to_owned(),
                            arguments: BTreeMap::new(),
                            thought_signature: String::new(),
                            namespace: String::new(),
                        },
                        "tool worker panicked",
                    )
                });
                outcomes.push((index, outcome));
            }
        }
        outcomes.sort_by_key(|(index, _)| *index);
        outcomes.into_iter().map(|(_, outcome)| outcome).collect()
    }

    fn execute_prepared_tool(
        &self,
        prepared: PreparedToolCall,
        cancellation: CancellationToken,
    ) -> ToolOutcome {
        if cancellation.is_cancelled() {
            return ToolOutcome::error(prepared.call, "Operation aborted");
        }
        let accepting_updates = Arc::new(AtomicBool::new(true));
        let update_agent = self.clone();
        let update_call = prepared.call.clone();
        let accepting = accepting_updates.clone();
        let update = Arc::new(move |result: ToolResult| {
            if accepting.load(Ordering::Acquire) {
                let mut event = Event::kind(EventKind::ToolExecutionUpdate);
                event.tool_call_id = update_call.id.clone();
                event.tool_name = update_call.name.clone();
                event.arguments = update_call.arguments.clone();
                event.result = Some(result);
                update_agent.emit(&event);
            }
        });
        let execution = catch_unwind(AssertUnwindSafe(|| {
            (prepared.tool.execute)(
                cancellation,
                prepared.call.id.clone(),
                prepared.arguments,
                update,
            )
        }));
        accepting_updates.store(false, Ordering::Release);
        match execution {
            Ok(Ok(result)) => ToolOutcome {
                call: prepared.call,
                result,
                is_error: false,
            },
            Ok(Err(error)) => ToolOutcome::error(prepared.call, error),
            Err(_) => ToolOutcome::error(prepared.call, "tool panicked"),
        }
    }

    fn tool_started(&self, call: &llm::ToolCall) {
        lock(&self.inner.state)
            .pending_tool_calls
            .insert(call.id.clone());
        let mut event = Event::kind(EventKind::ToolExecutionStart);
        event.tool_call_id = call.id.clone();
        event.tool_name = call.name.clone();
        event.arguments = call.arguments.clone();
        self.emit(&event);
    }

    fn tool_ended(&self, outcome: &ToolOutcome) {
        lock(&self.inner.state)
            .pending_tool_calls
            .remove(&outcome.call.id);
        let mut event = Event::kind(EventKind::ToolExecutionEnd);
        event.tool_call_id = outcome.call.id.clone();
        event.tool_name = outcome.call.name.clone();
        event.arguments = outcome.call.arguments.clone();
        event.result = Some(outcome.result.clone());
        event.is_error = outcome.is_error;
        self.emit(&event);
    }

    fn record_message(&self, message: llm::Message) {
        let Some(assistant_was_streamed) = ({
            let mut state = lock(&self.inner.state);
            if let Some(expected_gen) = state.active_run_session_generation
                && state.session_generation != expected_gen
            {
                // R25-P1-06: Session changed asynchronously; refuse to record a stale
                // message into another session's history or recorder!
                state.streaming_message = None;
                None
            } else {
                let assistant_was_streamed = matches!(&message, llm::Message::Assistant(_))
                    && matches!(state.streaming_message, Some(StreamingMessage::Partial(_)));
                state.streaming_message = Some(StreamingMessage::Whole(message.clone()));
                Some(assistant_was_streamed)
            }
        }) else {
            return;
        };
        let mut event = Event::kind(EventKind::MessageStart);
        event.message = Some(message);
        if !assistant_was_streamed {
            self.emit(&event);
        }
        let committed_sid = {
            let mut state = lock(&self.inner.state);
            if let Some(expected_gen) = state.active_run_session_generation
                && state.session_generation != expected_gen
            {
                state.streaming_message = None;
                None
            } else {
                let message = event
                    .message
                    .as_ref()
                    .expect("the recorded message was just attached");
                state.messages.push(message.clone());
                state.streaming_message = None;
                if let llm::Message::Assistant(assistant) = message
                    && !assistant.error_message.is_empty()
                {
                    state.error_message = assistant.error_message.clone();
                }
                Some(state.session_id.clone())
            }
        };
        let Some(origin_sid) = committed_sid else {
            return;
        };
        event.kind = EventKind::MessageEnd;
        event.assistant_was_streamed = assistant_was_streamed;
        event.session_id = origin_sid;
        event.session_id_captured = true;
        self.emit(&event);
    }

    fn forward_assistant_event(&self, assistant_event: stream::AssistantMessageEvent) {
        if let Some(partial) = assistant_event
            .partial
            .clone()
            .or_else(|| assistant_event.terminal_message())
        {
            lock(&self.inner.state).streaming_message = Some(StreamingMessage::Partial(partial));
        }
        let mut event = Event::kind(if assistant_event.event_type == stream::EVENT_START {
            EventKind::MessageStart
        } else {
            EventKind::MessageUpdate
        });
        // The snapshot stays behind the event's shared `partial`: building a
        // `Message` here would deep-copy the whole reply on every delta.
        event.assistant_event = Some(assistant_event);
        self.emit(&event);
    }

    fn drain_steering(&self) -> Vec<llm::Message> {
        drain(
            &mut lock(&self.inner.state).steering,
            self.inner.steering_mode,
        )
        .unwrap_or_default()
    }

    fn drain_follow_ups(&self) -> Vec<llm::Message> {
        drain(
            &mut lock(&self.inner.state).follow_ups,
            self.inner.follow_up_mode,
        )
        .unwrap_or_default()
    }

    fn error_message(&self, message: impl AsRef<str>) -> llm::AssistantMessage {
        let model = lock(&self.inner.state).model.clone();
        llm::AssistantMessage::error(
            model.api,
            model.provider,
            model.id,
            message.as_ref(),
            now_millis(),
        )
    }

    fn emit(&self, event: &Event) {
        let mut stamped = event.clone();
        // R31-P1-04: ONLY fill in the fallback live session ID when the producer did NOT already
        // capture an originating session ID (preserving explicitly empty `""` origins so events
        // created before/without a session are NEVER misattributed to a later attached session!).
        if !stamped.session_id_captured && stamped.session_id.is_empty() {
            stamped.session_id = self.inner.session_id.get();
            stamped.session_id_captured = true;
        }
        let tid = std::thread::current().id();
        {
            let mut map = lock(&self.inner.event_deferrals);
            if let Some(state) = map.get_mut(&tid) {
                if let Some(&top_guard_id) = state.active_guards.last() {
                    state.entries.push(DeferredEntry {
                        owner_guard_id: Some(top_guard_id),
                        event: stamped,
                    });
                    return;
                }
                if state.flushing {
                    state.flush_queue.push_back(stamped);
                    return;
                }
            }
        }
        self.emit_immediate(&stamped);
    }

    /// R31-P1-04: Drains the current thread's FIFO `flush_queue` one event at a time strictly
    /// outside `event_deferrals`, ensuring reentrant listener emissions append at the back and
    /// NEVER overtake buffered events (`[A, B, C]`, never `[A, C, B]`)!
    fn drain_thread_flush_queue(&self, thread_id: ThreadId) {
        let _cleanup = FlushQueueCleanupGuard {
            inner: Arc::clone(&self.inner),
            thread_id,
        };
        loop {
            let next_event = {
                let mut map = lock(&self.inner.event_deferrals);
                let ev = map
                    .get_mut(&thread_id)
                    .and_then(|state| state.flush_queue.pop_front());
                if ev.is_none()
                    && let Some(state) = map.get_mut(&thread_id)
                {
                    state.flushing = false;
                    if state.active_guards.is_empty() && state.entries.is_empty() {
                        map.remove(&thread_id);
                    }
                }
                ev
            };
            let Some(ev) = next_event else {
                break;
            };
            self.emit_immediate(&ev);
        }
    }

    fn emit_immediate(&self, event: &Event) {
        let listeners = lock(&self.inner.listeners)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for listener in listeners {
            if catch_unwind(AssertUnwindSafe(|| listener(event))).is_err()
                && !self
                    .inner
                    .listener_panic_reported
                    .swap(true, Ordering::Relaxed)
            {
                eprintln!(
                    "goshcoder: an agent event listener panicked while handling {:?}; later listener panics are dropped silently",
                    event.kind
                );
            }
        }
    }
}

/// pi's `Agent.continue()`: after an assistant message the queued steering
/// messages, then the follow-ups, become the prompt; any other tail resumes
/// as it stands.
fn continuation(
    state: &mut InnerState,
    steering_mode: QueueMode,
    follow_up_mode: QueueMode,
) -> Result<RunStart> {
    let Some(last) = state.messages.last() else {
        return Err(AgentError::EmptyTranscript);
    };
    if last.role() != "assistant" {
        return Ok(RunStart {
            messages: Vec::new(),
            skip_initial_steering_poll: false,
        });
    }
    if let Some(messages) = drain(&mut state.steering, steering_mode) {
        return Ok(RunStart {
            messages,
            skip_initial_steering_poll: true,
        });
    }
    if let Some(messages) = drain(&mut state.follow_ups, follow_up_mode) {
        return Ok(RunStart {
            messages,
            skip_initial_steering_poll: false,
        });
    }
    Err(AgentError::CannotContinue("assistant".to_owned()))
}

fn tool_calls(assistant: &llm::AssistantMessage) -> Vec<llm::ToolCall> {
    assistant
        .content
        .iter()
        .filter_map(|block| match block {
            llm::ContentBlock::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect()
}

struct PreparedToolCall {
    call: llm::ToolCall,
    tool: Tool,
    arguments: BTreeMap<String, Value>,
}

#[derive(Clone)]
struct ToolOutcome {
    call: llm::ToolCall,
    result: ToolResult,
    is_error: bool,
}

impl ToolOutcome {
    fn error(call: llm::ToolCall, message: impl Into<String>) -> Self {
        Self {
            call,
            result: ToolResult::text(message),
            is_error: true,
        }
    }

    fn as_message(&self) -> llm::Message {
        llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
            role: "toolResult".to_owned(),
            tool_call_id: self.call.id.clone(),
            tool_name: self.call.name.clone(),
            content: self.result.content.clone(),
            details: self.result.details.clone(),
            usage: self.result.usage.clone(),
            added_tool_names: self.result.added_tool_names.clone(),
            is_error: self.is_error,
            timestamp: now_millis(),
        }))
    }
}

fn prepare_tool_call(
    tools: &[Tool],
    external: &[Tool],
    call: llm::ToolCall,
) -> std::result::Result<PreparedToolCall, Box<ToolOutcome>> {
    // A call an outside agent already made: its executor reports the result.
    if let Some(family) = external
        .iter()
        .find(|family| !family.name.is_empty() && call.name.starts_with(&family.name))
    {
        return Ok(PreparedToolCall {
            arguments: call.arguments.clone(),
            tool: family.clone(),
            call,
        });
    }
    let Some(tool) = tools.iter().find(|tool| tool.name == call.name).cloned() else {
        let message = format!("Tool {} not found", call.name);
        return Err(Box::new(ToolOutcome::error(call, message)));
    };
    let arguments = tool.prepare_arguments.as_ref().map_or_else(
        || call.arguments.clone(),
        |prepare| prepare(call.arguments.clone()),
    );
    match validate_arguments(&tool.parameters, arguments) {
        Ok(arguments) => Ok(PreparedToolCall {
            call,
            tool,
            arguments,
        }),
        Err(error) => Err(Box::new(ToolOutcome::error(
            call,
            format!("validation failed: {error}"),
        ))),
    }
}

/// Supports the object/property subset used by GoshCoder's built-in tools,
/// including numeric coercion from model-generated JSON strings.
fn validate_arguments(
    schema: &Value,
    mut arguments: BTreeMap<String, Value>,
) -> std::result::Result<BTreeMap<String, Value>, String> {
    let Value::Object(schema) = schema else {
        return Ok(arguments);
    };
    if schema
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "object")
    {
        return Err("tool schema must describe an object".to_owned());
    }
    for required in schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if !arguments.contains_key(required) {
            return Err(format!("{required:?} is required"));
        }
    }
    let Some(Value::Object(properties)) = schema.get("properties") else {
        return Ok(arguments);
    };
    for (name, property) in properties {
        let Some(value) = arguments.get(name).cloned() else {
            continue;
        };
        let kind = property.get("type").and_then(Value::as_str);
        let coerced = match kind {
            Some("number") => coerce_number(value, false)?,
            Some("integer") => coerce_number(value, true)?,
            Some("string") if !value.is_string() => {
                return Err(format!("{name:?} must be a string"));
            }
            Some("boolean") if !value.is_boolean() => {
                return Err(format!("{name:?} must be a boolean"));
            }
            Some("array") if !value.is_array() => {
                return Err(format!("{name:?} must be an array"));
            }
            Some("object") if !value.is_object() => {
                return Err(format!("{name:?} must be an object"));
            }
            _ => value,
        };
        arguments.insert(name.clone(), coerced);
    }
    Ok(arguments)
}

fn coerce_number(value: Value, integer: bool) -> std::result::Result<Value, String> {
    if let Some(number) = value.as_f64() {
        if integer && number.fract() != 0.0 {
            return Err("value must be an integer".to_owned());
        }
        return Ok(value);
    }
    let Some(text) = value.as_str() else {
        return Err(if integer {
            "value must be an integer".to_owned()
        } else {
            "value must be a number".to_owned()
        });
    };
    if integer {
        let number = text
            .parse::<i64>()
            .map_err(|_| "value must be an integer".to_owned())?;
        return Ok(Value::Number(Number::from(number)));
    }
    let number = text
        .parse::<f64>()
        .ok()
        .and_then(Number::from_f64)
        .ok_or_else(|| "value must be a number".to_owned())?;
    Ok(Value::Number(number))
}

fn drain(messages: &mut Vec<llm::Message>, mode: QueueMode) -> Option<Vec<llm::Message>> {
    if messages.is_empty() {
        return None;
    }
    Some(match mode {
        QueueMode::All => std::mem::take(messages),
        QueueMode::OneAtATime => vec![messages.remove(0)],
    })
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    fn model() -> llm::Model {
        llm::Model {
            id: "test-model".to_owned(),
            name: "Test model".to_owned(),
            api: "test".to_owned(),
            provider: "test".to_owned(),
            ..llm::Model::default()
        }
    }

    fn assistant_text(text: &str) -> llm::AssistantMessage {
        llm::AssistantMessage {
            role: "assistant".to_owned(),
            content: vec![llm::ContentBlock::text(text)],
            api: "test".to_owned(),
            provider: "test".to_owned(),
            model: "test-model".to_owned(),
            stop_reason: "stop".to_owned(),
            timestamp: now_millis(),
            ..llm::AssistantMessage::default()
        }
    }

    fn tool_call(id: &str, name: &str, arguments: Value) -> llm::ContentBlock {
        let arguments = match arguments {
            Value::Object(map) => map.into_iter().collect(),
            _ => BTreeMap::new(),
        };
        llm::ContentBlock::ToolCall(llm::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
            thought_signature: String::new(),
            namespace: String::new(),
        })
    }

    fn assistant_calls(calls: Vec<llm::ContentBlock>, stop_reason: &str) -> llm::AssistantMessage {
        llm::AssistantMessage {
            content: calls,
            stop_reason: stop_reason.to_owned(),
            ..assistant_text("")
        }
    }

    fn user(text: &str) -> llm::Message {
        llm::Message::User(llm::UserMessage::text(text, now_millis()))
    }

    fn user_texts(context: &llm::Context) -> Vec<String> {
        context
            .messages
            .iter()
            .filter(|message| message.role() == "user")
            .map(llm::Message::text_preview)
            .collect()
    }

    fn echo_tool(executions: Arc<AtomicUsize>) -> Tool {
        Tool::new(
            "echo",
            "Echo",
            "Returns its value",
            json!({
                "type": "object",
                "properties": {"value": {"type": "string"}},
                "required": ["value"]
            }),
            move |_, id, arguments, _| {
                executions.fetch_add(1, Ordering::Relaxed);
                Ok(ToolResult::text(format!(
                    "{id}:{}",
                    arguments["value"].as_str().unwrap_or_default()
                )))
            },
        )
    }

    /// Runs `work` on a helper thread and fails, rather than hangs, when it
    /// does not finish in time.
    fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(work());
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the run must settle instead of hanging")
    }

    fn tool_results(messages: &[llm::Message]) -> Vec<&llm::ToolResultMessage> {
        messages
            .iter()
            .filter_map(|message| match message {
                llm::Message::ToolResult(result) => Some(result.as_ref()),
                _ => None,
            })
            .collect()
    }

    /// A snapshot brought up to date copies only the messages added since,
    /// and says by its key when the list is no longer the one it held: a
    /// caller that keeps work derived from the messages relies on both.
    #[test]
    fn a_snapshot_follows_the_agent_and_its_key_names_the_messages_it_holds() {
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(|_, _, _| Ok(assistant_text("hello")))),
            ..AgentOptions::default()
        });
        let mut snapshot = Snapshot::default();
        assert!(snapshot.state().is_none());
        agent.refresh(&mut snapshot);
        let empty = snapshot.messages_key();
        assert!(snapshot.state().expect("state").messages.is_empty());

        agent.prompt("hi").expect("prompt");
        agent.refresh(&mut snapshot);
        let one_turn = snapshot.messages_key();
        assert_ne!(one_turn, empty);
        let roles = |snapshot: &Snapshot| {
            snapshot
                .state()
                .expect("state")
                .messages
                .iter()
                .map(llm::Message::role)
                .collect::<Vec<_>>()
        };
        assert_eq!(roles(&snapshot), ["user", "assistant"]);
        // Nothing changed: the same key, and the same messages.
        agent.refresh(&mut snapshot);
        assert_eq!(snapshot.messages_key(), one_turn);

        // Added to: the earlier messages are kept and the new ones follow.
        agent.prompt("again").expect("prompt");
        agent.refresh(&mut snapshot);
        assert_eq!(roles(&snapshot), ["user", "assistant", "user", "assistant"]);
        assert_eq!(
            snapshot.state().expect("state").messages,
            agent.state().messages
        );
        let two_turns = snapshot.messages_key();
        assert_ne!(two_turns, one_turn);

        // Replaced by a list of the same length: a different key, although
        // the count is what it was, and the new list in full.
        let replacement = vec![
            llm::Message::User(llm::UserMessage::text("a", 0)),
            llm::Message::User(llm::UserMessage::text("b", 0)),
            llm::Message::User(llm::UserMessage::text("c", 0)),
            llm::Message::User(llm::UserMessage::text("d", 0)),
        ];
        agent.set_context(replacement.clone(), Vec::new());
        agent.refresh(&mut snapshot);
        assert_ne!(snapshot.messages_key(), two_turns);
        assert_eq!(snapshot.state().expect("state").messages, replacement);

        // Cut short and then added to again.
        agent.set_context(replacement[..1].to_vec(), Vec::new());
        agent.refresh(&mut snapshot);
        assert_eq!(snapshot.state().expect("state").messages, replacement[..1]);
    }

    #[test]
    fn prompt_records_messages_and_lifecycle_events() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_log = events.clone();
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(|_, _, _| Ok(assistant_text("hello")))),
            ..AgentOptions::default()
        });
        let _subscription = agent.subscribe(move |event| lock(&event_log).push(event.kind));

        agent.prompt("hi").expect("prompt");
        let state = agent.state();
        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].role(), "user");
        assert_eq!(state.messages[1].role(), "assistant");
        assert!(!state.is_streaming);
        assert_eq!(
            lock(&events).as_slice(),
            &[
                EventKind::AgentStart,
                EventKind::TurnStart,
                EventKind::MessageStart,
                EventKind::MessageEnd,
                EventKind::MessageStart,
                EventKind::MessageEnd,
                EventKind::TurnEnd,
                EventKind::AgentEnd,
            ]
        );
    }

    #[test]
    fn streamed_responder_forwards_incremental_events_without_a_duplicate_start() {
        let events = Arc::new(Mutex::new(Vec::<Event>::new()));
        let event_log = Arc::clone(&events);
        let response = assistant_text("streamed answer");
        let partial = llm::AssistantMessage {
            stop_reason: stream::STOP_PENDING.to_owned(),
            ..response.clone()
        };
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, options| {
                let listener = options
                    .assistant_event_listener
                    .expect("agent supplies a stream listener");
                listener(stream::AssistantMessageEvent::start(Arc::new(
                    partial.clone(),
                )));
                listener(stream::AssistantMessageEvent {
                    event_type: stream::EVENT_TEXT_DELTA.to_owned(),
                    delta: "streamed answer".to_owned(),
                    partial: Some(Arc::new(response.clone())),
                    ..stream::AssistantMessageEvent::default()
                });
                listener(stream::AssistantMessageEvent::done(
                    stream::STOP_STOP,
                    Arc::new(response.clone()),
                ));
                Ok(response.clone())
            })),
            ..AgentOptions::default()
        });
        let _subscription = agent.subscribe(move |event| lock(&event_log).push(event.clone()));

        agent.prompt("hello").expect("prompt");

        let events = lock(&events);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == EventKind::MessageStart)
                .count(),
            2,
            "one user start and one streamed assistant start"
        );
        let updates = events
            .iter()
            .filter(|event| event.kind == EventKind::MessageUpdate)
            .collect::<Vec<_>>();
        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates[0]
                .assistant_event
                .as_ref()
                .map(|event| event.event_type.as_str()),
            Some(stream::EVENT_TEXT_DELTA)
        );
        assert_eq!(
            updates[0]
                .assistant_event
                .as_ref()
                .map(|event| event.delta.as_str()),
            Some("streamed answer")
        );
        // The streamed snapshot is shared with the provider, not copied into
        // the event for every delta.
        assert!(updates[0].message.is_none());
        assert_eq!(
            updates[0]
                .assistant_event
                .as_ref()
                .and_then(|event| event.partial.as_ref())
                .map(|partial| partial.stop_reason.as_str()),
            Some(stream::STOP_STOP)
        );
        assert!(events.iter().any(|event| {
            event.kind == EventKind::MessageEnd
                && event.assistant_was_streamed
                && matches!(event.message.as_ref(), Some(llm::Message::Assistant(_)))
        }));
        assert!(agent.state().streaming_message.is_none());
    }

    #[test]
    fn tool_calls_continue_the_turn_and_preserve_source_order() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let tool = echo_tool(Arc::new(AtomicUsize::new(0)));
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                tools: vec![tool],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                if request_count.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok(assistant_calls(
                        vec![
                            tool_call("one", "echo", json!({"value": "a"})),
                            tool_call("two", "echo", json!({"value": "b"})),
                        ],
                        stream::STOP_TOOL_USE,
                    ))
                } else {
                    Ok(assistant_text("done"))
                }
            })),
            ..AgentOptions::default()
        });

        agent.prompt("run tools").expect("prompt");
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        let state = agent.state();
        let result_ids = tool_results(&state.messages)
            .iter()
            .map(|result| result.tool_call_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(result_ids, ["one", "two"]);
    }

    #[test]
    fn calls_of_an_external_family_reach_its_executor_and_never_a_local_tool() {
        let local_runs = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let responses = Arc::new(Mutex::new(vec![
            assistant_text("done"),
            assistant_calls(
                vec![
                    // Reported by an outside agent: its own `echo`.
                    tool_call("x-1", "ext_echo", json!({"text": 7, "extra": true})),
                    // The session's own tool, by its exact name.
                    tool_call("l-1", "echo", json!({"value": "local"})),
                ],
                stream::STOP_TOOL_USE,
            ),
        ]));
        let scripted = responses.clone();
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                tools: vec![echo_tool(local_runs.clone())],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, context, _| {
                // The family is never offered to the model.
                assert_eq!(
                    context
                        .tools
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<Vec<_>>(),
                    ["echo"]
                );
                Ok(lock(&scripted).pop().expect("scripted response"))
            })),
            ..AgentOptions::default()
        });
        let recorded = seen.clone();
        agent.set_external_tools(vec![Tool::new(
            "ext_",
            "External",
            "Calls an outside agent made",
            json!({"type": "object"}),
            move |_, call_id, arguments, _| {
                lock(&recorded).push((call_id, json!(arguments)));
                Ok(ToolResult::text("reported"))
            },
        )]);
        bounded(move || {
            agent.prompt("go").expect("prompt");
            let messages = agent.state().messages;
            let results = tool_results(&messages);
            assert_eq!(results.len(), 2);
            assert_eq!(results[0].tool_name, "ext_echo");
            assert!(!results[0].is_error);
            assert_eq!(results[0].content[0].plain_text(), Some("reported"));
            assert_eq!(results[1].tool_name, "echo");
        });
        // Arguments reach the family as they were reported, unvalidated.
        assert_eq!(
            *lock(&seen),
            [("x-1".to_owned(), json!({"text": 7, "extra": true}))]
        );
        assert_eq!(local_runs.load(Ordering::SeqCst), 1);
    }

    /// Calls an outside agent made are reported in the order it made them
    /// when their family says so, however long each takes to report: a
    /// listener that reads the record (was the check run before the edit or
    /// after it?) must read it as it happened.
    #[test]
    fn an_external_family_can_have_its_calls_reported_in_the_order_they_were_made() {
        let responses = Arc::new(Mutex::new(vec![
            assistant_text("done"),
            assistant_calls(
                vec![
                    tool_call("x-1", "ext_slow", json!({})),
                    tool_call("x-2", "ext_quick", json!({})),
                ],
                stream::STOP_TOOL_USE,
            ),
        ]));
        let scripted = responses.clone();
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                Ok(lock(&scripted).pop().expect("scripted response"))
            })),
            ..AgentOptions::default()
        });
        let mut family = Tool::new(
            "ext_",
            "External",
            "Calls an outside agent made",
            json!({"type": "object"}),
            move |_, call_id, _, _| {
                // The first to be made is the last to report.
                if call_id == "x-1" {
                    thread::sleep(Duration::from_millis(120));
                }
                Ok(ToolResult::text("reported"))
            },
        );
        family.execution_mode = Some(ToolExecutionMode::Sequential);
        agent.set_external_tools(vec![family]);
        let ended = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ended);
        let _subscription = agent.subscribe(move |event| {
            if event.kind == EventKind::ToolExecutionEnd {
                lock(&seen).push(event.tool_call_id.clone());
            }
        });
        bounded(move || agent.prompt("go").expect("prompt"));
        assert_eq!(*lock(&ended), ["x-1", "x-2"]);
    }

    #[test]
    fn truncated_tool_calls_are_failed_without_execution() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let executions = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::<Event>::new()));
        let event_log = Arc::clone(&events);
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                tools: vec![echo_tool(Arc::clone(&executions))],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                if request_count.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok(assistant_calls(
                        vec![tool_call("cut", "echo", json!({"value": "a"}))],
                        stream::STOP_LENGTH,
                    ))
                } else {
                    Ok(assistant_text("re-issued"))
                }
            })),
            ..AgentOptions::default()
        });
        let _subscription = agent.subscribe(move |event| lock(&event_log).push(event.clone()));

        agent.prompt("go").expect("prompt");

        assert_eq!(
            executions.load(Ordering::Relaxed),
            0,
            "truncated call must not run"
        );
        assert_eq!(
            requests.load(Ordering::Relaxed),
            2,
            "the model gets to re-issue the call"
        );
        let state = agent.state();
        let results = tool_results(&state.messages);
        assert_eq!(results.len(), 1);
        assert!(results[0].is_error);
        let text = results[0].content[0].plain_text().unwrap_or_default();
        assert!(
            text.starts_with("Tool call \"echo\" was not executed"),
            "{text}"
        );
        assert!(text.contains("output token limit"), "{text}");
        assert_eq!(
            state
                .messages
                .last()
                .map(llm::Message::text_preview)
                .as_deref(),
            Some("re-issued")
        );
        assert!(state.pending_tool_calls.is_empty());
        let events = lock(&events);
        assert!(events.iter().any(|event| {
            event.kind == EventKind::ToolExecutionStart && event.tool_call_id == "cut"
        }));
        assert!(events.iter().any(|event| {
            event.kind == EventKind::ToolExecutionEnd
                && event.tool_call_id == "cut"
                && event.is_error
        }));
    }

    #[test]
    fn error_tool_results_do_not_end_the_run() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                if request_count.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok(assistant_calls(
                        vec![tool_call("bad", "missing", json!({}))],
                        stream::STOP_TOOL_USE,
                    ))
                } else {
                    Ok(assistant_text("recovered"))
                }
            })),
            ..AgentOptions::default()
        });

        agent.prompt("go").expect("prompt");

        assert_eq!(requests.load(Ordering::Relaxed), 2);
        let state = agent.state();
        let results = tool_results(&state.messages);
        assert_eq!(results.len(), 1);
        assert!(results[0].is_error);
        assert_eq!(
            results[0].content[0].plain_text(),
            Some("Tool missing not found")
        );
        assert_eq!(
            state
                .messages
                .last()
                .map(llm::Message::text_preview)
                .as_deref(),
            Some("recovered")
        );
    }

    #[test]
    fn a_tool_batch_ends_the_run_only_when_every_result_terminates() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let stop = Tool::new(
            "stop",
            "Stop",
            "Optionally ends the run",
            json!({
                "type": "object",
                "properties": {"terminate": {"type": "boolean"}},
                "required": ["terminate"]
            }),
            |_, _, arguments, _| {
                Ok(ToolResult {
                    terminate: arguments["terminate"].as_bool().unwrap_or_default(),
                    ..ToolResult::text("ok")
                })
            },
        );
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                tools: vec![stop],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                let terminate_all = request_count.fetch_add(1, Ordering::Relaxed) > 0;
                Ok(assistant_calls(
                    vec![
                        tool_call("a", "stop", json!({"terminate": true})),
                        tool_call("b", "stop", json!({"terminate": terminate_all})),
                    ],
                    stream::STOP_TOOL_USE,
                ))
            })),
            ..AgentOptions::default()
        });

        agent.prompt("go").expect("prompt");

        assert_eq!(
            requests.load(Ordering::Relaxed),
            2,
            "a mixed batch continues; a unanimous batch stops"
        );
        let state = agent.state();
        assert_eq!(
            state.messages.last().map(llm::Message::role),
            Some("toolResult")
        );
        assert!(!state.is_streaming);
    }

    #[test]
    fn tool_schema_coerces_numbers_and_rejects_missing_values() {
        let schema = json!({
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"]
        });
        let coerced = validate_arguments(
            &schema,
            BTreeMap::from([("count".to_owned(), Value::String("5".to_owned()))]),
        )
        .expect("coerce integer");
        assert_eq!(coerced["count"], Value::Number(Number::from(5)));
        assert!(validate_arguments(&schema, BTreeMap::new()).is_err());
    }

    #[test]
    fn continue_uses_queued_follow_up_after_an_assistant_message() {
        let calls = Arc::new(AtomicUsize::new(0));
        let call_count = calls.clone();
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                messages: vec![llm::Message::Assistant(Box::new(assistant_text(
                    "previous",
                )))],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                call_count.fetch_add(1, Ordering::Relaxed);
                Ok(assistant_text("follow-up reply"))
            })),
            ..AgentOptions::default()
        });
        agent.follow_up(user("next"));
        agent.continue_run().expect("continue");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(
            agent
                .state()
                .messages
                .iter()
                .any(|message| message.text_preview() == "next")
        );
    }

    #[test]
    fn steering_queued_before_the_prompt_is_delivered_with_it() {
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&contexts);
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, context, _| {
                lock(&seen).push(user_texts(context));
                Ok(assistant_text("reply"))
            })),
            ..AgentOptions::default()
        });
        agent.steer(user("aside"));

        agent.prompt("main").expect("prompt");

        let contexts = lock(&contexts);
        assert_eq!(contexts.len(), 1, "the aside joins the first request");
        assert_eq!(contexts[0], ["main", "aside"]);
        assert!(!agent.has_queued_messages());
    }

    #[test]
    fn continuing_from_steering_skips_the_initial_poll() {
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&contexts);
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                messages: vec![llm::Message::Assistant(Box::new(assistant_text(
                    "previous",
                )))],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, context, _| {
                lock(&seen).push(user_texts(context));
                Ok(assistant_text("reply"))
            })),
            ..AgentOptions::default()
        });
        agent.steer(user("first"));
        agent.steer(user("second"));

        agent.continue_run().expect("continue");

        let contexts = lock(&contexts);
        assert_eq!(contexts.len(), 2);
        assert_eq!(
            contexts[0],
            ["first"],
            "one-at-a-time steering delivers one message per turn"
        );
        assert_eq!(contexts[1], ["first", "second"]);
        assert!(!agent.has_queued_messages());
    }

    #[test]
    fn agent_end_listeners_observe_an_idle_stream_and_late_follow_ups_still_run() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                request_count.fetch_add(1, Ordering::Relaxed);
                Ok(assistant_text("reply"))
            })),
            ..AgentOptions::default()
        });
        let observed = Arc::new(Mutex::new(Vec::new()));
        let _subscription = agent.subscribe({
            let agent = agent.clone();
            let observed = Arc::clone(&observed);
            move |event| {
                if event.kind != EventKind::AgentEnd {
                    return;
                }
                let first_end = lock(&observed).is_empty();
                lock(&observed).push((
                    agent.state().is_streaming,
                    agent.prompt("nested") == Err(AgentError::Busy),
                ));
                if first_end {
                    agent.follow_up(user("late"));
                }
            }
        });

        agent.prompt("go").expect("prompt");

        assert_eq!(
            lock(&observed).as_slice(),
            &[(false, true), (false, true)],
            "not streaming, yet still busy, inside each AgentEnd"
        );
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        let state = agent.state();
        assert!(
            state
                .messages
                .iter()
                .any(|message| message.text_preview() == "late")
        );
        assert!(!state.is_streaming);
        assert!(!agent.has_queued_messages());
    }

    #[test]
    fn taking_the_queues_returns_steering_before_follow_ups_and_empties_both() {
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            ..AgentOptions::default()
        });
        agent.follow_up(user("later"));
        agent.steer(user("now"));
        assert_eq!(agent.queued_message_count(), 2);
        let taken = agent.take_queued_messages();
        assert_eq!(
            taken
                .iter()
                .filter_map(|message| match message {
                    llm::Message::User(user) => user.content.text().map(str::to_owned),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ["now", "later"]
        );
        assert!(!agent.has_queued_messages());
        assert!(agent.take_queued_messages().is_empty());
    }

    #[test]
    fn queued_messages_survive_a_busy_continue_and_run_after_the_turn() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let (entered_sender, entered) = mpsc::channel();
        let (release_sender, release) = mpsc::channel();
        let release = Mutex::new(release);
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                if request_count.fetch_add(1, Ordering::Relaxed) == 0 {
                    entered_sender.send(()).expect("test observes the request");
                    lock(&release).recv().expect("test releases the request");
                }
                Ok(assistant_text("reply"))
            })),
            ..AgentOptions::default()
        });

        let run = thread::spawn({
            let agent = agent.clone();
            move || agent.prompt("go")
        });
        entered.recv().expect("request started");
        agent.follow_up(user("queued"));
        assert_eq!(agent.continue_run(), Err(AgentError::Busy));
        assert_eq!(
            agent.queued_message_count(),
            1,
            "a refused continuation keeps its messages"
        );
        release_sender.send(()).expect("release");
        run.join().expect("prompt thread").expect("prompt");

        assert_eq!(requests.load(Ordering::Relaxed), 2);
        assert!(
            agent
                .state()
                .messages
                .iter()
                .any(|message| message.text_preview() == "queued")
        );
    }

    #[test]
    fn between_turn_hook_sees_the_completed_turn_and_may_compact() {
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&contexts);
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let hook_calls = Arc::new(Mutex::new(Vec::new()));
        let hook_log = Arc::clone(&hook_calls);
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                tools: vec![echo_tool(Arc::new(AtomicUsize::new(0)))],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, context, _| {
                lock(&seen).push(
                    context
                        .messages
                        .iter()
                        .map(llm::Message::text_preview)
                        .collect::<Vec<_>>(),
                );
                if request_count.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok(assistant_calls(
                        vec![tool_call("one", "echo", json!({"value": "a"}))],
                        stream::STOP_TOOL_USE,
                    ))
                } else {
                    Ok(assistant_text("done"))
                }
            })),
            ..AgentOptions::default()
        });
        agent.set_prepare_next_turn(Some(Arc::new(move |agent, turn| {
            lock(&hook_log).push((
                turn.message.stop_reason.clone(),
                turn.tool_results.len(),
                turn.new_messages.len(),
            ));
            assert!(
                agent.can_compact(),
                "the loop thread may compact between turns"
            );
            let elsewhere = thread::spawn({
                let agent = agent.clone();
                move || agent.can_compact()
            });
            assert!(!elsewhere.join().expect("probe"), "other threads may not");
            let messages = agent.state().messages;
            let kept = messages[1..].to_vec();
            agent
                .compact_if_unchanged(
                    messages.len(),
                    llm::Message::User(llm::UserMessage::text(
                        "<conversation-summary>\nsummary\n</conversation-summary>",
                        now_millis(),
                    )),
                    kept.clone(),
                    CompactionInfo {
                        summary: "summary".to_owned(),
                        tokens_before: 10,
                        cost_before: 0.0,
                        retained_messages: kept.len(),
                        timestamp: now_millis(),
                    },
                )
                .expect("compact between turns");
        })));
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_log = Arc::clone(&events);
        let _subscription = agent.subscribe(move |event| lock(&event_log).push(event.kind));

        agent.prompt("go").expect("prompt");

        assert_eq!(
            lock(&hook_calls).as_slice(),
            &[(stream::STOP_TOOL_USE.to_owned(), 1, 3)],
            "invoked once, between the tool turn and the reply turn"
        );
        let contexts = lock(&contexts);
        assert_eq!(contexts.len(), 2);
        assert!(contexts[1][0].contains("<conversation-summary>"));
        assert_eq!(contexts[1].len(), 3, "summary, tool call, tool result");
        let events = lock(&events);
        let compacted = events
            .iter()
            .position(|kind| *kind == EventKind::ContextCompacted)
            .expect("compaction event");
        let first_turn_end = events
            .iter()
            .position(|kind| *kind == EventKind::TurnEnd)
            .expect("turn end");
        let second_turn_start = events
            .iter()
            .rposition(|kind| *kind == EventKind::TurnStart)
            .expect("second turn start");
        assert!(first_turn_end < compacted && compacted < second_turn_start);
        assert_eq!(agent.state().messages.len(), 4);
        assert!(!agent.state().is_streaming);
    }

    #[test]
    fn a_panicking_between_turn_hook_ends_the_run_with_a_full_final_turn() {
        let requests = Arc::new(AtomicUsize::new(0));
        let request_count = requests.clone();
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                tools: vec![echo_tool(Arc::new(AtomicUsize::new(0)))],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                if request_count.fetch_add(1, Ordering::Relaxed) == 0 {
                    Ok(assistant_calls(
                        vec![tool_call("one", "echo", json!({"value": "a"}))],
                        stream::STOP_TOOL_USE,
                    ))
                } else {
                    Ok(assistant_text("fine"))
                }
            })),
            ..AgentOptions::default()
        });
        agent.set_prepare_next_turn(Some(Arc::new(|_, _| panic!("hook failure"))));
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_log = Arc::clone(&events);
        let _subscription = agent.subscribe(move |event| lock(&event_log).push(event.kind));

        bounded({
            let agent = agent.clone();
            move || agent.prompt("go")
        })
        .expect("a failed run is reported through events");

        let state = agent.state();
        assert_eq!(state.error_message, "the agent runtime panicked");
        assert!(!state.is_streaming);
        assert!(state.pending_tool_calls.is_empty());
        // The guard must not outlive this block: the listener locks the same
        // mutex on every event of the next prompt.
        {
            let events = lock(&events);
            assert_eq!(
                &events[events.len() - 4..],
                &[
                    EventKind::MessageStart,
                    EventKind::MessageEnd,
                    EventKind::TurnEnd,
                    EventKind::AgentEnd,
                ],
                "the failure is a complete final turn"
            );
        }
        // The agent is not left busy: the next prompt runs normally.
        bounded({
            let agent = agent.clone();
            move || agent.prompt("again")
        })
        .expect("prompt after failure");
        assert_eq!(requests.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_listener_re_entering_the_agent_during_a_lifecycle_event_gets_busy() {
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                messages: vec![
                    user("old request"),
                    llm::Message::Assistant(Box::new(assistant_text("old reply"))),
                    user("latest request"),
                ],
                ..InitialState::default()
            },
            responder: Some(Arc::new(|_, _, _| Ok(assistant_text("reply")))),
            ..AgentOptions::default()
        });
        let re_entries = Arc::new(Mutex::new(Vec::new()));
        let _subscription = agent.subscribe({
            let agent = agent.clone();
            let re_entries = Arc::clone(&re_entries);
            move |event| {
                if event.kind == EventKind::ContextCompacted {
                    lock(&re_entries).push(agent.prompt("inside"));
                    lock(&re_entries).push(agent.reset());
                }
            }
        });
        let marker = llm::Message::User(llm::UserMessage::text(
            "<conversation-summary>\nolder work\n</conversation-summary>",
            4,
        ));
        let info = CompactionInfo {
            summary: "older work".to_owned(),
            tokens_before: 1_000,
            cost_before: 1.5,
            retained_messages: 1,
            timestamp: 4,
        };

        assert_eq!(
            agent.compact_if_unchanged(
                99,
                marker.clone(),
                vec![user("latest request")],
                info.clone()
            ),
            Err(AgentError::StaleSnapshot {
                expected: 99,
                actual: 3
            })
        );
        agent
            .compact_if_unchanged(3, marker, vec![user("latest request")], info)
            .expect("compact");

        assert_eq!(
            lock(&re_entries).as_slice(),
            &[Err(AgentError::Busy), Err(AgentError::Busy)]
        );
        agent
            .prompt("after")
            .expect("the agent is usable once the event has been delivered");
        assert_eq!(agent.state().messages.len(), 4);
    }

    #[test]
    fn compaction_replaces_transcript_and_emits_its_durable_cut() {
        let kept = vec![llm::Message::User(llm::UserMessage::text(
            "latest request",
            3,
        ))];
        let marker = llm::Message::User(llm::UserMessage::text(
            "<conversation-summary>\nolder work\n</conversation-summary>",
            4,
        ));
        let info = CompactionInfo {
            summary: "older work".to_owned(),
            tokens_before: 1_000,
            cost_before: 1.5,
            retained_messages: kept.len(),
            timestamp: 4,
        };
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                messages: vec![
                    llm::Message::User(llm::UserMessage::text("old request", 1)),
                    llm::Message::Assistant(Box::new(assistant_text("old reply"))),
                    kept[0].clone(),
                ],
                ..InitialState::default()
            },
            ..AgentOptions::default()
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_log = Arc::clone(&events);
        let _subscription = agent.subscribe(move |event| lock(&event_log).push(event.clone()));

        agent
            .compact(marker.clone(), kept.clone(), info.clone())
            .expect("compact");

        let mut expected = vec![marker];
        expected.extend(kept.clone());
        assert_eq!(agent.state().messages, expected);
        let events = lock(&events);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::ContextCompacted);
        assert_eq!(events[0].kept, kept);
        assert_eq!(events[0].compaction.as_ref(), Some(&info));
    }

    #[test]
    fn a_panicking_listener_is_reported_once_without_blocking_the_others() {
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(|_, _, _| Ok(assistant_text("reply")))),
            ..AgentOptions::default()
        });
        let _broken = agent.subscribe(|_| panic!("listener failure"));
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_log = Arc::clone(&events);
        let _healthy = agent.subscribe(move |event| lock(&event_log).push(event.kind));

        agent.prompt("go").expect("prompt");

        assert_eq!(
            lock(&events).len(),
            8,
            "every event still reaches the healthy listener"
        );
        assert!(agent.inner.listener_panic_reported.load(Ordering::Relaxed));
        assert!(!agent.state().is_streaming);
    }

    #[test]
    fn weak_follow_up_queue_forwards_without_retaining_the_agent() {
        let queue = {
            let agent = Agent::new(AgentOptions {
                initial_state: InitialState {
                    model: model(),
                    ..InitialState::default()
                },
                ..AgentOptions::default()
            });
            let queue = agent.weak_follow_up_queue();
            queue.follow_up(user("queued"));
            assert!(agent.has_queued_messages());
            queue
        };

        assert!(!queue.has_queued_messages());
        queue.follow_up(user("ignored after drop"));
        assert!(!queue.has_queued_messages());
    }

    #[test]
    fn cache_retention_resolves_like_pi_with_a_goshcoder_alias() {
        let lookup = |values: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                values
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            resolve_cache_retention(None, lookup(&[])),
            CacheRetention::Short
        );
        assert_eq!(
            resolve_cache_retention(None, lookup(&[("PI_CACHE_RETENTION", "long")])),
            CacheRetention::Long
        );
        assert_eq!(
            resolve_cache_retention(None, lookup(&[("GOSHCODER_CACHE_RETENTION", "long")])),
            CacheRetention::Long
        );
        // Only `long` is read from the environment, as in pi.
        assert_eq!(
            resolve_cache_retention(None, lookup(&[("PI_CACHE_RETENTION", "none")])),
            CacheRetention::Short
        );
        assert_eq!(
            resolve_cache_retention(
                Some(CacheRetention::None),
                lookup(&[("PI_CACHE_RETENTION", "long")])
            ),
            CacheRetention::None
        );
    }

    #[test]
    fn agent_requests_carry_its_cache_retention() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let agent = Agent::new(AgentOptions {
            responder: Some(Arc::new(move |model, _, options| {
                record.lock().expect("seen").push(options.cache_retention);
                Ok(llm::AssistantMessage {
                    content: vec![llm::ContentBlock::text("ok")],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    stop_reason: "stop".to_owned(),
                    timestamp: 2,
                    ..llm::AssistantMessage::default()
                })
            })),
            cache_retention: Some(CacheRetention::None),
            ..AgentOptions::default()
        });
        agent.prompt("hi").expect("prompt");
        assert_eq!(
            *seen.lock().expect("seen"),
            vec![Some(CacheRetention::None)]
        );
    }

    #[test]
    fn yield_before_follow_up_pauses_prompt_messages_without_draining_follow_ups() {
        let calls = Arc::new(Mutex::new(0usize));
        let calls_ref = Arc::clone(&calls);
        let agent = Agent::new(AgentOptions {
            responder: Some(Arc::new(move |model, _, _| {
                *calls_ref.lock().expect("calls") += 1;
                Ok(llm::AssistantMessage {
                    content: vec![llm::ContentBlock::text("done")],
                    api: model.api.clone(),
                    provider: model.provider.clone(),
                    model: model.id.clone(),
                    stop_reason: "stop".to_owned(),
                    timestamp: 2,
                    ..llm::AssistantMessage::default()
                })
            })),
            ..AgentOptions::default()
        });
        agent.set_yield_before_follow_up(Some(Arc::new(|_| true)));
        agent.follow_up(user("queued-ralph-iteration-1"));
        agent.follow_up(user("queued-ralph-iteration-2"));

        agent.prompt("iteration-1").expect("prompt");
        assert_eq!(
            *calls.lock().expect("calls"),
            1,
            "run_queued_messages MUST yield before draining follow-ups"
        );
        let first = agent.pop_next_follow_up().expect("first follow-up");
        assert!(matches!(first, llm::Message::User(_)));
        let second = agent
            .pop_next_follow_up()
            .expect("second queued follow-up must not be dropped");
        assert!(matches!(second, llm::Message::User(_)));
        assert!(agent.pop_next_follow_up().is_none());
    }
}
