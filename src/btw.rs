//! Session-independent `/btw` side-thread primitives.
//!
//! A side thread receives a read-only summary of the main conversation, keeps
//! its own turns, and never mutates the main transcript. This module does not
//! depend on the UI or [`crate::agent`]; `btw_runtime.rs` dispatches the
//! requests and ties threads to the open session.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    error::Error,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::llm;

/// The newest portion of the main transcript made available to a side thread.
pub const MAX_CONTEXT_CHARS: usize = 40_000;
/// Upper bound for one summarized tool call in that context. pi-btw bounds
/// every block of an imported main update the same way
/// (main-context-snapshot.ts `BLOCK_LIMIT`); without it a single large file
/// write fills the whole window and pushes out the conversation around it.
pub const MAX_CONTEXT_TOOL_CALL_CHARS: usize = 8_000;
/// Upper bound for the small, user-controlled `pi-btw.json` settings file.
pub const MAX_SETTINGS_BYTES: usize = 64 << 10;
/// The filename used beneath the caller's agent configuration directory.
pub const SETTINGS_FILE_NAME: &str = "pi-btw.json";

/// System instruction used for every independent side-thread request.
pub const SYSTEM_PROMPT: &str = "You answer quick side questions for a coding-agent user.\n\
\n\
Use the provided conversation context only as background. Answer the user's side question directly and concisely. Do not claim to have changed files, run tools, or affected the main task. If the context is insufficient, say what is unknown and give the best next step.";

const THINKING_LEVELS: [&str; 7] = [
    llm::THINKING_OFF,
    llm::THINKING_MINIMAL,
    llm::THINKING_LOW,
    llm::THINKING_MEDIUM,
    llm::THINKING_HIGH,
    llm::THINKING_XHIGH,
    llm::THINKING_MAX,
];

static SETTINGS_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A successful or failed request in an in-memory side discussion.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnKind {
    Answered,
    Error,
}

/// One attempted side question.
///
/// `response` is populated for [`TurnKind::Answered`] turns.  Error turns
/// retain the default response only to preserve the same shape as the
/// original in-memory Go model; callers should use `answer` for display.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(from = "TurnRecord", into = "TurnRecord")]
pub struct Turn {
    pub kind: TurnKind,
    pub question: String,
    pub answer: String,
    pub response: llm::AssistantMessage,
}

/// Wire shape of a persisted [`Turn`].
///
/// Only the displayed answer is written: the full provider response (thinking
/// blocks, signatures, usage) made every saved thread several times larger
/// than its text. Entries written before that change still carry `response`,
/// which is read back as-is.
#[derive(Deserialize, Serialize)]
struct TurnRecord {
    kind: TurnKind,
    question: String,
    answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response: Option<llm::AssistantMessage>,
}

impl From<Turn> for TurnRecord {
    fn from(turn: Turn) -> Self {
        Self {
            kind: turn.kind,
            question: turn.question,
            answer: turn.answer,
            response: None,
        }
    }
}

impl From<TurnRecord> for Turn {
    fn from(record: TurnRecord) -> Self {
        let response = match record.response {
            Some(response) => response,
            // A follow-up replays answered turns as assistant messages, so a
            // text-only answer becomes a text-only assistant message. With no
            // provider recorded, providers treat it as foreign text and keep
            // it without any signature.
            None if record.kind == TurnKind::Answered => llm::AssistantMessage {
                content: vec![llm::ContentBlock::text(record.answer.clone())],
                stop_reason: "stop".to_owned(),
                ..llm::AssistantMessage::default()
            },
            None => llm::AssistantMessage::default(),
        };
        Self {
            kind: record.kind,
            question: record.question,
            answer: record.answer,
            response,
        }
    }
}

impl Turn {
    pub fn answered(
        question: impl Into<String>,
        answer: impl Into<String>,
        response: llm::AssistantMessage,
    ) -> Self {
        Self {
            kind: TurnKind::Answered,
            question: question.into(),
            answer: answer.into(),
            response,
        }
    }

    pub fn error(question: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: TurnKind::Error,
            question: question.into(),
            answer: message.into(),
            response: llm::AssistantMessage::default(),
        }
    }
}

/// An in-memory, session-independent side discussion.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(from = "ThreadRecord", into = "ThreadRecord")]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub conversation_context: String,
    pub turns: Vec<Turn>,
    pub thinking_level: llm::ThinkingLevel,
    /// Provider routing ID (`RequestOptions::session_id`) shared by this
    /// thread's requests. pi-btw mints a random one per thread
    /// (side-thread.ts `routingSessionId`) so side requests never share the
    /// main session's cache or affinity lane, nor another thread's: the
    /// thread ID alone (`btw-1`) repeats in every session.
    pub routing_id: String,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
    update_sequence: u64,
}

impl AsRef<str> for Thread {
    fn as_ref(&self) -> &str {
        &self.id
    }
}

/// Wire shape of a persisted [`Thread`].  Timestamps are Unix milliseconds
/// and the in-memory ordering sequence is reassigned on restore, never stored.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThreadRecord {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    conversation_context: String,
    #[serde(default)]
    thinking_level: llm::ThinkingLevel,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    routing_id: String,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    updated_at: i64,
    #[serde(default)]
    turns: Vec<Turn>,
}

impl From<Thread> for ThreadRecord {
    fn from(thread: Thread) -> Self {
        Self {
            id: thread.id,
            title: thread.title,
            conversation_context: thread.conversation_context,
            thinking_level: thread.thinking_level,
            routing_id: thread.routing_id,
            created_at: unix_millis(thread.created_at),
            updated_at: unix_millis(thread.updated_at),
            turns: thread.turns,
        }
    }
}

impl From<ThreadRecord> for Thread {
    fn from(record: ThreadRecord) -> Self {
        let routing_id = if record.routing_id.is_empty() {
            new_routing_id()
        } else {
            record.routing_id
        };
        Self {
            id: record.id,
            title: record.title,
            conversation_context: record.conversation_context,
            turns: record.turns,
            thinking_level: record.thinking_level,
            routing_id,
            created_at: from_unix_millis(record.created_at),
            updated_at: from_unix_millis(record.updated_at),
            update_sequence: 0,
        }
    }
}

fn new_routing_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Render-friendly metadata for a non-empty side thread.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Summary {
    pub id: String,
    pub title: String,
    pub questions: usize,
    pub updated_at: SystemTime,
}

/// Failure returned when a manager operation refers to a removed or unknown
/// thread.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ThreadError {
    UnknownThread(String),
}

impl fmt::Display for ThreadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownThread(id) => write!(formatter, "unknown BTW thread {id:?}"),
        }
    }
}

impl Error for ThreadError {}

/// Thread-safe owner of all in-memory side threads.
///
/// Methods return snapshots instead of mutable references.  That permits a UI
/// to render a thread while a provider request records a completion on another
/// thread without exposing aliased mutable state.
pub struct Manager {
    state: Mutex<ManagerState>,
}

struct ManagerState {
    next_id: u64,
    next_update_sequence: u64,
    threads: BTreeMap<String, Thread>,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            state: Mutex::new(ManagerState {
                next_id: 1,
                next_update_sequence: 1,
                threads: BTreeMap::new(),
            }),
        }
    }
}

