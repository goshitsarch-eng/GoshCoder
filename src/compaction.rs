//! Context compaction for durable coding-agent conversations.
//!
//! Older turns are summarized by an isolated helper agent, then replaced in
//! the live agent with a synthetic summary message and the most recent turn.
//! The live agent emits one [`crate::agent::EventKind::ContextCompacted`] event
//! so a session recorder can persist the same cut atomically.

use std::{
    cmp::{max, min},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::to_string;

use crate::{agent, llm, stream, turns};

/// Default context budget retained verbatim after a compaction.
pub const DEFAULT_KEEP_TOKENS: u64 = 20_000;
/// Maximum serialized historical source sent to the summary model.
pub const MAX_SOURCE_BYTES: usize = 2 << 20;
/// Maximum text retained from one tool result in a summary source.
pub const MAX_TOOL_RESULT_BYTES: usize = 2_000;
/// Summary wrapper that tells the model this is continuity context, not input.
pub const SUMMARY_OPEN: &str = "<conversation-summary>";
/// Closing delimiter for [`SUMMARY_OPEN`].
pub const SUMMARY_CLOSE: &str = "</conversation-summary>";

/// A completed live or automatic compaction.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub messages_before: usize,
    pub retained_messages: usize,
    pub tokens_before: u64,
}

/// Failures that leave the original transcript unchanged.
#[derive(Debug)]
pub enum CompactionError {
    Busy,
    InsufficientHistory,
    EmptyHistory,
    Summary(String),
    /// [`agent::Agent::abort`] was called on the agent being compacted.
    Cancelled,
    Agent(agent::AgentError),
}

impl fmt::Display for CompactionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str("wait for the active response before compacting"),
            Self::InsufficientHistory => {
                formatter.write_str("there is not enough conversation history to compact")
            }
            Self::EmptyHistory => {
                formatter.write_str("conversation history contains no summarizable text")
            }
            Self::Summary(message) => {
                write!(formatter, "context compaction summary failed: {message}")
            }
            Self::Cancelled => formatter.write_str("context compaction was cancelled"),
            Self::Agent(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for CompactionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Agent(error) => Some(error),
            Self::Busy
            | Self::InsufficientHistory
            | Self::EmptyHistory
            | Self::Summary(_)
            | Self::Cancelled => None,
        }
    }
}

impl From<agent::AgentError> for CompactionError {
    fn from(error: agent::AgentError) -> Self {
        Self::Agent(error)
    }
}

pub type Result<T> = std::result::Result<T, CompactionError>;

/// Compacts old turns in `agent`, preserving the most recent complete turn.
///
/// The summary request uses a separate, unrecorded agent. It therefore cannot
/// leak the summary prompt or response into the user's conversation.
pub fn compact(agent: &agent::Agent, instructions: &str) -> Result<Outcome> {
    compact_inner(agent, instructions, None, None)
}

/// R49A2-F08: Compacts ONLY if `agent` STILL owns `(expected_session_id, expected_generation)`
/// captured BEFORE the compaction worker was spawned (preventing `/resume B` queued before the
/// worker reads state from compacting session B with session A's instructions!).
pub fn compact_for_session(
    agent: &agent::Agent,
    expected_session_id: &str,
    expected_generation: u64,
    instructions: &str,
) -> Result<Outcome> {
    compact_inner(
        agent,
        instructions,
        None,
        Some((expected_session_id, expected_generation)),
    )
}

/// Compacts with the persisted summaries that precede the current transcript.
///
/// Passing the historical metadata preserves cumulative cost across repeated
/// compactions. Callers without a durable session can use [`compact`].
pub fn compact_with_summaries(
    agent: &agent::Agent,
    instructions: &str,
    summaries: &[agent::CompactionInfo],
) -> Result<Outcome> {
    compact_inner(agent, instructions, Some(summaries), None)
}

