//! Post-run turn policy: what happens between an agent run ending and the
//! next prompt.
//!
//! Ported from pi's `packages/coding-agent/src/core/agent-session.ts`
//! (`_runAgentPrompt`, `_handlePostAgentRun`, `_prepareRetry`,
//! `_checkCompaction`) and `packages/ai/src/utils/overflow.ts`. A transient
//! provider failure is retried with exponential backoff; a context overflow
//! is answered with one compact-and-retry attempt; a threshold crossing
//! compacts without retrying; and queued steering or follow-up messages keep
//! the run going. The agent loop itself knows nothing of this, exactly as
//! pi's `Agent` does not: the policy lives one layer up.

use std::{sync::Arc, time::Duration};

use crate::{agent, compaction, llm, session::SessionNoticeSender, stream};

/// pi's `settings.retry` defaults: three attempts, 2 s doubling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay: Duration::from_secs(2),
        }
    }
}

impl RetryPolicy {
    /// Backoff before `attempt` (1-based): 2 s, 4 s, 8 s with the defaults.
    pub(crate) fn delay(&self, attempt: u32) -> Duration {
        let doubling = 1_u32 << attempt.saturating_sub(1).min(16);
        // pi's `retryDelayMs` caps each backoff at `maxAgentDelayMs` (60 s).
        self.base_delay
            .saturating_mul(doubling)
            .min(stream::MAX_AGENT_RETRY_DELAY)
    }
}

/// What the policy did after the prompt, for callers that report it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TurnReport {
    /// Transient errors retried on the way to the final message.
    pub retries: u32,
    /// Whether a compact-and-retry recovered from a context overflow.
    pub overflow_recovery: bool,
    /// Automatic compactions performed after the run.
    pub compactions: u32,
}

/// Runs one user prompt to completion under the policy.
///
/// The pre-prompt threshold compaction the callers already relied on stays in
/// place; the post-run handling is what pi adds on top of the raw agent.
pub fn run_prompt(
    agent: &agent::Agent,
    prompt: impl Into<String>,
    policy: &RetryPolicy,
    notices: Option<&SessionNoticeSender>,
) -> Result<TurnReport, String> {
    run_prompt_with_sleep(agent, prompt, policy, notices, |delay| agent.pause(delay))
}

/// [`run_prompt`] for a message that is more than its words: one with
/// pictures.
pub fn run_message(
    agent: &agent::Agent,
    message: llm::Message,
    policy: &RetryPolicy,
    notices: Option<&SessionNoticeSender>,
) -> Result<TurnReport, String> {
    install_turn_compaction(agent, notices);
    auto_compact(agent, notices);
    agent
        .prompt_messages(vec![message])
        .map_err(|error| error.to_string())?;
    finish_run(agent, policy, notices, |delay| agent.pause(delay))
}

fn run_prompt_with_sleep(
    agent: &agent::Agent,
    prompt: impl Into<String>,
    policy: &RetryPolicy,
    notices: Option<&SessionNoticeSender>,
    sleep: impl Fn(Duration),
) -> Result<TurnReport, String> {
    install_turn_compaction(agent, notices);
    // A failed automatic compaction is a notice, not a reason to drop the
    // prompt: pi reports "Auto-compaction failed" and sends the prompt
    // anyway (`agent-session.ts` `_runAutoCompaction`), so a transient
    // summary failure near the limit does not block every prompt.
    auto_compact(agent, notices);
    agent.prompt(prompt).map_err(|error| error.to_string())?;
    finish_run(agent, policy, notices, sleep)
}

/// Threshold compaction that reports instead of failing: a cancelled one
/// (Esc) quietly, any other failure as a notice.
fn auto_compact(agent: &agent::Agent, notices: Option<&SessionNoticeSender>) -> bool {
    match compaction::maybe_auto_compact(agent) {
        Ok(outcome) => outcome.is_some(),
        Err(compaction::CompactionError::Cancelled) => {
            notify(notices, "compaction", "automatic compaction cancelled");
            false
        }
        Err(error) => {
            notify(
                notices,
                "compaction",
                format!("Auto-compaction failed: {error}"),
            );
            false
        }
    }
}