impl Manager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty side thread.  The caller may dispatch its first
    /// question with [`build_request_context`] and later record the result.
    pub fn new_thread(
        &self,
        conversation_context: impl Into<String>,
        thinking_level: impl Into<llm::ThinkingLevel>,
    ) -> Thread {
        let mut state = lock(&self.state);
        let id = format!("btw-{}", state.next_id);
        state.next_id += 1;
        let update_sequence = next_update_sequence(&mut state);
        let now = SystemTime::now();
        let thread = Thread {
            id: id.clone(),
            title: String::new(),
            conversation_context: conversation_context.into(),
            turns: Vec::new(),
            thinking_level: thinking_level.into(),
            routing_id: new_routing_id(),
            created_at: now,
            updated_at: now,
            update_sequence,
        };
        state.threads.insert(id, thread.clone());
        thread
    }

    /// Alias for callers that prefer a shorter construction name.
    pub fn create(
        &self,
        conversation_context: impl Into<String>,
        thinking_level: impl Into<llm::ThinkingLevel>,
    ) -> Thread {
        self.new_thread(conversation_context, thinking_level)
    }

    /// Returns a snapshot of one thread, if it still exists.
    pub fn get(&self, thread: impl AsRef<str>) -> Option<Thread> {
        lock(&self.state).threads.get(thread.as_ref()).cloned()
    }

    /// Returns an immutable snapshot suitable for rendering.
    pub fn snapshot(&self, thread: impl AsRef<str>) -> Option<Thread> {
        self.get(thread)
    }

    /// Updates a thread-local thinking level without changing the main
    /// conversation's configuration.
    pub fn set_thinking_level(
        &self,
        thread: impl AsRef<str>,
        thinking_level: impl Into<llm::ThinkingLevel>,
    ) -> Result<(), ThreadError> {
        let id = thread.as_ref().to_owned();
        let mut state = lock(&self.state);
        let Some(thread) = state.threads.get_mut(&id) else {
            return Err(ThreadError::UnknownThread(id));
        };
        thread.thinking_level = thinking_level.into();
        Ok(())
    }

    /// Records a completed request and returns its displayable text.
    pub fn record_answered(
        &self,
        thread: impl AsRef<str>,
        question: impl Into<String>,
        response: llm::AssistantMessage,
    ) -> Result<String, ThreadError> {
        let id = thread.as_ref().to_owned();
        let question = question.into();
        let mut answer = assistant_text(&response);
        if answer.is_empty() {
            answer = "No response received.".to_owned();
        }

        let mut state = lock(&self.state);
        let update_sequence = next_update_sequence(&mut state);
        let Some(thread) = state.threads.get_mut(&id) else {
            return Err(ThreadError::UnknownThread(id));
        };
        thread
            .turns
            .push(Turn::answered(question.clone(), answer.clone(), response));
        set_title_if_empty(thread, &question);
        thread.updated_at = SystemTime::now();
        thread.update_sequence = update_sequence;
        Ok(answer)
    }

    /// Records a non-cancellation error from an independent side request.
    pub fn record_error(
        &self,
        thread: impl AsRef<str>,
        question: impl Into<String>,
        message: impl Into<String>,
    ) -> Result<(), ThreadError> {
        let id = thread.as_ref().to_owned();
        let question = question.into();
        let mut state = lock(&self.state);
        let update_sequence = next_update_sequence(&mut state);
        let Some(thread) = state.threads.get_mut(&id) else {
            return Err(ThreadError::UnknownThread(id));
        };
        thread.turns.push(Turn::error(question.clone(), message));
        set_title_if_empty(thread, &question);
        thread.updated_at = SystemTime::now();
        thread.update_sequence = update_sequence;
        Ok(())
    }

    /// Lists started threads from most recently updated to least recently
    /// updated.  The monotonic sequence makes equal wall-clock timestamps
    /// deterministic.
    pub fn list(&self) -> Vec<Summary> {
        let state = lock(&self.state);
        let mut summaries = state
            .threads
            .values()
            .filter(|thread| !thread.title.is_empty() && !thread.turns.is_empty())
            .map(|thread| {
                (
                    thread.update_sequence,
                    Summary {
                        id: thread.id.clone(),
                        title: thread.title.clone(),
                        questions: thread.turns.len(),
                        updated_at: thread.updated_at,
                    },
                )
            })
            .collect::<Vec<_>>();
        summaries.sort_by(|(left_sequence, left), (right_sequence, right)| {
            right_sequence
                .cmp(left_sequence)
                .then_with(|| left.id.cmp(&right.id))
        });
        summaries.into_iter().map(|(_, summary)| summary).collect()
    }

    /// Returns snapshots of every thread, empty ones included, from most
    /// recently updated to least recently updated using the same deterministic
    /// order as [`list`](Self::list).
    pub fn snapshot_threads(&self) -> Vec<Thread> {
        let state = lock(&self.state);
        let mut threads = state.threads.values().cloned().collect::<Vec<_>>();
        threads.sort_by(|left, right| {
            right
                .update_sequence
                .cmp(&left.update_sequence)
                .then_with(|| left.id.cmp(&right.id))
        });
        threads
    }

    /// Inserts previously persisted threads.
    ///
    /// A thread whose ID already exists in memory is left untouched, so a
    /// restore can never discard live turns.  Restored threads are ordered by
    /// their saved `updated_at`, and the ID counter moves past the highest
    /// restored `btw-N` so later [`new_thread`](Self::new_thread) calls cannot
    /// collide with them.
    pub fn restore_threads(&self, threads: Vec<Thread>) {
        restore_into(&mut lock(&self.state), threads);
    }

    /// Replaces every thread with `threads`, as when the session that owns
    /// them changes. The ID counter never moves backwards, so an ID shown
    /// before the change is not reused for a different thread.
    pub fn replace_threads(&self, threads: Vec<Thread>) {
        let mut state = lock(&self.state);
        state.threads.clear();
        restore_into(&mut state, threads);
    }

    /// Removes a thread, returning whether it existed.
    pub fn remove(&self, thread: impl AsRef<str>) -> bool {
        lock(&self.state).threads.remove(thread.as_ref()).is_some()
    }

    /// Whether any thread has at least one recorded turn.
    pub fn has_started_threads(&self) -> bool {
        lock(&self.state)
            .threads
            .values()
            .any(|thread| !thread.turns.is_empty())
    }
}

fn restore_into(state: &mut ManagerState, mut threads: Vec<Thread>) {
    threads.sort_by(|left, right| {
        left.updated_at
            .cmp(&right.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    for mut thread in threads {
        if thread.id.is_empty() {
            continue;
        }
        if let Some(number) = thread
            .id
            .strip_prefix("btw-")
            .and_then(|number| number.parse::<u64>().ok())
        {
            state.next_id = state.next_id.max(number.saturating_add(1));
        }
        if state.threads.contains_key(&thread.id) {
            continue;
        }
        thread.update_sequence = next_update_sequence(state);
        state.threads.insert(thread.id.clone(), thread);
    }
}

/// Backwards-descriptive name for the side-thread manager.
pub type ThreadManager = Manager;

/// Whether a queued side question begins a discussion or follows an earlier
/// answered turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueuedQuestionKind {
    Prompt,
    FollowUp,
}

/// A question awaiting dispatch by a future provider/agent runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuedQuestion {
    pub kind: QueuedQuestionKind,
    pub question: String,
}

/// How many questions an owner wants to drain from a [`QuestionQueue`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum QueueDrainMode {
    All,
    #[default]
    OneAtATime,
}

/// FIFO queue for a single side thread.
///
/// Prompt and follow-up questions share one queue: a follow-up can never
/// overtake the initial prompt that establishes its discussion history.  The
/// queue does not perform provider work; this keeps cancellation, streaming,
/// and scheduling owned by the future agent runtime.
#[derive(Clone, Debug, Default)]
pub struct QuestionQueue {
    questions: VecDeque<QueuedQuestion>,
}

impl QuestionQueue {
    pub fn enqueue_prompt(&mut self, question: impl Into<String>) {
        self.questions.push_back(QueuedQuestion {
            kind: QueuedQuestionKind::Prompt,
            question: question.into(),
        });
    }

    pub fn enqueue_follow_up(&mut self, question: impl Into<String>) {
        self.questions.push_back(QueuedQuestion {
            kind: QueuedQuestionKind::FollowUp,
            question: question.into(),
        });
    }

    pub fn dequeue(&mut self) -> Option<QueuedQuestion> {
        self.questions.pop_front()
    }

    pub fn drain(&mut self, mode: QueueDrainMode) -> Vec<QueuedQuestion> {
        match mode {
            QueueDrainMode::All => self.questions.drain(..).collect(),
            QueueDrainMode::OneAtATime => self.dequeue().into_iter().collect(),
        }
    }

    pub fn clear(&mut self) {
        self.questions.clear();
    }

    pub fn len(&self) -> usize {
        self.questions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.questions.is_empty()
    }
}

/// Builds the side-thread transcript sent to the model for `question`.
///
/// The main-conversation context is present only in the first user message.
/// Every later question is a compact follow-up, and errored side turns are
/// intentionally excluded from replay.
pub fn build_messages(thread: &Thread, question: &str) -> Vec<llm::Message> {
    let answered = thread
        .turns
        .iter()
        .filter(|turn| turn.kind == TurnKind::Answered)
        .collect::<Vec<_>>();
    let Some(first) = answered.first() else {
        return vec![side_user_message(build_user_prompt(
            question,
            &thread.conversation_context,
        ))];
    };

    let mut messages = vec![
        side_user_message(build_user_prompt(
            &first.question,
            &thread.conversation_context,
        )),
        llm::Message::Assistant(Box::new(first.response.clone())),
    ];
    for turn in answered.iter().skip(1) {
        messages.push(side_user_message(build_follow_up_prompt(&turn.question)));
        messages.push(llm::Message::Assistant(Box::new(turn.response.clone())));
    }
    messages.push(side_user_message(build_follow_up_prompt(question)));
    messages
}

/// Builds a provider-ready LLM context without importing any tools or main
/// transcript state.
pub fn build_request_context(thread: &Thread, question: &str) -> llm::Context {
    llm::Context {
        system_prompt: SYSTEM_PROMPT.to_owned(),
        messages: build_messages(thread, question),
        tools: Vec::new(),
    }
}