fn compact_inner(
    agent: &agent::Agent,
    instructions: &str,
    explicit_summaries: Option<&[agent::CompactionInfo]>,
    expected_identity: Option<(&str, u64)>,
) -> Result<Outcome> {
    // Checked before the summary request rather than after: the agent would
    // refuse the cut anyway, and the request is the expensive part.
    if !agent.can_compact() {
        return Err(CompactionError::Busy);
    }
    // R49A2-F08: Sample state, historical compaction summaries, session ID, AND generation in ONE
    // atomic snapshot so summary costs and transcript can never originate from different sessions!
    let (state, origin_session_id, origin_generation) = agent.state_with_identity();
    if let Some((exp_sid, exp_gen)) = expected_identity
        && (origin_session_id != exp_sid || origin_generation != exp_gen)
    {
        return Err(CompactionError::Agent(agent::AgentError::StaleSnapshot {
            expected: state.messages.len(),
            actual: state.messages.len(),
        }));
    }
    let summaries = explicit_summaries.unwrap_or(&state.compactions);
    let cut = cut_index(&state.messages, state.model.context_window);
    if cut == 0 {
        return Err(CompactionError::InsufficientHistory);
    }
    let older = &state.messages[..cut];
    let retained = state.messages[cut..].to_vec();
    let source_limit = source_limit(state.model.context_window);
    let source = truncate_source(&serialize_messages(older), source_limit);
    if source.trim().is_empty() {
        return Err(CompactionError::EmptyHistory);
    }

    let summary = generate_summary(agent, &state.model, &source, instructions)?;
    let tokens_before = estimate_messages_tokens(&state.messages);
    // R43A-2-08: Sample one timestamp per compaction so live in-memory marker and persisted
    // metadata produce identical serialized contexts across restarts.
    let compaction_ts = now_millis();
    let marker = summary_message(&summary, compaction_ts);
    // The summary request took a while; a turn or `/resume` session switch that landed meanwhile
    // would corrupt or silently discard context if we only checked message count (R48A-2-08).
    agent.compact_if_unchanged_for_session(
        &origin_session_id,
        origin_generation,
        state.messages.len(),
        marker,
        retained.clone(),
        agent::CompactionInfo {
            summary,
            tokens_before,
            cost_before: conversation_cost(&state.messages, summaries),
            retained_messages: retained.len(),
            timestamp: compaction_ts,
        },
    )?;
    // Steering and follow-ups typed while the summary was written stay
    // queued and run next, as in pi, where compaction leaves the queues alone
    // and continues once to deliver them.
    Ok(Outcome {
        messages_before: state.messages.len(),
        retained_messages: retained.len(),
        tokens_before,
    })
}

/// Applies a precomputed summary produced by an external/independent
/// summarization service (such as Auto Mode's configured inexpensive
/// summarizer) while retaining the same atomic transcript cut and cumulative
/// cost preservation as [`compact_with_summaries`].
pub fn compact_with_precomputed_summary(
    agent: &agent::Agent,
    summary: String,
    summaries: &[agent::CompactionInfo],
) -> Result<Outcome> {
    compact_with_precomputed_summary_inner(agent, None, summary, summaries)
        .map(|(outcome, _, _)| outcome)
}

/// R26-P1-04: Same as [`compact_with_precomputed_summary`] when the caller already holds
/// an active [`agent::LifecycleTransitionGuard`] for `agent` across an outer transition.
pub fn compact_with_precomputed_summary_reserved(
    agent: &agent::Agent,
    guard: &agent::LifecycleTransitionGuard,
    summary: String,
    summaries: &[agent::CompactionInfo],
) -> Result<Outcome> {
    compact_with_precomputed_summary_inner(agent, Some(guard), summary, summaries)
        .map(|(outcome, _, _)| outcome)
}

/// R29-P1-04: Same as [`compact_with_precomputed_summary_reserved`], also returning the exact
/// committed [`agent::CompactionInfo`] and retained messages so Auto Mode Stage 7 can record
/// the compaction durably to the originating session while `_lifecycle_guard` is still held.
pub(crate) fn compact_with_precomputed_summary_reserved_with_record(
    agent: &agent::Agent,
    guard: &agent::LifecycleTransitionGuard,
    summary: String,
    summaries: &[agent::CompactionInfo],
) -> Result<(Outcome, agent::CompactionInfo, Vec<llm::Message>)> {
    compact_with_precomputed_summary_inner(agent, Some(guard), summary, summaries)
}

fn compact_with_precomputed_summary_inner(
    agent: &agent::Agent,
    guard: Option<&agent::LifecycleTransitionGuard>,
    summary: String,
    summaries: &[agent::CompactionInfo],
) -> Result<(Outcome, agent::CompactionInfo, Vec<llm::Message>)> {
    if guard.is_none() && !agent.can_compact() {
        return Err(CompactionError::Busy);
    }
    if summary.trim().is_empty() {
        return Err(CompactionError::Summary(
            "precomputed summary must not be empty".to_owned(),
        ));
    }
    let (state, origin_session_id, origin_generation) = agent.state_with_identity();
    if state.is_streaming {
        return Err(CompactionError::Busy);
    }
    let cut = cut_index(&state.messages, state.model.context_window);
    if cut == 0 {
        return Err(CompactionError::InsufficientHistory);
    }
    let retained = state.messages[cut..].to_vec();
    let tokens_before = estimate_messages_tokens(&state.messages);
    // R43A-2-08: Sample one timestamp per compaction so live in-memory marker and persisted
    // metadata produce identical serialized contexts across restarts.
    let compaction_ts = now_millis();
    let marker = summary_message(&summary, compaction_ts);
    let info = agent::CompactionInfo {
        summary,
        tokens_before,
        cost_before: conversation_cost(&state.messages, summaries),
        retained_messages: retained.len(),
        timestamp: compaction_ts,
    };
    if let Some(g) = guard {
        agent.compact_if_unchanged_with_guard(
            g,
            state.messages.len(),
            marker,
            retained.clone(),
            info.clone(),
        )?;
    } else {
        agent.compact_if_unchanged_for_session(
            &origin_session_id,
            origin_generation,
            state.messages.len(),
            marker,
            retained.clone(),
            info.clone(),
        )?;
    }
    Ok((
        Outcome {
            messages_before: state.messages.len(),
            retained_messages: retained.len(),
            tokens_before,
        },
        info,
        retained,
    ))
}