/// Compacts between a tool batch and the next request of the same run, as
/// pi does since #6879/#8782: large tool results that cross the threshold
/// are summarised before they are sent, instead of overflowing the request.
fn install_turn_compaction(agent: &agent::Agent, notices: Option<&SessionNoticeSender>) {
    let notices = notices.cloned();
    agent.set_prepare_next_turn(Some(Arc::new(move |agent, _turn| {
        auto_compact(agent, notices.as_ref());
    })));
}

/// The post-run loop shared by every prompt path.
fn finish_run(
    agent: &agent::Agent,
    policy: &RetryPolicy,
    notices: Option<&SessionNoticeSender>,
    sleep: impl Fn(Duration),
) -> Result<TurnReport, String> {
    let mut report = TurnReport::default();
    let mut attempt = 0_u32;
    let mut overflow_attempted = false;
    loop {
        let state = agent.state();
        let Some(last) = last_assistant(&state.messages) else {
            break;
        };
        if last.stop_reason != stream::STOP_ERROR {
            // pi resets the retry counter on any successful response.
            attempt = 0;
        }
        // An overflow error from a model with a smaller window must not
        // trigger compaction for the larger one the user just switched to.
        // Nor is any of this for a coding agent GoshCoder runs: its context
        // is its own to keep within its window, and the sizes the catalog
        // has for it are not what it reports its tokens against.
        let same_model = last.provider == state.model.provider
            && last.model == state.model.id
            && !crate::agents::is_agent_api(&state.model.api);
        let overflow = same_model && is_context_overflow(last, state.model.context_window);
        let recoverable_length = same_model && is_recoverable_length(last, state.model.max_tokens);

        // Case 1: a transient provider failure. Context overflow is handled
        // by compaction, never by retrying the same request.
        if !overflow && policy.enabled && stream::is_retryable_assistant_error(last) {
            if attempt < policy.max_retries {
                attempt += 1;
                let delay = policy.delay(attempt);
                notify(
                    notices,
                    "retry",
                    format!(
                        "retry {attempt} of {} in {:.0}s: {}",
                        policy.max_retries,
                        delay.as_secs_f64(),
                        error_summary(last)
                    ),
                );
                let aborts = agent.abort_count();
                sleep(delay);
                if agent.abort_count() != aborts {
                    // Esc during the wait: the error stays as the turn's
                    // last word instead of a retry nobody wants.
                    notify(notices, "retry", "cancelled");
                    break;
                }
                // The failed message stays in the session file but leaves the
                // context the retry sees, now and after a resume.
                drop_last_assistant(agent);
                agent.continue_run().map_err(|error| error.to_string())?;
                report.retries = report.retries.max(attempt);
                continue;
            }
            notify(
                notices,
                "retry",
                format!(
                    "giving up after {}: {}",
                    if attempt == 1 {
                        "one retry".to_owned()
                    } else {
                        format!("{attempt} retries")
                    },
                    error_summary(last)
                ),
            );
        }

        // Cases 2 and 3: the context no longer fits. A failed or truncated
        // turn is compacted and retried once; a completed one is compacted
        // but kept, because a completed assistant turn cannot be continued.
        if overflow || recoverable_length {
            let will_retry = last.stop_reason != stream::STOP_STOP;
            if will_retry && overflow_attempted {
                notify(
                    notices,
                    "compaction",
                    if overflow {
                        "context overflow recovery failed after one compact-and-retry attempt; reduce context or switch to a larger-context model"
                    } else {
                        "truncated response recovery failed after one compact-and-retry attempt"
                    },
                );
            } else if will_retry {
                overflow_attempted = true;
                drop_last_assistant(agent);
                match compaction::compact(agent, "") {
                    Ok(_) => {
                        report.compactions += 1;
                        notify(
                            notices,
                            "compaction",
                            "context overflow: compacted and retrying the turn once",
                        );
                        agent.continue_run().map_err(|error| error.to_string())?;
                        report.overflow_recovery = true;
                        continue;
                    }
                    Err(error) => {
                        notify(
                            notices,
                            "compaction",
                            format!("context overflow, and compaction failed: {error}"),
                        );
                    }
                }
            } else if !overflow_attempted {
                overflow_attempted = true;
                match compaction::compact(agent, "") {
                    Ok(_) => report.compactions += 1,
                    Err(error) => notify(
                        notices,
                        "compaction",
                        format!("context exceeded the window, and compaction failed: {error}"),
                    ),
                }
            }
        } else if auto_compact(agent, notices) {
            // Case 4: threshold crossed by a completed turn; compact between
            // turns so a long tool-heavy run cannot outgrow the window before
            // the next prompt. A failure is a notice, as before a prompt.
            report.compactions += 1;
        }

        // Anything queued by a listener after the loop drained its queues
        // needs a continuation, as pi's post-run loop provides — unless a
        // caller-installed yield hook (e.g. Auto Mode mid-Ralph checkpoints)
        // asked to inspect queued follow-ups while the agent is idle.
        if agent.has_queued_messages() && !agent.should_yield_before_follow_up() {
            agent.continue_run().map_err(|error| error.to_string())?;
            continue;
        }
        break;
    }
    Ok(report)
}