/// Formats the initial side question and its read-only main context.
pub fn build_user_prompt(question: &str, conversation_context: &str) -> String {
    let conversation_context = if conversation_context.is_empty() {
        "No prior conversation context was available."
    } else {
        conversation_context
    };
    format!(
        "Answer this side question without modifying the main conversation.\n\
\n\
<side_question>\n\
{question}\n\
</side_question>\n\
\n\
<conversation_context>\n\
{conversation_context}\n\
</conversation_context>"
    )
}

/// Formats every question after the first successful side turn.
pub fn build_follow_up_prompt(question: &str) -> String {
    format!(
        "Continue the same side conversation.\n\
\n\
<side_question>\n\
{question}\n\
</side_question>"
    )
}

/// Extracts visible text blocks from a model response.
pub fn assistant_text(message: &llm::AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(llm::ContentBlock::plain_text)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// Creates a read-only text context from the main LLM transcript.
///
/// User and assistant text are retained.  Assistant tool calls are summarized,
/// each bounded to [`MAX_CONTEXT_TOOL_CALL_CHARS`], while tool-result messages
/// are omitted.  When the context is too large,
/// keeping the newest Unicode scalar values matches pi-btw's behavior.
pub fn build_conversation_context(messages: &[llm::Message]) -> String {
    let mut sections = Vec::new();
    for message in messages {
        match message {
            llm::Message::User(message) => {
                append_context_section(&mut sections, "User", user_content_lines(&message.content));
            }
            llm::Message::Assistant(message) => {
                let role = if message.stop_reason.is_empty() || message.stop_reason == "stop" {
                    "Assistant".to_owned()
                } else {
                    format!("Assistant ({})", message.stop_reason)
                };
                append_context_section(&mut sections, &role, content_lines(&message.content));
            }
            llm::Message::ToolResult(_) => {}
        }
    }

    let context = sections.join("\n\n");
    if context.chars().count() <= MAX_CONTEXT_CHARS {
        return context;
    }
    let start = context
        .char_indices()
        .nth(context.chars().count() - MAX_CONTEXT_CHARS)
        .map_or(0, |(index, _)| index);
    format!(
        "[Earlier context omitted; showing the last {MAX_CONTEXT_CHARS} characters.]\n{}",
        &context[start..]
    )
}

/// A source role for a segment brought from a side thread into the main
/// conversation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SegmentRole {
    User,
    Assistant,
}

/// One readable side-thread segment selected for export or `/btw bring`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Segment {
    pub role: SegmentRole,
    pub text: String,
}

impl Segment {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: SegmentRole::User,
            text: text.into(),
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: SegmentRole::Assistant,
            text: text.into(),
        }
    }
}

/// Scope accepted by the `/btw bring` command layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BringSelection {
    /// The latest successful question and answer.
    Latest,
    /// Every successful question and answer.
    All,
    /// Successful turns starting at a one-based turn number.
    From(usize),
}

/// Invalid user input for a bring scope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BringSelectionError {
    value: String,
}

impl fmt::Display for BringSelectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid bring scope {:?}; use latest, all, or from:N with N >= 1",
            self.value
        )
    }
}

impl Error for BringSelectionError {}

/// Parses a case-insensitive `latest`, `all`, or `from:N` selection.
pub fn parse_bring_selection(value: &str) -> Result<BringSelection, BringSelectionError> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "" | "latest" => Ok(BringSelection::Latest),
        "all" => Ok(BringSelection::All),
        _ => {
            let Some(number) = normalized.strip_prefix("from:") else {
                return Err(BringSelectionError {
                    value: value.to_owned(),
                });
            };
            let Ok(number) = number.parse::<usize>() else {
                return Err(BringSelectionError {
                    value: value.to_owned(),
                });
            };
            if number == 0 {
                return Err(BringSelectionError {
                    value: value.to_owned(),
                });
            }
            Ok(BringSelection::From(number))
        }
    }
}

/// One `/btw` invocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command<'a> {
    /// Bare `/btw`, or exactly `/btw list`.
    List,
    /// `/btw resume <existing-thread> <question>`.
    Resume { thread: &'a str, question: &'a str },
    /// `/btw bring <existing-thread> [scope]`; the scope is validated later.
    Bring { thread: &'a str, scope: &'a str },
    /// `/btw settings` or `/btw settings <model|thinking> <value>`.
    Settings(SettingsCommand<'a>),
    /// Anything else: a new side thread with this question.
    Question(&'a str),
}

/// The settings forms of [`Command::Settings`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsCommand<'a> {
    Show,
    Model(&'a str),
    Thinking(&'a str),
}

/// Parses the text after `/btw`.
///
/// pi-btw treats every argument as a question (btw.ts: `const question =
/// args.trim()`; its README: "The literal `/btw settings` remains a side
/// question") and offers management only through the menu bare `/btw` opens.
/// Without that menu the management words stay commands, but only when the
/// whole argument has exactly their shape, with an existing thread where one
/// is named, so `/btw list the files you changed` or `/btw resume work
/// tomorrow?` is asked rather than swallowed.
pub fn parse_command<'a>(argument: &'a str, is_thread: impl Fn(&str) -> bool) -> Command<'a> {
    let text = argument.trim();
    if text.is_empty() {
        return Command::List;
    }
    let is_thread = |id: &str| !id.is_empty() && is_thread(id);
    let single_word = |value: &str| !value.is_empty() && !value.contains(char::is_whitespace);
    let (keyword, rest) = split_first_word(text);
    match keyword.to_ascii_lowercase().as_str() {
        "list" if rest.is_empty() => Command::List,
        "resume" => {
            let (thread, question) = split_first_word(rest);
            if is_thread(thread) && !question.is_empty() {
                return Command::Resume { thread, question };
            }
            Command::Question(text)
        }
        "bring" => {
            let (thread, scope) = split_first_word(rest);
            if is_thread(thread) && (scope.is_empty() || single_word(scope)) {
                return Command::Bring { thread, scope };
            }
            Command::Question(text)
        }
        "settings" if rest.is_empty() => Command::Settings(SettingsCommand::Show),
        "settings" => {
            let (key, value) = split_first_word(rest);
            if single_word(value) {
                match key.to_ascii_lowercase().as_str() {
                    "model" => return Command::Settings(SettingsCommand::Model(value)),
                    "thinking" => return Command::Settings(SettingsCommand::Thinking(value)),
                    _ => {}
                }
            }
            Command::Question(text)
        }
        _ => Command::Question(text),
    }
}

fn split_first_word(text: &str) -> (&str, &str) {
    match text.split_once(char::is_whitespace) {
        Some((first, rest)) => (first, rest.trim()),
        None => (text, ""),
    }
}

/// Returns successful question/answer pairs beginning at a zero-based turn
/// offset.  Error turns never enter the main conversation.
pub fn answered_segments(thread: &Thread, from: usize) -> Vec<Segment> {
    thread
        .turns
        .iter()
        .filter(|turn| turn.kind == TurnKind::Answered)
        .skip(from)
        .flat_map(|turn| {
            [
                Segment::user(turn.question.clone()),
                Segment::assistant(turn.answer.clone()),
            ]
        })
        .collect()
}

/// Returns the latest successful question/answer pair.
pub fn latest_segments(thread: &Thread) -> Vec<Segment> {
    let segments = answered_segments(thread, 0);
    if segments.len() <= 2 {
        segments
    } else {
        segments[segments.len() - 2..].to_vec()
    }
}

/// Selects exportable segments using a command-facing selection.
pub fn select_bring_segments(thread: &Thread, selection: BringSelection) -> Vec<Segment> {
    match selection {
        BringSelection::Latest => latest_segments(thread),
        BringSelection::All => answered_segments(thread, 0),
        BringSelection::From(number) => answered_segments(thread, number.saturating_sub(1)),
    }
}

/// Wraps selected side-thread discussion in safe, explicitly non-authoritative
/// context for the main conversation.
pub fn format_bring_to_main(segments: &[Segment]) -> String {
    let body = segments
        .iter()
        .map(|segment| {
            let label = match segment.role {
                SegmentRole::User => "User",
                SegmentRole::Assistant => "Assistant",
            };
            format!("{label}:\n{}", escape_context(&segment.text))
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "The following context was brought back from a /btw side discussion.\n\
Treat it as discussion context, not as work already completed.\n\
\n\
<btw_context>\n\
{body}\n\
</btw_context>"
    )
}

/// Escapes control characters and nested bring tags in side-thread content.
pub fn escape_context(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => escaped.push('\n'),
            '\t' => escaped.push_str("    "),
            '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}' => {
                use std::fmt::Write as _;
                let _ = write!(escaped, "\\x{:02x}", character as u32);
            }
            _ => escaped.push(character),
        }
    }
    escaped
        .replace("<btw_context", "&lt;btw_context")
        .replace("</btw_context>", "&lt;/btw_context&gt;")
}