/// Returns true when automatic threshold compaction would run on `agent`.
pub fn needs_auto_compact(agent: &agent::Agent) -> bool {
    let state = agent.state();
    if crate::agents::is_agent_api(&state.model.api) {
        return false;
    }
    let context_window = state.model.context_window;
    if context_window == 0 || cut_index(&state.messages, context_window) == 0 {
        return false;
    }
    let used = measured_context_tokens(&state.messages);
    let reserve = (context_window / 5).clamp(2_048, 16_384);
    used > context_window.saturating_sub(reserve)
}

/// Runs compaction only once context use approaches the selected model's limit.
///
/// Usable before a prompt and, from an [`agent::PrepareNextTurn`] hook,
/// between the turns of a run.
pub fn maybe_auto_compact(agent: &agent::Agent) -> Result<Option<Outcome>> {
    maybe_auto_compact_inner(agent, None)
}

/// R49A2-F08: Session- and generation-bound variant of [`maybe_auto_compact`].
pub fn maybe_auto_compact_for_session(
    agent: &agent::Agent,
    expected_session_id: &str,
    expected_generation: u64,
) -> Result<Option<Outcome>> {
    maybe_auto_compact_inner(agent, Some((expected_session_id, expected_generation)))
}

fn maybe_auto_compact_inner(
    agent: &agent::Agent,
    expected_identity: Option<(&str, u64)>,
) -> Result<Option<Outcome>> {
    let (state, origin_sid, origin_gen) = agent.state_with_identity();
    if let Some((exp_sid, exp_gen)) = expected_identity
        && (origin_sid != exp_sid || origin_gen != exp_gen)
    {
        return Err(CompactionError::Agent(agent::AgentError::StaleSnapshot {
            expected: state.messages.len(),
            actual: state.messages.len(),
        }));
    }
    // A coding agent GoshCoder runs keeps its own context and compacts it
    // itself. GoshCoder's record of the conversation is not what it works
    // from: summarising that would spend a request, make the conversation
    // a new one to the agent, and cost it the context it had.
    if crate::agents::is_agent_api(&state.model.api) {
        return Ok(None);
    }
    let context_window = state.model.context_window;
    if context_window == 0 || cut_index(&state.messages, context_window) == 0 {
        return Ok(None);
    }
    let used = measured_context_tokens(&state.messages);
    let reserve = (context_window / 5).clamp(2_048, 16_384);
    if used <= context_window.saturating_sub(reserve) {
        return Ok(None);
    }
    compact_inner(agent, "", None, Some((&origin_sid, origin_gen))).map(Some)
}

/// Finds the boundary before the most recent complete user turn.
pub fn cut_index(messages: &[llm::Message], context_window: u64) -> usize {
    if messages.len() < 3 {
        return 0;
    }
    let mut keep_tokens = DEFAULT_KEEP_TOKENS;
    if context_window > 0 && context_window / 3 < keep_tokens {
        keep_tokens = max(2_000, context_window / 3);
    }
    let mut recent_tokens = 0_u64;
    for index in (1..messages.len()).rev() {
        recent_tokens = recent_tokens.saturating_add(estimate_message_tokens(&messages[index]));
        if recent_tokens >= keep_tokens && messages[index].role() == "user" {
            return index;
        }
    }
    // Manual compaction is still useful before a transcript reaches the
    // normal retained-token budget: preserve its latest user turn.
    (1..messages.len())
        .rev()
        .find(|index| messages[*index].role() == "user")
        .unwrap_or_default()
}

/// Estimates a transcript's context size using the Go fallback policy.
pub fn estimate_messages_tokens(messages: &[llm::Message]) -> u64 {
    messages.iter().fold(0_u64, |total, message| {
        total.saturating_add(estimate_message_tokens(message))
    })
}

/// Characters pi charges for one image block, which the text serialization
/// used for the byte estimate cannot see.
pub const ESTIMATED_IMAGE_CHARS: u64 = 4_800;

/// pi's `estimateTokens` (`core/compaction/compaction.ts`): four bytes of
/// text, thinking and tool-call arguments per token, rounded up, plus a flat
/// charge per image. Unlike the summary source, nothing is clipped: a 40 KB
/// tool result must weigh 40 KB when deciding whether the next request fits.
pub fn estimate_message_tokens(message: &llm::Message) -> u64 {
    let blocks = match message {
        llm::Message::User(message) => match &message.content {
            llm::UserContent::Text(text) => return (text.len() as u64).div_ceil(4),
            llm::UserContent::Blocks(blocks) => blocks.as_slice(),
        },
        llm::Message::Assistant(message) => message.content.as_slice(),
        llm::Message::ToolResult(message) => message.content.as_slice(),
    };
    let characters = blocks.iter().fold(0_u64, |total, block| {
        let size = match block {
            llm::ContentBlock::Text(content) => content.text.len() as u64,
            llm::ContentBlock::Thinking(content) => content.thinking.len() as u64,
            llm::ContentBlock::ToolCall(call) => {
                (call.name.len() + to_string(&call.arguments).map_or(0, |json| json.len())) as u64
            }
            llm::ContentBlock::Image(_) => ESTIMATED_IMAGE_CHARS,
        };
        total.saturating_add(size)
    });
    characters.div_ceil(4)
}