fn last_assistant(messages: &[llm::Message]) -> Option<&llm::AssistantMessage> {
    match messages.last() {
        Some(llm::Message::Assistant(message)) => Some(message),
        _ => None,
    }
}

/// Takes an abandoned attempt (a failed or cut-off reply about to be retried)
/// out of the model context. The agent reports the omission, so the session
/// records it as a pi `context_edit` and a resumed session leaves the attempt
/// out too (pi's `_omitRecoveryAttempt`).
fn drop_last_assistant(agent: &agent::Agent) {
    agent.omit_last_assistant();
}

fn error_summary(message: &llm::AssistantMessage) -> String {
    let summary = message.error_message.trim();
    if summary.is_empty() {
        return "unknown error".to_owned();
    }
    let mut clipped = summary.chars().take(200).collect::<String>();
    if clipped.len() < summary.len() {
        clipped.push('…');
    }
    clipped
}

fn notify(notices: Option<&SessionNoticeSender>, kind: &str, text: impl Into<String>) {
    if let Some(notices) = notices {
        notices.push(kind, text);
    }
}

/// Whether an assistant message means the input no longer fits the model.
///
/// Three shapes, from pi's `isContextOverflow`: a provider error whose text
/// matches a known overflow message; a successful reply whose input usage
/// exceeds the window (z.ai accepts overflow silently); and a `length` stop
/// with no output at all while the input fills the window (Xiaomi MiMo
/// truncates the prompt to fit and leaves no room to answer).
pub fn is_context_overflow(message: &llm::AssistantMessage, context_window: u64) -> bool {
    if message.stop_reason == stream::STOP_ERROR && !message.error_message.is_empty() {
        let text = message.error_message.to_lowercase();
        if !is_non_overflow_error(&text)
            && (matches_overflow_pattern(&text)
                || (message.provider == "cerebras" && is_bodyless_400_or_413(&text)))
        {
            return true;
        }
    }
    let input_tokens = message.usage.input.saturating_add(message.usage.cache_read);
    if context_window > 0
        && message.stop_reason == stream::STOP_STOP
        && input_tokens > context_window
    {
        return true;
    }
    if context_window > 0
        && message.stop_reason == stream::STOP_LENGTH
        && message.usage.output == 0
        && input_tokens as f64 >= context_window as f64 * 0.99
    {
        return true;
    }
    false
}

/// A `length` stop that ended below the model's own output limit was cut by a
/// context-clamped request limit, not by the model, and is worth one
/// compact-and-retry.
pub fn is_recoverable_length(message: &llm::AssistantMessage, desired_max_output: u64) -> bool {
    message.stop_reason == stream::STOP_LENGTH
        && desired_max_output > 0
        && message.usage.output < desired_max_output
}

/// Whether `word` occurs in `text` without an identifier character
/// (`[a-z0-9_]`) on either side.
fn contains_identifier(text: &str, word: &str) -> bool {
    let is_identifier = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    text.match_indices(word).any(|(start, _)| {
        let end = start + word.len();
        let before = start.checked_sub(1).map(|index| text.as_bytes()[index]);
        let after = text.as_bytes().get(end).copied();
        !before.is_some_and(is_identifier) && !after.is_some_and(is_identifier)
    })
}

/// Throttling and rate-limit errors can mention tokens too ("Too many tokens,
/// please wait"); they are never overflow.
fn is_non_overflow_error(text: &str) -> bool {
    text.starts_with("throttling error:")
        || text.starts_with("service unavailable:")
        || text.contains("rate limit")
        || text.contains("too many requests")
}