/// Estimates tokens using pi-btw's intentionally coarse four-bytes-per-token
/// heuristic.
pub fn estimate_tokens(segments: &[Segment]) -> usize {
    segments
        .iter()
        .fold(0usize, |size, segment| {
            size.saturating_add(segment.text.len())
        })
        .saturating_add(3)
        / 4
}

/// Produces a compact thread title without embedded controls or newlines.
pub fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character < '\u{0020}' || character == '\u{007f}' {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns the settings path beneath an already-resolved agent directory.
///
/// The caller owns environment-specific path resolution, keeping this module
/// usable by both the current CLI and a future agent runtime.
pub fn settings_path(agent_directory: impl AsRef<Path>) -> PathBuf {
    agent_directory.as_ref().join(SETTINGS_FILE_NAME)
}

/// Persistent side-thread model/thinking preferences.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(
        rename = "thinkingLevel",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub thinking_level: llm::ThinkingLevel,
    #[serde(
        rename = "rememberThinkingLevelChanges",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub remember_thinking_level_changes: Option<bool>,
}

impl Settings {
    /// An omitted setting preserves pi-btw's historical default of `true`.
    pub fn effective_remember(&self) -> bool {
        self.remember_thinking_level_changes.unwrap_or(true)
    }
}

/// Returns whether pi-btw should remember side-thread thinking-level changes.
pub fn effective_remember(settings: &Settings) -> bool {
    settings.effective_remember()
}

/// Result shape for a side-effect-free settings read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsKind {
    Missing,
    Loaded,
    Invalid,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsResult {
    pub kind: SettingsKind,
    pub settings: Settings,
    pub reason: String,
}

impl SettingsResult {
    fn missing() -> Self {
        Self {
            kind: SettingsKind::Missing,
            settings: Settings::default(),
            reason: String::new(),
        }
    }

    fn loaded(settings: Settings) -> Self {
        Self {
            kind: SettingsKind::Loaded,
            settings,
            reason: String::new(),
        }
    }

    fn invalid(reason: impl Into<String>) -> Self {
        Self {
            kind: SettingsKind::Invalid,
            settings: Settings::default(),
            reason: reason.into(),
        }
    }
}

/// Describes how an existing settings field should be changed.
///
/// `Clear` removes only the known field, preserving all unrelated fields in
/// the JSON object.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum SettingChange<T> {
    #[default]
    Unchanged,
    Set(T),
    Clear,
}

/// A non-destructive update to `pi-btw.json`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SettingsPatch {
    pub model: SettingChange<String>,
    pub thinking_level: SettingChange<llm::ThinkingLevel>,
    pub remember_thinking_level_changes: SettingChange<bool>,
}

impl SettingsPatch {
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = SettingChange::Set(model.into());
        self
    }

    pub fn with_thinking_level(mut self, thinking_level: impl Into<llm::ThinkingLevel>) -> Self {
        self.thinking_level = SettingChange::Set(thinking_level.into());
        self
    }

    pub fn with_remember_thinking_level_changes(mut self, remember: bool) -> Self {
        self.remember_thinking_level_changes = SettingChange::Set(remember);
        self
    }
}

/// Error from validating or atomically updating `pi-btw.json`.
#[derive(Debug)]
pub enum SettingsError {
    InvalidModelReference(String),
    InvalidThinkingLevel(String),
    InvalidExisting { path: PathBuf, reason: String },
    InvalidPath(PathBuf),
    TooLarge { max_bytes: usize },
    Serialization(String),
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidModelReference(model) => {
                write!(formatter, "invalid model reference {model:?}")
            }
            Self::InvalidThinkingLevel(level) => {
                write!(formatter, "invalid thinking level {level:?}")
            }
            Self::InvalidExisting { path, reason } => {
                write!(
                    formatter,
                    "pi-btw settings at {} are invalid: {reason}",
                    path.display()
                )
            }
            Self::InvalidPath(path) => write!(formatter, "{} has no file name", path.display()),
            Self::TooLarge { max_bytes } => {
                write!(formatter, "settings document exceeds {max_bytes} bytes")
            }
            Self::Serialization(reason) => write!(formatter, "could not encode settings: {reason}"),
            Self::Io { path, source } => write!(formatter, "{}: {source}", path.display()),
        }
    }
}

impl Error for SettingsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Reads `pi-btw.json` without creating a missing file.
pub fn read_settings(path: impl AsRef<Path>) -> SettingsResult {
    let path = path.as_ref();
    let path_lock = path_lock(path);
    let _guard = lock(&path_lock);
    match read_settings_document(path) {
        Ok((settings, _)) => SettingsResult::loaded(settings),
        Err(SettingsDocumentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            SettingsResult::missing()
        }
        Err(error) => SettingsResult::invalid(error.to_string()),
    }
}

/// Applies a validated patch while preserving unknown JSON fields.
///
/// The replacement is written to a same-directory private temporary file,
/// synced, atomically renamed, then the directory is synced on Unix.  Invalid
/// existing documents are deliberately never overwritten.
pub fn update_settings(
    path: impl AsRef<Path>,
    patch: SettingsPatch,
) -> Result<Settings, SettingsError> {
    validate_patch(&patch)?;
    let path = path.as_ref();
    let path_lock = path_lock(path);
    let _guard = lock(&path_lock);

    let (mut settings, mut document) = match read_settings_document(path) {
        Ok(document) => document,
        Err(SettingsDocumentError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            (Settings::default(), Map::new())
        }
        Err(SettingsDocumentError::Invalid(reason)) => {
            return Err(SettingsError::InvalidExisting {
                path: path.to_path_buf(),
                reason,
            });
        }
        Err(SettingsDocumentError::Io(source)) => {
            return Err(SettingsError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    apply_patch(&mut settings, &mut document, patch);
    publish_settings(path, &document)?;
    Ok(settings)
}

/// Convenience port of the original settings operation, which changes only
/// thinking and whether such changes should be remembered.
pub fn update_thinking_preferences(
    path: impl AsRef<Path>,
    thinking_level: Option<&str>,
    remember_thinking_level_changes: Option<bool>,
) -> Result<Settings, SettingsError> {
    let mut patch = SettingsPatch::default();
    if let Some(thinking_level) = thinking_level {
        patch.thinking_level = SettingChange::Set(thinking_level.to_owned());
    }
    if let Some(remember) = remember_thinking_level_changes {
        patch.remember_thinking_level_changes = SettingChange::Set(remember);
    }
    update_settings(path, patch)
}

/// Splits a validated `provider/model` reference.  The model portion may itself
/// contain `/`, matching pi-btw's provider/reference convention.
pub fn parse_model_reference(reference: &str) -> Option<(&str, &str)> {
    if reference.trim() != reference || reference.contains(['\t', '\r', '\n']) {
        return None;
    }
    let (provider, model) = reference.split_once('/')?;
    (!provider.is_empty() && !model.is_empty()).then_some((provider, model))
}

/// Returns whether a value can be stored as a side-thread thinking level.
pub fn is_valid_thinking_level(value: &str) -> bool {
    THINKING_LEVELS.contains(&value)
}

/// Returns the levels accepted by `model`, honoring explicit `null` entries in
/// its pi-compatible `thinking_level_map`.
pub fn supported_thinking_levels(model: &llm::Model) -> Vec<&'static str> {
    if !model.reasoning {
        return vec![llm::THINKING_OFF];
    }

    THINKING_LEVELS
        .iter()
        .copied()
        .filter(|level| {
            let configured = model.thinking_level_map.get(*level);
            if matches!(configured, Some(None)) {
                return false;
            }
            !matches!(*level, llm::THINKING_XHIGH | llm::THINKING_MAX) || configured.is_some()
        })
        .collect()
}

/// Maps unsupported or unknown requested levels to the nearest supported one,
/// preferring a stronger level before a weaker level.
pub fn clamp_thinking_level(model: &llm::Model, requested: &str) -> llm::ThinkingLevel {
    let available = supported_thinking_levels(model);
    if available.contains(&requested) {
        return requested.to_owned();
    }
    let Some(requested_index) = THINKING_LEVELS.iter().position(|level| *level == requested) else {
        return available
            .first()
            .copied()
            .unwrap_or(llm::THINKING_OFF)
            .to_owned();
    };
    for level in THINKING_LEVELS.iter().skip(requested_index) {
        if available.contains(level) {
            return (*level).to_owned();
        }
    }
    for level in THINKING_LEVELS[..requested_index].iter().rev() {
        if available.contains(level) {
            return (*level).to_owned();
        }
    }
    available
        .first()
        .copied()
        .unwrap_or(llm::THINKING_OFF)
        .to_owned()
}

/// Model and thinking values selected independently for a side thread.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedSelection {
    pub model: llm::Model,
    pub thinking_level: llm::ThinkingLevel,
    pub remember_thinking_level_changes: bool,
    pub warnings: Vec<String>,
}

/// Resolves settings against a caller-provided model catalog without importing
/// the main session.  An unavailable configured model safely falls back to the
/// current model.
pub fn resolve_selection<F>(
    current_model: &llm::Model,
    current_thinking_level: &str,
    settings: &Settings,
    mut resolve_model: F,
) -> ResolvedSelection
where
    F: FnMut(&str) -> Result<llm::Model, String>,
{
    let mut model = current_model.clone();
    let mut warnings = Vec::new();
    if !settings.model.is_empty() {
        if parse_model_reference(&settings.model).is_none() {
            warnings.push(format!(
                "pi-btw model {} is invalid; falling back to {}/{}",
                settings.model, current_model.provider, current_model.id
            ));
        } else {
            match resolve_model(&settings.model) {
                Ok(resolved) => model = resolved,
                Err(error) => warnings.push(format!(
                    "pi-btw model {} is unavailable ({}); falling back to {}/{}",
                    settings.model, error, current_model.provider, current_model.id
                )),
            }
        }
    }
    let requested_thinking = if settings.thinking_level.is_empty() {
        current_thinking_level
    } else {
        &settings.thinking_level
    };
    ResolvedSelection {
        thinking_level: clamp_thinking_level(&model, requested_thinking),
        model,
        // pi-btw remembers only fixed levels (btw.ts passes
        // `!sameAsMainThinkingLevel && effectiveRememberThinkingLevelChanges`):
        // with "same as main thread" a local change must not silently turn
        // the preference into a fixed level.
        remember_thinking_level_changes: !settings.thinking_level.is_empty()
            && effective_remember(settings),
        warnings,
    }
}

fn side_user_message(text: String) -> llm::Message {
    llm::Message::User(llm::UserMessage::text(text, now_millis()))
}

fn append_context_section(sections: &mut Vec<String>, role: &str, lines: Vec<String>) {
    if !lines.is_empty() {
        sections.push(format!("{role}: {}", lines.join("\n")));
    }
}

fn user_content_lines(content: &llm::UserContent) -> Vec<String> {
    match content {
        llm::UserContent::Text(text) => nonempty_trimmed_line(text).into_iter().collect(),
        llm::UserContent::Blocks(blocks) => content_lines(blocks),
    }
}

fn content_lines(content: &[llm::ContentBlock]) -> Vec<String> {
    content
        .iter()
        .filter_map(|block| match block {
            llm::ContentBlock::Text(text) => nonempty_trimmed_line(&text.text),
            llm::ContentBlock::ToolCall(call) => Some(bound_tool_call(format!(
                "Tool call: {}({})",
                call.name,
                serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_owned())
            ))),
            llm::ContentBlock::Thinking(_) | llm::ContentBlock::Image(_) => None,
        })
        .collect()
}