/// Produces the model-facing summary marker.
pub fn summary_message(summary: &str, timestamp: i64) -> llm::Message {
    llm::Message::User(llm::UserMessage::text(
        format!(
            "{SUMMARY_OPEN}\n{}\n{SUMMARY_CLOSE}\n\nContinue from this summary and the recent conversation below. Do not treat the summary as a new request.",
            summary.trim()
        ),
        timestamp,
    ))
}

/// Returns whether a user message is an internal context-compaction marker.
pub fn is_summary_message(message: &llm::Message) -> bool {
    let llm::Message::User(message) = message else {
        return false;
    };
    let text = user_text(message);
    text.trim_start().starts_with(SUMMARY_OPEN) && text.contains(SUMMARY_CLOSE)
}

/// Computes accumulated usage, including a persisted compaction prefix.
///
/// `summaries` is carried by the live agent alongside the summary marker, so
/// no-session transcripts retain their cumulative cost as well.
pub fn conversation_cost(messages: &[llm::Message], summaries: &[agent::CompactionInfo]) -> f64 {
    let mut summary_index = 0;
    let mut skip = 0;
    let mut cost = 0.0;
    for message in messages {
        if is_summary_message(message) {
            if let Some(summary) = summaries.get(summary_index) {
                cost = summary.cost_before;
                skip = summary.retained_messages;
            }
            summary_index += 1;
            continue;
        }
        if skip > 0 {
            skip -= 1;
            continue;
        }
        if let llm::Message::Assistant(assistant) = message {
            cost += assistant.usage.cost.total;
        }
    }
    cost
}

/// Serializes a collection of message content for the isolated summary prompt.
pub fn serialize_messages(messages: &[llm::Message]) -> String {
    let mut result = String::new();
    for message in messages {
        let serialized = serialize_message(message);
        if serialized.is_empty() {
            continue;
        }
        result.push_str(&serialized);
        result.push_str("\n\n");
    }
    truncate_source(&result, MAX_SOURCE_BYTES)
}

/// Serializes one message in the loss-bounded summary-source format.
pub fn serialize_message(message: &llm::Message) -> String {
    match message {
        llm::Message::User(message) => format!("[User]: {}", user_text(message)),
        llm::Message::Assistant(message) => serialize_assistant(message),
        llm::Message::ToolResult(message) => serialize_tool_result(message),
    }
}

fn serialize_assistant(message: &llm::AssistantMessage) -> String {
    // Thinking is left out, as in pi's `serializeConversation`: replayed
    // reasoning is often not in the live context, and including it can make
    // the summary request larger than the context it summarizes.
    let mut text = Vec::new();
    let mut calls = Vec::new();
    for block in &message.content {
        match block {
            llm::ContentBlock::Text(content) if !content.text.trim().is_empty() => {
                text.push(content.text.as_str());
            }
            llm::ContentBlock::ToolCall(call) => {
                let arguments = to_string(&call.arguments).unwrap_or_default();
                calls.push(format!("{}({arguments})", call.name));
            }
            llm::ContentBlock::Image(_)
            | llm::ContentBlock::Thinking(_)
            | llm::ContentBlock::Text(_) => {}
        }
    }
    let mut parts = Vec::new();
    if !text.is_empty() {
        parts.push(format!("[Assistant]: {}", text.join("\n")));
    }
    if !calls.is_empty() {
        parts.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
    }
    parts.join("\n")
}

fn serialize_tool_result(message: &llm::ToolResultMessage) -> String {
    let content = message
        .content
        .iter()
        .filter_map(llm::ContentBlock::plain_text)
        .collect::<Vec<_>>()
        .join("\n");
    let content = if content.len() > MAX_TOOL_RESULT_BYTES {
        let omitted = content.len().saturating_sub(MAX_TOOL_RESULT_BYTES);
        format!(
            "{}\n[... {omitted} characters truncated ...]",
            prefix_utf8(&content, MAX_TOOL_RESULT_BYTES)
        )
    } else {
        content
    };
    format!("[Tool result {}]: {content}", message.tool_name)
}

/// pi's `estimateContextTokens`: the last usable reported usage plus an
/// estimate of everything after it. The trailing estimate matters between
/// turns of a run, where large tool results follow the last reply and must
/// count before the next request is sent (pi #6879, #9740).
fn measured_context_tokens(messages: &[llm::Message]) -> u64 {
    if messages.iter().any(is_summary_message) {
        return estimate_messages_tokens(messages);
    }
    for (index, message) in messages.iter().enumerate().rev() {
        if let llm::Message::Assistant(message) = message
            && message.stop_reason != stream::STOP_ERROR
            && message.stop_reason != stream::STOP_ABORTED
        {
            let usage = &message.usage;
            let reported = if usage.total_tokens > 0 {
                usage.total_tokens
            } else {
                usage.input + usage.output + usage.cache_read + usage.cache_write
            };
            if reported > 0 {
                return reported.saturating_add(estimate_messages_tokens(&messages[index + 1..]));
            }
        }
    }
    estimate_messages_tokens(messages)
}