/// `text` starts with `prefix` followed by the end, whitespace or a colon.
fn status_prefix(text: &str, prefix: &str) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '\n', ':']))
}

/// Cerebras answers an oversized request with a bodyless 400 or 413: pi's
/// "400 status code (no body)", or GoshCoder's message without a detail.
/// Other providers' bodyless 400s are not overflow (pi #9482).
fn is_bodyless_400_or_413(text: &str) -> bool {
    text == "provider request failed with status 400"
        || text == "provider request failed with status 413"
        || ["400", "413"].iter().any(|status| {
            text.strip_prefix(status).is_some_and(|rest| {
                let rest = rest.trim_start();
                let rest = rest
                    .strip_prefix("status code")
                    .unwrap_or(rest)
                    .trim_start();
                rest.starts_with("(no body)")
            })
        })
}

/// The provider messages pi recognizes, matched on lowercase text. Patterns
/// that carried a number in pi are matched on their fixed words.
fn matches_overflow_pattern(text: &str) -> bool {
    const SUBSTRINGS: &[&str] = &[
        "prompt is too long",                    // Anthropic
        "input is too long for requested model", // Bedrock
        "exceeds the context window",            // OpenAI
        "input token count",                     // Google (with "exceeds the maximum" below)
        "maximum prompt length is",              // xAI
        "reduce the length of the messages",     // Groq
        "maximum context length is",             // OpenRouter
        "maximum allowed input length of",       // OpenRouter/Poolside
        "exceeds the limit of",                  // GitHub Copilot
        "exceeds the available context size",    // llama.cpp
        "greater than the context length",       // LM Studio
        "context window exceeds limit",          // MiniMax
        "exceeded model token limit",            // Kimi
        "maximum context length", // Mistral ("too large for model with N maximum context length")
        "but the configured context size is", // DS4
        "model_context_window_exceeded", // z.ai
        "exceeded max context length", // Ollama
        "exceeded context length", // Ollama
        "range of input length should be", // DashScope
        "context_length_exceeded", // generic
        "context length exceeded", // generic
        "context length_exceeded",
        "context_length exceeded",
        "too many tokens",           // generic
        "token limit exceeded",      // generic
        "prompt too long",           // z.ai
        "prompt exceeds max length", // z.ai CN endpoint
        "context window exceeded",   // LiteLLM ContextWindowExceededError
    ];
    if text.contains("input token count") {
        return text.contains("exceeds the maximum");
    }
    // Anthropic's 413 code, but not as part of a longer identifier such as
    // `plugin_request_too_large` (pi #12343).
    if contains_identifier(text, "request_too_large") {
        return true;
    }
    if text.contains("is longer than the model") && text.contains("context length") {
        return true; // Together AI
    }
    // OpenCode Go's request byte-size limit, sent as HTTP 400:
    // "decoded body exceeds 50331648 bytes".
    if let Some((_, rest)) = text.split_once("decoded body exceeds ")
        && let Some((digits, _)) = rest.split_once(" bytes")
        && !digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return true;
    }
    // HTTP 413 means request-size overflow whatever the body says. Only the
    // message prefix counts, never a 413 mentioned inside a body: pi's
    // `formatProviderError` form, a raw SDK status, and GoshCoder's own
    // `provider_error_from_response` wording.
    if status_prefix(text, "provider request failed with status 413")
        || status_prefix(text, "413")
        || text
            .split_once(" api error (413):")
            .is_some_and(|(name, _)| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == ' ' || c == '-')
            })
    {
        return true;
    }
    SUBSTRINGS
        .iter()
        .any(|pattern| *pattern != "input token count" && text.contains(pattern))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Agent, AgentOptions, InitialState};
    use std::sync::{Arc, Mutex};

    fn model() -> llm::Model {
        llm::Model {
            id: "test-model".to_owned(),
            name: "Test".to_owned(),
            api: "openai-completions".to_owned(),
            provider: "test".to_owned(),
            context_window: 200_000,
            max_tokens: 100,
            ..llm::Model::default()
        }
    }

    fn assistant(stop_reason: &str, text: &str, error: &str) -> llm::AssistantMessage {
        llm::AssistantMessage {
            content: vec![llm::ContentBlock::text(text)],
            api: "openai-completions".to_owned(),
            provider: "test".to_owned(),
            model: "test-model".to_owned(),
            stop_reason: stop_reason.to_owned(),
            error_message: error.to_owned(),
            ..llm::AssistantMessage::default()
        }
    }

    /// Enough transcript that compaction has something older than the
    /// retained tail to summarize.
    fn long_history() -> Vec<llm::Message> {
        let mut history = Vec::new();
        for index in 0..40 {
            history.push(llm::Message::User(llm::UserMessage::text(
                format!("earlier question {index} {}", "x".repeat(4000)),
                index,
            )));
            history.push(llm::Message::Assistant(Box::new(assistant(
                "stop",
                &format!("earlier answer {index} {}", "y".repeat(4000)),
                "",
            ))));
        }
        history
    }

    /// A responder that answers from a script and records how many requests
    /// it saw.
    fn scripted_agent(script: Vec<llm::AssistantMessage>) -> (Agent, Arc<Mutex<usize>>) {
        let calls = Arc::new(Mutex::new(0_usize));
        let script = Arc::new(Mutex::new(script));
        let counter = Arc::clone(&calls);
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: model(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, _, _| {
                *counter.lock().expect("calls") += 1;
                let mut script = script.lock().expect("script");
                if script.is_empty() {
                    return Ok(assistant("stop", "fallback", ""));
                }
                Ok(script.remove(0))
            })),
            ..AgentOptions::default()
        });
        (agent, calls)
    }

    #[test]
    fn an_abort_during_the_backoff_stops_the_retry() {
        let (agent, calls) = scripted_agent(vec![
            assistant("error", "", "503 service unavailable"),
            assistant("stop", "never requested", ""),
        ]);
        let waiting = agent.clone();
        let report = run_prompt_with_sleep(
            &agent,
            "hello",
            &RetryPolicy::default(),
            None,
            // The user presses Esc while the retry waits.
            move |_| waiting.abort(),
        )
        .expect("an abort is not a failure");
        assert_eq!(*calls.lock().expect("calls"), 1, "no retry request");
        assert_eq!(report.retries, 0);
        let messages = agent.state().messages;
        assert_eq!(
            last_assistant(&messages).map(|message| message.stop_reason.as_str()),
            Some("error"),
            "the error stays as the turn's last word"
        );
    }

    #[test]
    fn pause_returns_as_soon_as_the_agent_is_aborted() {
        let (agent, _) = scripted_agent(Vec::new());
        let aborter = agent.clone();
        let started = std::time::Instant::now();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            aborter.abort();
        });
        agent.pause(Duration::from_secs(30));
        thread.join().expect("aborter");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn transient_errors_are_retried_with_backoff_and_dropped_from_context() {
        let (agent, calls) = scripted_agent(vec![
            assistant("error", "", "503 service unavailable"),
            assistant("error", "", "overloaded_error: try again"),
            assistant("stop", "done", ""),
        ]);
        let slept = Arc::new(Mutex::new(Vec::new()));
        let sleeps = Arc::clone(&slept);
        let report = run_prompt_with_sleep(
            &agent,
            "hello",
            &RetryPolicy::default(),
            None,
            move |delay| sleeps.lock().expect("sleeps").push(delay),
        )
        .expect("prompt succeeds");
        assert_eq!(*calls.lock().expect("calls"), 3);
        assert_eq!(report.retries, 2);
        assert_eq!(
            *slept.lock().expect("sleeps"),
            [Duration::from_secs(2), Duration::from_secs(4)]
        );
        let messages = agent.state().messages;
        assert_eq!(
            messages.len(),
            2,
            "failed attempts leave the context: {messages:?}"
        );
        assert_eq!(
            last_assistant(&messages).map(|message| message.stop_reason.as_str()),
            Some("stop")
        );
    }

    #[test]
    fn retries_stop_at_the_policy_limit() {
        let (agent, calls) = scripted_agent(vec![
            assistant("error", "", "server error"),
            assistant("error", "", "server error"),
            assistant("error", "", "server error"),
            assistant("error", "", "server error"),
            assistant("stop", "never reached", ""),
        ]);
        let report = run_prompt_with_sleep(
            &agent,
            "hello",
            &RetryPolicy {
                max_retries: 2,
                ..RetryPolicy::default()
            },
            None,
            |_| {},
        )
        .expect("prompt returns the final error as a message");
        assert_eq!(*calls.lock().expect("calls"), 3);
        assert_eq!(report.retries, 2);
        assert_eq!(
            last_assistant(&agent.state().messages).map(|message| message.stop_reason.as_str()),
            Some("error")
        );
    }

    #[test]
    fn disabled_policy_never_retries() {
        let (agent, calls) = scripted_agent(vec![assistant("error", "", "server error")]);
        run_prompt_with_sleep(
            &agent,
            "hello",
            &RetryPolicy {
                enabled: false,
                ..RetryPolicy::default()
            },
            None,
            |_| panic!("no sleep expected"),
        )
        .expect("prompt");
        assert_eq!(*calls.lock().expect("calls"), 1);
    }

    #[test]
    fn overflow_detection_covers_error_text_silent_and_length_shapes() {
        let error = assistant(
            "error",
            "",
            "prompt is too long: 213462 tokens > 200000 maximum",
        );
        assert!(is_context_overflow(&error, 200_000));
        let throttled = assistant(
            "error",
            "",
            "Throttling error: Too many tokens, please wait",
        );
        assert!(!is_context_overflow(&throttled, 200_000));
        let google = assistant(
            "error",
            "",
            "The input token count (1196265) exceeds the maximum number of tokens allowed (1048575)",
        );
        assert!(is_context_overflow(&google, 0));
        let cerebras = assistant("error", "", "413 status code (no body)");
        assert!(is_context_overflow(&cerebras, 0));
        let unrelated = assistant("error", "", "invalid api key");
        assert!(!is_context_overflow(&unrelated, 1000));

        let mut silent = assistant("stop", "ok", "");
        silent.usage.input = 900;
        silent.usage.cache_read = 200;
        assert!(is_context_overflow(&silent, 1000));
        assert!(
            !is_context_overflow(&silent, 0),
            "no window, no silent check"
        );

        let mut truncated = assistant("length", "", "");
        truncated.usage.input = 995;
        assert!(is_context_overflow(&truncated, 1000));
        truncated.usage.output = 5;
        assert!(!is_context_overflow(&truncated, 1000));
        assert!(is_recoverable_length(&truncated, 100));
        assert!(!is_recoverable_length(&truncated, 5));
    }

    #[test]
    fn overflow_errors_compact_and_retry_exactly_once() {
        let (agent, calls) = scripted_agent(vec![
            assistant(
                "error",
                "",
                "prompt is too long: 2000 tokens > 1000 maximum",
            ),
            assistant("stop", "summary of the earlier work", ""),
            assistant("stop", "recovered", ""),
        ]);
        agent.set_context(long_history(), Vec::new());
        let report = run_prompt_with_sleep(&agent, "hello", &RetryPolicy::default(), None, |_| {
            panic!("overflow is not a retry")
        })
        .expect("prompt");
        assert!(report.overflow_recovery);
        assert_eq!(report.compactions, 1);
        // The failed turn, the summarizer, and the retried turn.
        assert_eq!(*calls.lock().expect("calls"), 3);
        let messages = agent.state().messages;
        assert_eq!(
            last_assistant(&messages).map(|message| message.stop_reason.as_str()),
            Some("stop")
        );
        assert!(
            messages.iter().all(|message| !matches!(
                message,
                llm::Message::Assistant(inner) if inner.stop_reason == "error"
            )),
            "the overflowing turn leaves the context"
        );
    }

    /// A coding agent GoshCoder runs keeps its own context, and counts its
    /// tokens against its own window, not the catalog's guess at one.
    /// GoshCoder neither summarises its record of the conversation, which
    /// is not what the agent works from, nor runs the turn again.
    #[test]
    fn a_driven_agents_context_is_left_to_the_agent() {
        let reply = |api: &str| llm::AssistantMessage {
            api: api.to_owned(),
            usage: llm::Usage {
                input: 900_000,
                total_tokens: 900_000,
                ..llm::Usage::default()
            },
            ..assistant("stop", "done", "")
        };
        let run = |api: &str| {
            let (agent, calls) = scripted_agent(vec![reply(api)]);
            agent.set_model(llm::Model {
                api: api.to_owned(),
                ..model()
            });
            agent.set_context(long_history(), Vec::new());
            let report =
                run_prompt_with_sleep(&agent, "hello", &RetryPolicy::default(), None, |_| {
                    panic!("nothing is retried")
                })
                .expect("prompt");
            let calls = *calls.lock().expect("calls");
            (report, calls, agent.state().compactions.len())
        };

        // More tokens than the catalog says fit: from a model GoshCoder
        // sends the conversation to, that is a context to compact.
        let (report, calls, compactions) = run("openai-completions");
        assert_eq!((report.compactions, calls, compactions), (1, 2, 1));

        // From an agent it is the agent's own business.
        let (report, calls, compactions) = run(crate::agents::API);
        assert_eq!((report.compactions, calls, compactions), (0, 1, 0));
        assert!(!report.overflow_recovery);
    }

    #[test]
    fn a_second_overflow_is_reported_not_retried_forever() {
        let (agent, calls) = scripted_agent(vec![
            assistant("error", "", "prompt is too long"),
            assistant("stop", "summary", ""),
            assistant("error", "", "prompt is too long"),
            assistant("stop", "never requested", ""),
        ]);
        agent.set_context(long_history(), Vec::new());
        let report = run_prompt_with_sleep(&agent, "hello", &RetryPolicy::default(), None, |_| {})
            .expect("prompt");
        // The failed turn, the summarizer, the retried turn; the second
        // overflow is reported and nothing more is requested.
        assert_eq!(*calls.lock().expect("calls"), 3);
        assert!(report.overflow_recovery);
        assert_eq!(
            last_assistant(&agent.state().messages).map(|message| message.stop_reason.as_str()),
            Some("error")
        );
    }

    #[test]
    fn queued_messages_keep_the_run_going() {
        let (agent, calls) = scripted_agent(vec![
            assistant("stop", "first", ""),
            assistant("stop", "second", ""),
        ]);
        // A listener queues a follow-up as the run ends, the way an extension
        // hook would; the post-run loop must pick it up.
        let queued = Arc::new(Mutex::new(false));
        let flag = Arc::clone(&queued);
        let hook_agent = agent.clone();
        let _subscription = agent.subscribe(move |event| {
            if event.kind == agent::EventKind::AgentEnd
                && !std::mem::replace(&mut *flag.lock().expect("flag"), true)
            {
                hook_agent.follow_up(llm::Message::User(llm::UserMessage::text("more", 1)));
            }
        });
        run_prompt_with_sleep(&agent, "hello", &RetryPolicy::default(), None, |_| {})
            .expect("prompt");
        let preview = agent
            .state()
            .messages
            .iter()
            .map(|message| format!("{}:{}", message.role(), message.text_preview()))
            .collect::<Vec<_>>();
        assert_eq!(*calls.lock().expect("calls"), 2, "{preview:?}");
        assert_eq!(
            last_assistant(&agent.state().messages)
                .and_then(|message| message.content[0].plain_text()),
            Some("second")
        );
    }

    #[test]
    fn a_failed_automatic_compaction_is_a_notice_and_the_prompt_still_runs() {
        // Handbook F-11: pi reports "Auto-compaction failed" and sends the
        // prompt anyway.
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: llm::Model {
                    context_window: 20_000,
                    ..model()
                },
                messages: long_history(),
                ..InitialState::default()
            },
            responder: Some(Arc::new(|_, context, _| {
                Ok(if context.system_prompt.contains("context compactor") {
                    assistant("error", "", "invalid request: unsupported parameter")
                } else {
                    assistant("stop", "answer", "")
                })
            })),
            ..AgentOptions::default()
        });
        let (notices, collected) = SessionNoticeSender::collecting();
        run_prompt_with_sleep(
            &agent,
            "hello",
            &RetryPolicy::default(),
            Some(&notices),
            |_| {},
        )
        .expect("the prompt is not blocked");
        assert_eq!(
            last_assistant(&agent.state().messages)
                .and_then(|message| message.content[0].plain_text()),
            Some("answer")
        );
        let collected = collected.lock().expect("notices");
        assert!(
            collected
                .iter()
                .any(|notice| notice.text.starts_with("Auto-compaction failed:")),
            "{collected:?}"
        );
    }

    #[test]
    fn run_prompt_compacts_between_tool_turns() {
        let tool = agent::Tool::new(
            "echo",
            "Echo",
            "Returns a large result",
            serde_json::json!({"type": "object", "properties": {}}),
            |_, _, _, _| Ok(agent::ToolResult::text("r".repeat(40_000))),
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let agent = Agent::new(AgentOptions {
            initial_state: InitialState {
                model: llm::Model {
                    context_window: 10_000,
                    ..model()
                },
                tools: vec![tool],
                messages: vec![
                    llm::Message::User(llm::UserMessage::text("old request", 1)),
                    llm::Message::Assistant(Box::new(assistant("stop", "old reply", ""))),
                ],
                ..InitialState::default()
            },
            responder: Some(Arc::new(move |_, context, _| {
                if context.system_prompt.contains("context compactor") {
                    return Ok(assistant("stop", "## Goal\nsummary", ""));
                }
                let mut seen = seen.lock().expect("requests");
                seen.push(context.messages[0].text_preview());
                if seen.len() > 1 {
                    return Ok(assistant("stop", "done", ""));
                }
                // Small reported usage: only the large tool result that
                // follows pushes the context over the threshold (pi #6879).
                let mut call = assistant("toolUse", "", "");
                call.content = vec![llm::ContentBlock::ToolCall(llm::ToolCall {
                    id: "one".to_owned(),
                    name: "echo".to_owned(),
                    arguments: std::collections::BTreeMap::new(),
                    thought_signature: String::new(),
                    namespace: String::new(),
                })];
                call.usage.total_tokens = 1_000;
                Ok(call)
            })),
            ..AgentOptions::default()
        });
        run_prompt_with_sleep(
            &agent,
            "latest request",
            &RetryPolicy::default(),
            None,
            |_| {},
        )
        .expect("prompt");
        let requests = requests.lock().expect("requests");
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].contains(compaction::SUMMARY_OPEN),
            "the request after the tool batch already runs on the compacted context: {requests:?}"
        );
    }

    #[test]
    fn request_too_large_is_overflow_only_as_a_whole_code() {
        // pi #12343: a longer identifier is some other limit.
        let anthropic = assistant(
            "error",
            "",
            r#"413 {"error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#,
        );
        assert!(is_context_overflow(&anthropic, 0));
        let plugin = assistant(
            "error",
            "",
            "400 plugin_request_too_large: payload rejected",
        );
        assert!(!is_context_overflow(&plugin, 0));
        let suffixed = assistant("error", "", "request_too_large_for_plan");
        assert!(!is_context_overflow(&suffixed, 0));
    }

    /// Overflow messages pi recognizes since v0.84.3, and the rules that keep
    /// unrelated 400/413s out of compact-and-retry.
    #[test]
    fn overflow_detection_covers_pi_one_eight_messages() {
        for message in [
            "{\"code\":\"1261\",\"message\":\"Prompt too long\"}",
            "{\"code\":\"1261\",\"message\":\"Prompt exceeds max length\"}",
            "400: {\"message\":\"Upstream request failed: [invalid_request_error] decoded body exceeds 50331648 bytes\"}",
            "litellm.ContextWindowExceededError: Context Window exceeded for given call.",
            "provider request failed with status 413",
            "provider request failed with status 413: failed to parse request",
            "opencode-go API error (413): {\"message\":\"failed to parse request\"}",
        ] {
            assert!(
                is_context_overflow(&assistant("error", "", message), 0),
                "{message}"
            );
        }
        for message in [
            "provider request failed with status 400: the 413 page was not found",
            "decoded body exceeds limits",
            "provider request failed with status 400",
        ] {
            assert!(
                !is_context_overflow(&assistant("error", "", message), 0),
                "{message}"
            );
        }
        // A bodyless 400 is Cerebras's overflow signal and nobody else's.
        let mut cerebras = assistant("error", "", "provider request failed with status 400");
        cerebras.provider = "cerebras".to_owned();
        assert!(is_context_overflow(&cerebras, 0));
        let mut other = assistant("error", "", "400 status code (no body)");
        assert!(!is_context_overflow(&other, 0));
        other.provider = "cerebras".to_owned();
        assert!(is_context_overflow(&other, 0));
    }

    #[test]
    fn retry_backoff_is_capped_at_sixty_seconds() {
        let policy = RetryPolicy {
            enabled: true,
            max_retries: 10,
            base_delay: Duration::from_secs(2),
        };
        assert_eq!(policy.delay(3), Duration::from_secs(8));
        assert_eq!(policy.delay(9), stream::MAX_AGENT_RETRY_DELAY);
    }
}