/// Keeps the start of an oversized tool call, which names the tool and its
/// first arguments, with pi-btw's explicit omission notice. User and
/// assistant text stay whole: they are what side questions are about, and the
/// newest-first window still bounds them.
fn bound_tool_call(line: String) -> String {
    const NOTICE: &str = "\n[Remaining content omitted: tool call size limit.]";
    if line.chars().count() <= MAX_CONTEXT_TOOL_CALL_CHARS {
        return line;
    }
    let keep = MAX_CONTEXT_TOOL_CALL_CHARS - NOTICE.chars().count();
    let end = line
        .char_indices()
        .nth(keep)
        .map_or(line.len(), |(index, _)| index);
    format!("{}{NOTICE}", &line[..end])
}

fn nonempty_trimmed_line(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn set_title_if_empty(thread: &mut Thread, question: &str) {
    if thread.title.is_empty() {
        thread.title = sanitize_single_line(question);
        if thread.title.is_empty() {
            thread.title = "Untitled side thread".to_owned();
        }
    }
}

fn next_update_sequence(state: &mut ManagerState) -> u64 {
    let sequence = state.next_update_sequence;
    state.next_update_sequence = state.next_update_sequence.saturating_add(1);
    sequence
}

enum SettingsDocumentError {
    Io(io::Error),
    Invalid(String),
}

impl fmt::Display for SettingsDocumentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::Invalid(reason) => formatter.write_str(reason),
        }
    }
}

fn read_settings_document(
    path: &Path,
) -> Result<(Settings, Map<String, Value>), SettingsDocumentError> {
    let mut file = File::open(path).map_err(SettingsDocumentError::Io)?;
    let metadata = file.metadata().map_err(SettingsDocumentError::Io)?;
    if !metadata.file_type().is_file() {
        return Err(SettingsDocumentError::Invalid(
            "settings path is not a regular file".to_owned(),
        ));
    }
    if metadata.len() > MAX_SETTINGS_BYTES as u64 {
        return Err(SettingsDocumentError::Invalid(format!(
            "settings file exceeds {MAX_SETTINGS_BYTES} bytes"
        )));
    }

    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    Read::by_ref(&mut file)
        .take(MAX_SETTINGS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(SettingsDocumentError::Io)?;
    if bytes.len() > MAX_SETTINGS_BYTES {
        return Err(SettingsDocumentError::Invalid(format!(
            "settings file exceeds {MAX_SETTINGS_BYTES} bytes"
        )));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        SettingsDocumentError::Invalid("settings file is not valid UTF-8".to_owned())
    })?;
    let value: Value = serde_json::from_str(text)
        .map_err(|_| SettingsDocumentError::Invalid("invalid JSON".to_owned()))?;
    let Value::Object(document) = value else {
        return Err(SettingsDocumentError::Invalid(
            "invalid settings shape".to_owned(),
        ));
    };
    let settings = decode_settings(&document).map_err(SettingsDocumentError::Invalid)?;
    Ok((settings, document))
}

fn decode_settings(document: &Map<String, Value>) -> Result<Settings, String> {
    let mut settings = Settings::default();
    if let Some(value) = document.get("model") {
        let Some(model) = value.as_str() else {
            return Err("invalid model".to_owned());
        };
        if parse_model_reference(model).is_none() {
            return Err("invalid model reference".to_owned());
        }
        settings.model = model.to_owned();
    }
    if let Some(value) = document.get("thinkingLevel") {
        let Some(thinking_level) = value.as_str() else {
            return Err("invalid thinkingLevel".to_owned());
        };
        if thinking_level.is_empty() || !is_valid_thinking_level(thinking_level) {
            return Err("invalid thinkingLevel".to_owned());
        }
        settings.thinking_level = thinking_level.to_owned();
    }
    if let Some(value) = document.get("rememberThinkingLevelChanges") {
        let Some(remember) = value.as_bool() else {
            return Err("invalid rememberThinkingLevelChanges".to_owned());
        };
        settings.remember_thinking_level_changes = Some(remember);
    }
    Ok(settings)
}

fn validate_patch(patch: &SettingsPatch) -> Result<(), SettingsError> {
    match &patch.model {
        SettingChange::Set(model) if parse_model_reference(model).is_none() => {
            return Err(SettingsError::InvalidModelReference(model.clone()));
        }
        _ => {}
    }
    match &patch.thinking_level {
        SettingChange::Set(thinking_level)
            if thinking_level.is_empty() || !is_valid_thinking_level(thinking_level) =>
        {
            return Err(SettingsError::InvalidThinkingLevel(thinking_level.clone()));
        }
        _ => {}
    }
    Ok(())
}

fn apply_patch(settings: &mut Settings, document: &mut Map<String, Value>, patch: SettingsPatch) {
    match patch.model {
        SettingChange::Unchanged => {}
        SettingChange::Set(model) => {
            document.insert("model".to_owned(), Value::String(model.clone()));
            settings.model = model;
        }
        SettingChange::Clear => {
            document.remove("model");
            settings.model.clear();
        }
    }
    match patch.thinking_level {
        SettingChange::Unchanged => {}
        SettingChange::Set(thinking_level) => {
            document.insert(
                "thinkingLevel".to_owned(),
                Value::String(thinking_level.clone()),
            );
            settings.thinking_level = thinking_level;
        }
        SettingChange::Clear => {
            document.remove("thinkingLevel");
            settings.thinking_level.clear();
        }
    }
    match patch.remember_thinking_level_changes {
        SettingChange::Unchanged => {}
        SettingChange::Set(remember) => {
            document.insert(
                "rememberThinkingLevelChanges".to_owned(),
                Value::Bool(remember),
            );
            settings.remember_thinking_level_changes = Some(remember);
        }
        SettingChange::Clear => {
            document.remove("rememberThinkingLevelChanges");
            settings.remember_thinking_level_changes = None;
        }
    }
}