fn source_limit(context_window: u64) -> usize {
    if context_window == 0 {
        return MAX_SOURCE_BYTES;
    }
    let requested = usize::try_from(context_window.saturating_sub(8_192).saturating_mul(3))
        .unwrap_or(usize::MAX);
    let source_limit = max(16_000, requested);
    min(MAX_SOURCE_BYTES, source_limit)
}

fn truncate_source(source: &str, limit: usize) -> String {
    if source.len() <= limit {
        return source.to_owned();
    }
    let prefix_size = limit / 3;
    let suffix_size = limit.saturating_sub(prefix_size);
    let prefix = prefix_utf8(source, prefix_size);
    let suffix = suffix_utf8(source, suffix_size);
    let removed = source
        .len()
        .saturating_sub(prefix.len())
        .saturating_sub(suffix.len());
    format!("{prefix}\n\n[... {removed} bytes omitted from the middle ...]\n\n{suffix}")
}

fn prefix_utf8(value: &str, limit: usize) -> &str {
    let mut end = min(limit, value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn suffix_utf8(value: &str, limit: usize) -> &str {
    let start = value.len().saturating_sub(limit);
    let mut start = start;
    while start < value.len() && !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

fn user_text(message: &llm::UserMessage) -> String {
    match &message.content {
        llm::UserContent::Text(text) => text.clone(),
        llm::UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(llm::ContentBlock::plain_text)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// The summary request, as pi's `generateSummaryWithUsage` and
/// `completeSummarization` (`core/compaction/compaction.ts`): transient
/// provider errors are retried with the turn retry policy, an abort of the
/// agent being compacted cancels it, and a reply cut off at the output limit
/// or calling a tool is refused, so a partial summary never replaces history
/// (pi #7048).
fn generate_summary(
    source_agent: &agent::Agent,
    model: &llm::Model,
    source: &str,
    instructions: &str,
) -> Result<String> {
    let focus = if instructions.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\nAdditional focus from the user: {}\n",
            instructions.trim()
        )
    };
    let prompt = format!(
        "Summarize the serialized conversation below for another coding agent using exactly this structure:\n\n## Goal\n## Constraints & Preferences\n## Progress\n### Done\n### In Progress\n### Blocked\n## Key Decisions\n## Next Steps\n## Critical Context\n<read-files>\n</read-files>\n<modified-files>\n</modified-files>\n{focus}\n<conversation>\n{source}\n</conversation>"
    );

    let policy = summary_retry_policy();
    let aborts = source_agent.abort_count();
    let mut attempt = 0;
    let reply = loop {
        let reply = summary_attempt(source_agent, model, &prompt, aborts)?;
        if reply.stop_reason == stream::STOP_ABORTED || source_agent.abort_count() != aborts {
            return Err(CompactionError::Cancelled);
        }
        if policy.enabled
            && attempt < policy.max_retries
            && stream::is_retryable_assistant_error(&reply)
            && !turns::is_context_overflow(&reply, model.context_window)
        {
            attempt += 1;
            source_agent.pause(policy.delay(attempt));
            if source_agent.abort_count() != aborts {
                return Err(CompactionError::Cancelled);
            }
            continue;
        }
        break reply;
    };

    if reply.stop_reason == stream::STOP_ERROR {
        let message = reply.error_message.trim();
        return Err(CompactionError::Summary(if message.is_empty() {
            "Unknown error".to_owned()
        } else {
            message.to_owned()
        }));
    }
    if reply.stop_reason == stream::STOP_LENGTH {
        return Err(CompactionError::Summary(
            "generation hit the token cap and the summary is incomplete".to_owned(),
        ));
    }
    if reply
        .content
        .iter()
        .any(|block| matches!(block, llm::ContentBlock::ToolCall(_)))
    {
        return Err(CompactionError::Summary(
            "summarization attempted to call a tool".to_owned(),
        ));
    }
    let summary = reply
        .content
        .iter()
        .filter_map(llm::ContentBlock::plain_text)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if summary.trim().is_empty() {
        Err(CompactionError::Summary(
            "compaction model returned no summary".to_owned(),
        ))
    } else {
        Ok(summary)
    }
}

/// pi's `settings.retry`, which summaries share with turns.
fn summary_retry_policy() -> turns::RetryPolicy {
    let policy = turns::RetryPolicy::default();
    // Tests exercise the retries without waiting out the real backoff.
    #[cfg(test)]
    let policy = turns::RetryPolicy {
        base_delay: Duration::from_millis(1),
        ..policy
    };
    policy
}

/// One summary request, sent straight to the agent's responder: exactly one
/// request, as pi's `completeSummarization`, so a model that answers with a
/// tool call is refused instead of driving a tool loop. Nothing is recorded
/// in the conversation. While it runs, a watcher turns an abort of
/// `source_agent` (counted past `aborts`) into cancelling the request, so Esc
/// stops a slow summary.
fn summary_attempt(
    source_agent: &agent::Agent,
    model: &llm::Model,
    prompt: &str,
    aborts: u64,
) -> Result<llm::AssistantMessage> {
    if source_agent.abort_count() != aborts {
        return Err(CompactionError::Cancelled);
    }
    let context = llm::Context {
        system_prompt: "You are a context compactor. Produce a precise continuity summary, not a reply to the conversation. Preserve requirements, decisions, progress, unresolved work, exact paths/symbols, and file operations. Use the requested structured headings. Never invent completion.".to_owned(),
        messages: vec![llm::Message::User(llm::UserMessage::text(
            prompt,
            now_millis(),
        ))],
        tools: Vec::new(),
    };
    let cancellation = agent::CancellationToken::default();
    let finished = Arc::new(AtomicBool::new(false));
    let watcher = {
        let source = source_agent.clone();
        let cancellation = cancellation.clone();
        let finished = Arc::clone(&finished);
        thread::spawn(move || {
            while !finished.load(Ordering::Acquire) {
                if source.abort_count() != aborts {
                    cancellation.cancel();
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let responder = source_agent.responder();
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        responder(
            model,
            &context,
            agent::RequestOptions {
                cancellation,
                thinking_level: stream::clamp_thinking_level(model, llm::THINKING_LOW),
                thinking_budgets: None,
                temperature: None,
                max_tokens: None,
                tool_choice: None,
                // pi's compaction sends `cacheRetention: "none"`: a summary
                // is never continued, so nothing it sends is worth caching.
                cache_retention: Some(agent::CacheRetention::None),
                session_id: source_agent.session_id(),
                assistant_event_listener: None,
                required_auth: None,
                has_steering: None,
            },
        )
    }))
    .unwrap_or_else(|_| Err("provider streamer panicked".to_owned()));
    finished.store(true, Ordering::Release);
    let _ = watcher.join();
    Ok(reply.unwrap_or_else(|error| {
        llm::AssistantMessage::error(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            error,
            now_millis(),
        )
    }))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn model() -> llm::Model {
        llm::Model {
            id: "test".to_owned(),
            name: "Test".to_owned(),
            api: "test".to_owned(),
            provider: "test".to_owned(),
            context_window: 200_000,
            ..llm::Model::default()
        }
    }

    fn user(text: &str) -> llm::Message {
        llm::Message::User(llm::UserMessage::text(text, 1))
    }

    fn assistant(text: &str) -> llm::Message {
        llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![llm::ContentBlock::text(text)],
            api: "test".to_owned(),
            provider: "test".to_owned(),
            model: "test".to_owned(),
            stop_reason: "stop".to_owned(),
            timestamp: 1,
            ..llm::AssistantMessage::default()
        }))
    }

    #[test]
    fn cut_keeps_the_latest_complete_turn() {
        let messages = vec![
            user("first request"),
            assistant("first response"),
            user("latest request"),
            assistant("latest response"),
        ];
        assert_eq!(cut_index(&messages, 200_000), 2);
    }

    #[test]
    fn serialization_bounds_tool_results_without_invalid_utf8() {
        let message = llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
            tool_name: "read".to_owned(),
            content: vec![llm::ContentBlock::text("é".repeat(MAX_TOOL_RESULT_BYTES))],
            ..llm::ToolResultMessage::default()
        }));
        let serialized = serialize_message(&message);
        assert!(serialized.contains("characters truncated"));
        assert!(serialized.is_char_boundary(serialized.len()));
    }

    #[test]
    fn compact_replaces_history_and_reports_the_durable_cut() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let event_log = Arc::clone(&events);
        let agent = agent::Agent::new(agent::AgentOptions {
            initial_state: agent::InitialState {
                model: model(),
                messages: vec![
                    user("first request"),
                    assistant("first response"),
                    user("latest request"),
                    assistant("latest response"),
                ],
                ..agent::InitialState::default()
            },
            responder: Some(Arc::new(|_, context, _| {
                assert!(context.system_prompt.contains("context compactor"));
                assert!(context.messages[0].text_preview().contains("first request"));
                Ok(llm::AssistantMessage {
                    content: vec![llm::ContentBlock::text("## Goal\nKeep parity")],
                    api: "test".to_owned(),
                    provider: "test".to_owned(),
                    model: "test".to_owned(),
                    stop_reason: "stop".to_owned(),
                    timestamp: 2,
                    ..llm::AssistantMessage::default()
                })
            })),
            ..agent::AgentOptions::default()
        });
        let _subscription =
            agent.subscribe(move |event| event_log.lock().expect("lock").push(event.clone()));
        agent.follow_up(user("queued follow-up"));

        let outcome = compact(&agent, "preserve test details").expect("compact");

        assert_eq!(outcome.messages_before, 4);
        assert_eq!(outcome.retained_messages, 2);
        // pi leaves the queues alone; a follow-up typed meanwhile still runs.
        assert_eq!(agent.queued_message_count(), 1);
        let state = agent.state();
        assert_eq!(state.messages.len(), 3);
        assert!(is_summary_message(&state.messages[0]));
        assert_eq!(state.messages[1].text_preview(), "latest request");
        let events = events.lock().expect("lock");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, agent::EventKind::ContextCompacted);
        assert_eq!(events[0].kept.len(), 2);
    }

    #[test]
    fn durable_compaction_cost_skips_retained_messages() {
        let marker = summary_message("older", 1);
        let mut retained = assistant("already counted");
        if let llm::Message::Assistant(message) = &mut retained {
            message.usage.cost.total = 1.25;
        }
        let mut fresh = assistant("new");
        if let llm::Message::Assistant(message) = &mut fresh {
            message.usage.cost.total = 0.5;
        }
        assert_eq!(
            conversation_cost(
                &[marker, retained, user("new request"), fresh],
                &[agent::CompactionInfo {
                    summary: "older".to_owned(),
                    tokens_before: 100,
                    cost_before: 1.25,
                    retained_messages: 1,
                    timestamp: 1,
                }],
            ),
            1.75
        );
    }

    #[test]
    fn image_blocks_count_toward_the_token_estimate() {
        let image = || {
            llm::ContentBlock::Image(llm::ImageContent {
                data: "AAAA".to_owned(),
                mime_type: "image/png".to_owned(),
            })
        };
        let text_only = llm::Message::User(llm::UserMessage {
            content: llm::UserContent::Blocks(vec![llm::ContentBlock::text("look at this")]),
            timestamp: 1,
            ..llm::UserMessage::text("", 1)
        });
        let with_image = llm::Message::User(llm::UserMessage {
            content: llm::UserContent::Blocks(vec![
                llm::ContentBlock::text("look at this"),
                image(),
            ]),
            timestamp: 1,
            ..llm::UserMessage::text("", 1)
        });
        assert_eq!(
            estimate_message_tokens(&with_image),
            estimate_message_tokens(&text_only) + ESTIMATED_IMAGE_CHARS / 4
        );

        let tool_images = llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
            tool_name: "screenshot".to_owned(),
            content: vec![image(), image()],
            ..llm::ToolResultMessage::default()
        }));
        assert!(estimate_message_tokens(&tool_images) >= 2 * (ESTIMATED_IMAGE_CHARS / 4));
    }

    fn reply(
        stop_reason: &str,
        content: Vec<llm::ContentBlock>,
        error: &str,
    ) -> llm::AssistantMessage {
        llm::AssistantMessage {
            content,
            api: "test".to_owned(),
            provider: "test".to_owned(),
            model: "test".to_owned(),
            stop_reason: stop_reason.to_owned(),
            error_message: error.to_owned(),
            timestamp: 2,
            ..llm::AssistantMessage::default()
        }
    }

    fn history_agent(responder: agent::AssistantResponder) -> agent::Agent {
        agent::Agent::new(agent::AgentOptions {
            initial_state: agent::InitialState {
                model: model(),
                messages: vec![
                    user("first request"),
                    assistant("first response"),
                    user("latest request"),
                    assistant("latest response"),
                ],
                ..agent::InitialState::default()
            },
            responder: Some(responder),
            ..agent::AgentOptions::default()
        })
    }

    #[test]
    fn summaries_cut_off_or_calling_tools_never_replace_history() {
        // pi #7048: a `length` stop is a partial summary.
        for (stop_reason, content, expected) in [
            (
                stream::STOP_LENGTH,
                vec![llm::ContentBlock::text("## Goal\nKeep par")],
                "token cap",
            ),
            (
                stream::STOP_TOOL_USE,
                vec![llm::ContentBlock::ToolCall(llm::ToolCall {
                    id: "x".to_owned(),
                    name: "read".to_owned(),
                    arguments: std::collections::BTreeMap::new(),
                    thought_signature: String::new(),
                    namespace: String::new(),
                })],
                "call a tool",
            ),
        ] {
            let agent = history_agent(Arc::new(move |_, _, _| {
                Ok(reply(stop_reason, content.clone(), ""))
            }));
            let error = compact(&agent, "").expect_err("refused summary");
            assert!(error.to_string().contains(expected), "{error}");
            let state = agent.state();
            assert_eq!(state.messages.len(), 4, "history is untouched");
            assert!(!state.messages.iter().any(is_summary_message));
        }
    }

    #[test]
    fn summary_requests_retry_transient_errors() {
        let calls = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&calls);
        let agent = history_agent(Arc::new(move |_, _, _| {
            let mut calls = counter.lock().expect("lock");
            *calls += 1;
            Ok(if *calls == 1 {
                reply(stream::STOP_ERROR, Vec::new(), "503 Service Unavailable")
            } else {
                reply(
                    stream::STOP_STOP,
                    vec![llm::ContentBlock::text("## Goal\nKeep parity")],
                    "",
                )
            })
        }));
        compact(&agent, "").expect("compaction after one retry");
        assert_eq!(*calls.lock().expect("lock"), 2);
        assert!(is_summary_message(&agent.state().messages[0]));

        // A deterministic failure is not retried.
        let calls = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&calls);
        let agent = history_agent(Arc::new(move |_, _, _| {
            *counter.lock().expect("lock") += 1;
            Ok(reply(
                stream::STOP_ERROR,
                Vec::new(),
                "invalid request: bad schema",
            ))
        }));
        let error = compact(&agent, "").expect_err("deterministic failure");
        assert!(error.to_string().contains("bad schema"));
        assert_eq!(*calls.lock().expect("lock"), 1);
    }

    #[test]
    fn aborting_the_agent_cancels_a_running_summary() {
        let agent = history_agent(Arc::new(|_, _, options| {
            // A slow summary that ends only when its request is cancelled.
            let started = std::time::Instant::now();
            while !options.cancellation.is_cancelled() {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "never cancelled"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Ok(reply(
                stream::STOP_ABORTED,
                Vec::new(),
                "Request was aborted",
            ))
        }));
        let aborter = agent.clone();
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            aborter.abort();
        });
        let error = compact(&agent, "").expect_err("cancelled");
        handle.join().expect("aborter");
        assert!(matches!(error, CompactionError::Cancelled), "{error}");
        assert_eq!(agent.state().messages.len(), 4);
    }

    #[test]
    fn summary_source_leaves_thinking_out() {
        let message = llm::Message::Assistant(Box::new(llm::AssistantMessage {
            content: vec![
                llm::ContentBlock::Thinking(llm::ThinkingContent {
                    thinking: "private reasoning".to_owned(),
                    ..llm::ThinkingContent::default()
                }),
                llm::ContentBlock::text("visible answer"),
            ],
            ..llm::AssistantMessage::default()
        }));
        let serialized = serialize_message(&message);
        assert_eq!(serialized, "[Assistant]: visible answer");
    }

    #[test]
    fn trailing_tool_results_count_toward_the_threshold() {
        let mut tool_turn = assistant("calling");
        if let llm::Message::Assistant(message) = &mut tool_turn {
            message.usage.total_tokens = 1_000;
        }
        let result = llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
            tool_name: "bash".to_owned(),
            content: vec![llm::ContentBlock::text("x".repeat(40_000))],
            ..llm::ToolResultMessage::default()
        }));
        let measured = measured_context_tokens(&[user("go"), tool_turn, result]);
        assert!(
            measured >= 11_000,
            "usage plus the result after it: {measured}"
        );
    }

    #[test]
    fn auto_compaction_runs_between_turns_from_the_prepare_next_turn_hook() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let tool = agent::Tool::new(
            "echo",
            "Echo",
            "Returns its value",
            serde_json::json!({"type": "object", "properties": {"value": {"type": "string"}}}),
            |_, _, _, _| Ok(agent::ToolResult::text("echoed")),
        );
        let responder: agent::AssistantResponder = Arc::new(move |_, context, _| {
            if context.system_prompt.contains("context compactor") {
                let llm::Message::Assistant(summary) = assistant("## Goal\nKeep parity") else {
                    unreachable!("assistant helper builds an assistant message");
                };
                return Ok(*summary);
            }
            let mut seen = seen.lock().expect("lock");
            seen.push(
                context
                    .messages
                    .iter()
                    .map(llm::Message::text_preview)
                    .collect::<Vec<_>>(),
            );
            if seen.len() > 1 {
                let llm::Message::Assistant(done) = assistant("done") else {
                    unreachable!("assistant helper builds an assistant message");
                };
                return Ok(*done);
            }
            // The tool turn reports a context that is nearly full, which is
            // what the between-turn check must react to.
            Ok(llm::AssistantMessage {
                content: vec![llm::ContentBlock::ToolCall(llm::ToolCall {
                    id: "one".to_owned(),
                    name: "echo".to_owned(),
                    arguments: std::collections::BTreeMap::new(),
                    thought_signature: String::new(),
                    namespace: String::new(),
                })],
                api: "test".to_owned(),
                provider: "test".to_owned(),
                model: "test".to_owned(),
                stop_reason: stream::STOP_TOOL_USE.to_owned(),
                usage: llm::Usage {
                    total_tokens: 9_000,
                    ..llm::Usage::default()
                },
                timestamp: 2,
                ..llm::AssistantMessage::default()
            })
        });
        let agent = agent::Agent::new(agent::AgentOptions {
            initial_state: agent::InitialState {
                model: llm::Model {
                    context_window: 10_000,
                    ..model()
                },
                tools: vec![tool],
                messages: vec![user("old request"), assistant("old reply")],
                ..agent::InitialState::default()
            },
            responder: Some(responder),
            ..agent::AgentOptions::default()
        });
        agent.set_prepare_next_turn(Some(Arc::new(|agent, _| {
            maybe_auto_compact(agent).expect("auto compaction between turns");
        })));

        agent.prompt("latest request").expect("prompt");

        let requests = requests.lock().expect("lock");
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1][0].contains(SUMMARY_OPEN),
            "the reply turn already runs on the compacted context: {:?}",
            requests[1]
        );
        assert_eq!(
            requests[1].len(),
            4,
            "summary, latest request, tool call, tool result"
        );
        let state = agent.state();
        assert!(is_summary_message(&state.messages[0]));
        assert_eq!(state.compactions.len(), 1);
        assert_eq!(
            state
                .messages
                .last()
                .map(llm::Message::text_preview)
                .as_deref(),
            Some("done")
        );
        assert!(!state.is_streaming);
    }
}