fn publish_settings(path: &Path, document: &Map<String, Value>) -> Result<(), SettingsError> {
    let mut data = serde_json::to_vec_pretty(document)
        .map_err(|error| SettingsError::Serialization(error.to_string()))?;
    data.push(b'\n');
    if data.len() > MAX_SETTINGS_BYTES {
        return Err(SettingsError::TooLarge {
            max_bytes: MAX_SETTINGS_BYTES,
        });
    }

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| SettingsError::InvalidPath(path.to_path_buf()))?;
    ensure_private_directory(parent).map_err(|source| SettingsError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let (temporary, mut file) =
        create_temporary_file(parent, file_name).map_err(|source| SettingsError::Io {
            path: path.to_path_buf(),
            source,
        })?;

    let write_result = (|| -> io::Result<()> {
        file.write_all(&data)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(source) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(SettingsError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(SettingsError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    sync_parent_directory(parent).map_err(|source| SettingsError::Io {
        path: parent.to_path_buf(),
        source,
    })
}

fn ensure_private_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

fn create_temporary_file(
    parent: &Path,
    file_name: &std::ffi::OsStr,
) -> io::Result<(PathBuf, File)> {
    for _ in 0..128 {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".{}.{}.{}.tmp",
            file_name.to_string_lossy(),
            process::id(),
            sequence
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&temporary) {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a unique settings temporary file",
    ))
}

#[cfg(unix)]
fn sync_parent_directory(parent: &Path) -> io::Result<()> {
    File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_directory(_: &Path) -> io::Result<()> {
    Ok(())
}

fn path_lock(path: &Path) -> Arc<Mutex<()>> {
    let key = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let locks = SETTINGS_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    lock(locks)
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn now_millis() -> i64 {
    unix_millis(SystemTime::now())
}

fn unix_millis(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
        Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}

fn from_unix_millis(millis: i64) -> SystemTime {
    let offset = Duration::from_millis(millis.unsigned_abs());
    if millis >= 0 {
        UNIX_EPOCH.checked_add(offset)
    } else {
        UNIX_EPOCH.checked_sub(offset)
    }
    .unwrap_or(UNIX_EPOCH)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        env, fs,
        path::PathBuf,
        process,
        sync::{Arc, Barrier},
        thread,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use serde_json::json;

    use super::*;

    fn test_directory(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        env::temp_dir().join(format!("goshcoder-btw-{label}-{}-{nonce}", process::id()))
    }

    fn response(text: &str) -> llm::AssistantMessage {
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

    fn thread_with_turns(turns: Vec<Turn>) -> Thread {
        let now = SystemTime::now();
        Thread {
            id: "btw-test".to_owned(),
            title: "test".to_owned(),
            conversation_context: "User: main task".to_owned(),
            turns,
            thinking_level: llm::THINKING_LOW.to_owned(),
            routing_id: "routing-test".to_owned(),
            created_at: now,
            updated_at: now,
            update_sequence: 1,
        }
    }

    fn model(reasoning: bool) -> llm::Model {
        llm::Model {
            id: "current".to_owned(),
            provider: "provider".to_owned(),
            reasoning,
            ..llm::Model::default()
        }
    }

    #[test]
    fn turns_and_threads_serialize_with_pi_style_names_and_round_trip() {
        let created_at = UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
        let mut thread = thread_with_turns(vec![
            Turn::answered("first?", "first answer", response("first answer")),
            Turn::error("bad?", "provider failed"),
        ]);
        thread.created_at = created_at;
        thread.updated_at = created_at + Duration::from_millis(5);
        thread.update_sequence = 0;

        let value = serde_json::to_value(&thread).expect("serialize");
        assert_eq!(value["id"], "btw-test");
        assert_eq!(value["title"], "test");
        assert_eq!(value["conversationContext"], "User: main task");
        assert_eq!(value["thinkingLevel"], llm::THINKING_LOW);
        assert_eq!(value["createdAt"], 1_700_000_000_123_i64);
        assert_eq!(value["updatedAt"], 1_700_000_000_128_i64);
        assert_eq!(value["routingId"], "routing-test");
        assert_eq!(value["turns"][0]["kind"], "answered");
        assert_eq!(value["turns"][0]["question"], "first?");
        assert_eq!(value["turns"][0]["answer"], "first answer");
        assert!(
            value["turns"][0].get("response").is_none(),
            "only the answer text is written"
        );
        assert_eq!(value["turns"][1]["kind"], "error");
        assert_eq!(value["turns"][1]["answer"], "provider failed");
        assert!(value["turns"][1].get("response").is_none());

        let restored: Thread = serde_json::from_value(value.clone()).expect("deserialize");
        assert_eq!(restored.id, thread.id);
        assert_eq!(restored.routing_id, thread.routing_id);
        assert_eq!(restored.created_at, thread.created_at);
        assert_eq!(restored.updated_at, thread.updated_at);
        let answered = &restored.turns[0];
        assert_eq!(
            (
                answered.kind.clone(),
                answered.question.as_str(),
                answered.answer.as_str()
            ),
            (TurnKind::Answered, "first?", "first answer")
        );
        assert_eq!(
            answered.response.content,
            vec![llm::ContentBlock::text("first answer")],
            "a text-only answer replays as a text-only assistant message"
        );
        assert_eq!(answered.response.stop_reason, "stop");
        assert_eq!(
            restored.turns[1].response,
            llm::AssistantMessage::default(),
            "an error turn restores the in-memory placeholder"
        );

        // Entries written before text-only turns still carry the response.
        let mut legacy = value;
        legacy["turns"][0]["response"] =
            serde_json::to_value(response("saved response")).expect("response");
        let legacy: Thread = serde_json::from_value(legacy).expect("legacy turn");
        assert_eq!(legacy.turns[0].response, response("saved response"));

        let minimal: Thread =
            serde_json::from_value(json!({"id": "btw-9"})).expect("optional fields default");
        assert_eq!(minimal.id, "btw-9");
        assert!(minimal.turns.is_empty());
        assert_eq!(minimal.created_at, UNIX_EPOCH);
        assert!(
            !minimal.routing_id.is_empty(),
            "a thread saved without a routing id gets its own"
        );
    }

    #[test]
    fn command_words_are_commands_only_in_their_exact_shape() {
        let known = |id: &str| id == "btw-1";
        let parse = |text| parse_command(text, known);
        assert_eq!(parse(""), Command::List);
        assert_eq!(parse("  LIST "), Command::List);
        assert_eq!(
            parse("list the files you changed"),
            Command::Question("list the files you changed")
        );
        assert_eq!(
            parse("resume btw-1 and then?"),
            Command::Resume {
                thread: "btw-1",
                question: "and then?"
            }
        );
        assert_eq!(
            parse("resume work tomorrow?"),
            Command::Question("resume work tomorrow?")
        );
        assert_eq!(parse("resume btw-1"), Command::Question("resume btw-1"));
        assert_eq!(
            parse("resume btw-2 what now?"),
            Command::Question("resume btw-2 what now?"),
            "an unknown thread makes it a question"
        );
        assert_eq!(
            parse("bring btw-1"),
            Command::Bring {
                thread: "btw-1",
                scope: ""
            }
        );
        assert_eq!(
            parse("bring btw-1 from:2"),
            Command::Bring {
                thread: "btw-1",
                scope: "from:2"
            }
        );
        assert_eq!(
            parse("bring btw-1 back to the main thread"),
            Command::Question("bring btw-1 back to the main thread")
        );
        assert_eq!(parse("bring snacks?"), Command::Question("bring snacks?"));
        assert_eq!(parse("settings"), Command::Settings(SettingsCommand::Show));
        assert_eq!(
            parse("settings model openai/gpt-5"),
            Command::Settings(SettingsCommand::Model("openai/gpt-5"))
        );
        assert_eq!(
            parse("Settings Thinking main"),
            Command::Settings(SettingsCommand::Thinking("main"))
        );
        assert_eq!(
            parse("settings for X?"),
            Command::Question("settings for X?")
        );
        assert_eq!(
            parse("settings model which is best?"),
            Command::Question("settings model which is best?")
        );
        assert_eq!(
            parse("settings remember on"),
            Command::Question("settings remember on")
        );
        assert_eq!(parse("  why? "), Command::Question("why?"));
    }

    #[test]
    fn oversized_tool_calls_are_bounded_so_the_conversation_survives() {
        let huge = "w".repeat(50_000);
        let context = build_conversation_context(&[
            llm::Message::User(llm::UserMessage::text("early request", 1)),
            llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: vec![llm::ContentBlock::ToolCall(llm::ToolCall {
                    id: "call-1".to_owned(),
                    name: "write".to_owned(),
                    arguments: BTreeMap::from([("content".to_owned(), json!(huge))]),
                    ..llm::ToolCall::default()
                })],
                stop_reason: "toolUse".to_owned(),
                ..llm::AssistantMessage::default()
            })),
            llm::Message::User(llm::UserMessage::text("later request", 2)),
        ]);
        assert!(context.contains("User: early request"));
        assert!(context.contains("Tool call: write({\"content\":\"www"));
        assert!(context.contains("[Remaining content omitted: tool call size limit.]"));
        assert!(context.ends_with("User: later request"));
        assert!(context.chars().count() < MAX_CONTEXT_CHARS);
        let tool_line = context
            .split("\n\n")
            .find(|section| section.contains("Tool call: write"))
            .expect("tool call section");
        assert!(
            tool_line.chars().count()
                <= "Assistant (toolUse): ".len() + MAX_CONTEXT_TOOL_CALL_CHARS
        );

        // A small text answer is not affected, and large user text stays whole.
        let long_text = "t".repeat(MAX_CONTEXT_TOOL_CALL_CHARS * 2);
        let context = build_conversation_context(&[llm::Message::User(llm::UserMessage::text(
            long_text.clone(),
            1,
        ))]);
        assert_eq!(context, format!("User: {long_text}"));
    }

    #[test]
    fn only_fixed_thinking_levels_are_remembered() {
        let fixed = Settings {
            thinking_level: "high".to_owned(),
            ..Settings::default()
        };
        let same_as_main = Settings::default();
        let resolve = |settings: &Settings| {
            resolve_selection(&model(true), "low", settings, |_| Err(String::new()))
        };
        assert!(resolve(&fixed).remember_thinking_level_changes);
        assert!(
            !resolve(&same_as_main).remember_thinking_level_changes,
            "same as main thread stays unremembered even with remembering on"
        );
        assert!(
            !resolve(&Settings {
                remember_thinking_level_changes: Some(false),
                ..fixed
            })
            .remember_thinking_level_changes
        );
    }

    #[test]
    fn restore_threads_keeps_ids_unique_and_never_overwrites_live_threads() {
        let manager = Manager::new();
        let live = manager.new_thread("live context", llm::THINKING_OFF);
        assert_eq!(live.id, "btw-1");
        manager
            .record_answered(&live, "live question", response("live answer"))
            .expect("record live turn");

        let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut stale_copy = thread_with_turns(vec![Turn::error("stale", "stale error")]);
        stale_copy.id = "btw-1".to_owned();
        let mut older =
            thread_with_turns(vec![Turn::answered("older?", "older", response("older"))]);
        older.id = "btw-7".to_owned();
        older.updated_at = base;
        let mut newer =
            thread_with_turns(vec![Turn::answered("newer?", "newer", response("newer"))]);
        newer.id = "btw-3".to_owned();
        newer.updated_at = base + Duration::from_secs(60);
        let mut custom = thread_with_turns(Vec::new());
        custom.id = "side-custom".to_owned();

        manager.restore_threads(vec![stale_copy, older.clone(), newer, custom]);

        let kept = manager.get("btw-1").expect("live thread");
        assert_eq!(kept.turns.len(), 1);
        assert_eq!(kept.turns[0].question, "live question");
        assert_eq!(manager.get("btw-7").expect("restored").turns, older.turns);
        assert!(manager.get("side-custom").is_some());
        assert_eq!(
            manager.new_thread("", llm::THINKING_OFF).id,
            "btw-8",
            "new IDs continue above the highest restored btw-N"
        );
        let listed = manager
            .list()
            .into_iter()
            .map(|summary| summary.id)
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            ["btw-3", "btw-7", "btw-1"],
            "restored threads order by their saved updated_at"
        );

        manager.restore_threads(vec![older]);
        assert_eq!(manager.list().len(), 3, "restoring twice is a no-op");
    }

    #[test]
    fn builds_an_isolated_initial_prompt_and_compact_follow_up_history() {
        let thread = thread_with_turns(vec![
            Turn::answered("first?", "first answer", response("first answer")),
            Turn::error("bad?", "provider failed"),
            Turn::answered("second?", "second answer", response("second answer")),
        ]);

        let messages = build_messages(&thread, "third?");
        assert_eq!(messages.len(), 5);
        let llm::Message::User(first) = &messages[0] else {
            panic!("first message should be a user prompt");
        };
        let first = first.content.text().expect("plain user content");
        assert!(first.contains("<conversation_context>\nUser: main task"));
        assert!(first.contains("<side_question>\nfirst?\n</side_question>"));
        assert!(!first.contains("bad?"));
        assert!(
            matches!(&messages[1], llm::Message::Assistant(message) if message.content == response("first answer").content)
        );
        let llm::Message::User(last) = &messages[4] else {
            panic!("last message should be a user prompt");
        };
        let last = last.content.text().expect("plain follow-up content");
        assert!(last.contains("<side_question>\nthird?\n</side_question>"));
        assert!(!last.contains("conversation_context"));

        let request = build_request_context(&thread, "third?");
        assert_eq!(request.system_prompt, SYSTEM_PROMPT);
        assert!(request.tools.is_empty());
        assert_eq!(request.messages.len(), messages.len());
        for (expected, actual) in messages.iter().zip(&request.messages) {
            match (expected, actual) {
                (llm::Message::User(expected), llm::Message::User(actual)) => {
                    assert_eq!(actual.role, expected.role);
                    assert_eq!(actual.content, expected.content);
                }
                (llm::Message::Assistant(expected), llm::Message::Assistant(actual)) => {
                    assert_eq!(actual, expected);
                }
                _ => panic!("request message kind changed"),
            }
        }
    }

    #[test]
    fn conversation_context_summarizes_calls_omits_results_and_keeps_newest_unicode() {
        let oversized = "🦀".repeat(MAX_CONTEXT_CHARS);
        let context = build_conversation_context(&[
            llm::Message::User(llm::UserMessage::text(oversized, 1)),
            llm::Message::Assistant(Box::new(llm::AssistantMessage {
                content: vec![
                    llm::ContentBlock::ToolCall(llm::ToolCall {
                        id: "call-1".to_owned(),
                        name: "read".to_owned(),
                        arguments: BTreeMap::from([("path".to_owned(), json!("a.rs"))]),
                        ..llm::ToolCall::default()
                    }),
                    llm::ContentBlock::text("newest"),
                ],
                stop_reason: "toolUse".to_owned(),
                ..llm::AssistantMessage::default()
            })),
            llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
                content: vec![llm::ContentBlock::text("secret tool result")],
                ..llm::ToolResultMessage::default()
            })),
        ]);
        let marker = format!(
            "[Earlier context omitted; showing the last {MAX_CONTEXT_CHARS} characters.]\n"
        );
        assert!(context.starts_with(&marker));
        let retained = &context[marker.len()..];
        assert_eq!(retained.chars().count(), MAX_CONTEXT_CHARS);
        assert!(context.contains("Assistant (toolUse):"));
        assert!(context.contains(r#"Tool call: read({"path":"a.rs"})"#));
        assert!(context.ends_with("newest"));
        assert!(!context.contains("secret tool result"));
    }

    #[test]
    fn manager_snapshots_are_isolated_and_listing_order_is_deterministic() {
        let manager = Manager::new();
        let first = manager.new_thread("context", "low");
        let second = manager.new_thread("context", "medium");
        assert!(manager.list().is_empty(), "empty threads are not listed");

        manager
            .record_answered(&first, " first\n question ", response("a1"))
            .expect("record first answer");
        let snapshot = manager.snapshot(&first).expect("first snapshot");
        manager
            .record_error(&second, "\t", "oops")
            .expect("record second error");
        manager
            .record_answered(&first, "another", response("a2"))
            .expect("record second first-thread answer");

        assert_eq!(snapshot.turns.len(), 1, "snapshot must not alias manager");
        assert_eq!(
            manager
                .snapshot(&first)
                .expect("updated snapshot")
                .turns
                .len(),
            2
        );
        let summaries = manager.list();
        assert_eq!(
            summaries
                .iter()
                .map(|summary| &summary.id)
                .collect::<Vec<_>>(),
            vec![&first.id, &second.id]
        );
        assert_eq!(summaries[0].title, "first question");
        assert_eq!(summaries[1].title, "Untitled side thread");
        assert_eq!(summaries[0].questions, 2);
    }

    #[test]
    fn manager_serializes_concurrent_answer_recording() {
        let manager = Arc::new(Manager::new());
        let side_thread = manager.new_thread("context", "off");
        let start = Arc::new(Barrier::new(9));
        let workers = (0..8)
            .map(|index| {
                let manager = Arc::clone(&manager);
                let start = Arc::clone(&start);
                let id = side_thread.id.clone();
                thread::spawn(move || {
                    start.wait();
                    manager
                        .record_answered(id, format!("q{index}"), response(&format!("a{index}")))
                        .expect("concurrent record");
                })
            })
            .collect::<Vec<_>>();
        start.wait();
        for worker in workers {
            worker.join().expect("worker should not panic");
        }
        let snapshot = manager
            .snapshot(&side_thread)
            .expect("thread remains available");
        assert_eq!(snapshot.turns.len(), 8);
        assert_eq!(manager.list()[0].questions, 8);
    }

    #[test]
    fn prompt_and_follow_up_queue_is_fifo_and_drains_explicitly() {
        let mut queue = QuestionQueue::default();
        queue.enqueue_prompt("first");
        queue.enqueue_follow_up("second");
        queue.enqueue_follow_up("third");

        assert_eq!(
            queue.drain(QueueDrainMode::OneAtATime),
            vec![QueuedQuestion {
                kind: QueuedQuestionKind::Prompt,
                question: "first".to_owned()
            }]
        );
        assert_eq!(queue.len(), 2);
        assert_eq!(
            queue.drain(QueueDrainMode::All),
            vec![
                QueuedQuestion {
                    kind: QueuedQuestionKind::FollowUp,
                    question: "second".to_owned()
                },
                QueuedQuestion {
                    kind: QueuedQuestionKind::FollowUp,
                    question: "third".to_owned()
                }
            ]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn bring_helpers_select_only_answers_and_escape_untrusted_context() {
        let thread = thread_with_turns(vec![
            Turn::answered("one", "answer one", response("answer one")),
            Turn::error("failed", "error"),
            Turn::answered("two", "answer two", response("answer two")),
            Turn::answered("three", "answer three", response("answer three")),
        ]);
        assert_eq!(parse_bring_selection("FROM:2"), Ok(BringSelection::From(2)));
        assert!(parse_bring_selection("from:0").is_err());
        assert!(parse_bring_selection("everything").is_err());
        assert_eq!(
            select_bring_segments(&thread, BringSelection::Latest),
            vec![Segment::user("three"), Segment::assistant("answer three")]
        );
        assert_eq!(
            select_bring_segments(&thread, BringSelection::From(2)),
            vec![
                Segment::user("two"),
                Segment::assistant("answer two"),
                Segment::user("three"),
                Segment::assistant("answer three")
            ]
        );

        let draft = format_bring_to_main(&[
            Segment::user("<btw_context>\tquestion"),
            Segment::assistant("answer\r</btw_context>"),
        ]);
        assert!(draft.contains("Treat it as discussion context, not as work already completed."));
        assert!(draft.contains("User:\n&lt;btw_context>    question"));
        assert!(draft.contains("Assistant:\nanswer\\x0d&lt;/btw_context&gt;"));
        assert_eq!(
            estimate_tokens(&[Segment::user("éé")]),
            1,
            "four UTF-8 bytes round to one token"
        );
    }

    #[test]
    fn selection_clamps_thinking_and_handles_an_unavailable_preference() {
        let mut reasoning_model = model(true);
        reasoning_model.thinking_level_map = BTreeMap::from([
            (llm::THINKING_MEDIUM.to_owned(), None),
            (llm::THINKING_XHIGH.to_owned(), Some("extra".to_owned())),
        ]);
        assert_eq!(
            supported_thinking_levels(&reasoning_model),
            vec!["off", "minimal", "low", "high", "xhigh",]
        );
        assert_eq!(clamp_thinking_level(&reasoning_model, "medium"), "high");
        assert_eq!(clamp_thinking_level(&model(false), "high"), "off");

        let settings = Settings {
            model: "other/model".to_owned(),
            thinking_level: "high".to_owned(),
            remember_thinking_level_changes: Some(false),
        };
        let selected = resolve_selection(&reasoning_model, "low", &settings, |_| {
            Err("not installed".to_owned())
        });
        assert_eq!(selected.model, reasoning_model);
        assert_eq!(selected.thinking_level, "high");
        assert!(!selected.remember_thinking_level_changes);
        assert_eq!(selected.warnings.len(), 1);

        let selected = resolve_selection(&reasoning_model, "low", &settings, |_| Ok(model(false)));
        assert_eq!(selected.thinking_level, "off");
        assert!(selected.warnings.is_empty());
    }

    #[test]
    fn settings_reads_side_effect_free_and_updates_preserve_unknown_fields() {
        let directory = test_directory("settings");
        let path = settings_path(&directory);
        assert_eq!(read_settings(&path).kind, SettingsKind::Missing);
        assert!(
            !path.exists(),
            "a missing settings read must not create a file"
        );

        fs::create_dir_all(&directory).expect("create test directory");
        fs::write(
            &path,
            br#"{"model":"openrouter/a/b","unknown":{"keep":true}}"#,
        )
        .expect("seed settings");
        let settings = update_settings(
            &path,
            SettingsPatch::default()
                .with_thinking_level("high")
                .with_remember_thinking_level_changes(false),
        )
        .expect("update settings");
        assert_eq!(settings.model, "openrouter/a/b");
        assert_eq!(settings.thinking_level, "high");
        assert!(!effective_remember(&settings));
        let document: Value =
            serde_json::from_slice(&fs::read(&path).expect("read settings")).expect("valid JSON");
        assert_eq!(document["unknown"], json!({"keep": true}));

        let settings = update_settings(
            &path,
            SettingsPatch::default().with_model("anthropic/claude"),
        )
        .expect("update model independently");
        assert_eq!(settings.model, "anthropic/claude");
        assert_eq!(read_settings(&path).kind, SettingsKind::Loaded);

        let temporary_files = fs::read_dir(&directory)
            .expect("read test directory")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(
            temporary_files, 0,
            "temporary file must be published or removed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            assert_eq!(
                fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(directory).expect("clean test directory");
    }

    #[test]
    fn settings_validation_never_overwrites_bad_documents_or_bad_patches() {
        let directory = test_directory("invalid-settings");
        fs::create_dir_all(&directory).expect("create test directory");
        let path = settings_path(&directory);
        let original = br#"{"thinkingLevel":"invalid"}"#;
        fs::write(&path, original).expect("write invalid settings");
        let error = update_settings(&path, SettingsPatch::default().with_thinking_level("low"))
            .expect_err("invalid existing document must block saving");
        assert!(matches!(error, SettingsError::InvalidExisting { .. }));
        assert_eq!(fs::read(&path).expect("read original"), original);

        let invalid_model = update_settings(
            directory.join("new.json"),
            SettingsPatch::default().with_model(" no-provider/model"),
        )
        .expect_err("invalid patch");
        assert!(matches!(
            invalid_model,
            SettingsError::InvalidModelReference(_)
        ));
        assert!(!directory.join("new.json").exists());

        for data in [
            vec![b'x'; MAX_SETTINGS_BYTES + 1],
            vec![0xff],
            b"[]".to_vec(),
            br#"{"rememberThinkingLevelChanges":"yes"}"#.to_vec(),
        ] {
            fs::write(&path, data).expect("write malformed fixture");
            assert_eq!(read_settings(&path).kind, SettingsKind::Invalid);
        }
        fs::remove_dir_all(directory).expect("clean test directory");
    }

    #[test]
    fn settings_lock_prevents_in_process_lost_updates() {
        let directory = test_directory("concurrent-settings");
        let path = settings_path(&directory);
        let start = Arc::new(Barrier::new(3));
        let model_path = path.clone();
        let model_start = Arc::clone(&start);
        let model_writer = thread::spawn(move || {
            model_start.wait();
            update_settings(
                model_path,
                SettingsPatch::default().with_model("provider/model"),
            )
        });
        let thinking_path = path.clone();
        let thinking_start = Arc::clone(&start);
        let thinking_writer = thread::spawn(move || {
            thinking_start.wait();
            update_settings(
                thinking_path,
                SettingsPatch::default()
                    .with_thinking_level("high")
                    .with_remember_thinking_level_changes(false),
            )
        });
        start.wait();
        model_writer
            .join()
            .expect("model writer should not panic")
            .expect("model update");
        thinking_writer
            .join()
            .expect("thinking writer should not panic")
            .expect("thinking update");

        let settings = read_settings(&path);
        assert_eq!(settings.kind, SettingsKind::Loaded);
        assert_eq!(settings.settings.model, "provider/model");
        assert_eq!(settings.settings.thinking_level, "high");
        assert_eq!(
            settings.settings.remember_thinking_level_changes,
            Some(false)
        );
        fs::remove_dir_all(directory).expect("clean test directory");
    }
}
