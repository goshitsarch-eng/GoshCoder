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

/// How a turn recovers from temporary provider rate limits and overloads.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RateLimitRecoveryPolicy {
    pub enabled: bool,
    /// Bounded retry attempts on temporary rate limits and overloads.
    pub max_retries: u32,
    /// Initial exponential backoff in seconds when no `Retry-After` hint is present.
    pub initial_backoff_seconds: u64,
    /// Maximum delay for any single backoff wait.
    pub max_backoff_seconds: u64,
    /// Honor `Retry-After` headers and provider reset hints (clamped to `max_backoff_seconds`).
    pub respect_retry_after: bool,
    /// Maximum cumulative wait across the retries of one turn.
    pub max_total_wait_seconds: u64,
    /// Continue the interrupted turn on the same provider after waiting.
    pub auto_continue_after_wait: bool,
    /// Never silently fall back to another provider or metered billing when rate-limited.
    pub never_fallback_to_metered: bool,
}

impl Default for RateLimitRecoveryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 6,
            initial_backoff_seconds: 5,
            max_backoff_seconds: 300,
            respect_retry_after: true,
            max_total_wait_seconds: 900,
            auto_continue_after_wait: true,
            never_fallback_to_metered: true,
        }
    }
}

impl RateLimitRecoveryPolicy {
    pub fn sanitized(mut self) -> Self {
        self.max_retries = self.max_retries.min(20);
        self.initial_backoff_seconds = self.initial_backoff_seconds.clamp(1, 300);
        self.max_backoff_seconds = self
            .max_backoff_seconds
            .clamp(self.initial_backoff_seconds, 1_800);
        self.max_total_wait_seconds = self
            .max_total_wait_seconds
            .clamp(self.max_backoff_seconds, 7_200);
        self
    }
}

/// Post-run retry and rate-limit recovery policy.
///
/// Defaults preserve pi's `settings.retry` (3 retries, 2 s doubling capped at 60 s).
/// Auto Mode installs [`RetryPolicy::from_rate_limit_policy`] from `auto.json`'s
/// `rateLimitRecovery` settings with `Retry-After` respect, bounded cumulative wait,
/// visible countdowns, and strict same-provider continuation (never falling back to
/// another provider or metered billing).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay: Duration,
    /// Upper bound on any single backoff sleep.
    pub max_delay: Duration,
    /// Whether to honor provider `Retry-After` headers / reset hints (clamped to `max_delay`).
    pub respect_retry_after: bool,
    /// Optional cumulative wait cap across all retry sleeps within a single turn.
    pub max_total_wait: Option<Duration>,
    /// Whether to continue the turn on the same provider automatically after backoff.
    pub auto_continue_after_wait: bool,
    /// When true (installed by `from_rate_limit_policy`), the extended retry count,
    /// initial backoff, and total wait cap apply specifically to rate-limit (429/RPM/TPM/overload)
    /// errors while ordinary non-rate-limit 5xx/network errors stay on the bounded
    /// default transient retry budget (3 retries, 2 s doubling, max 60 s).
    pub rate_limit_only_extended: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_retries: 3,
            base_delay: Duration::from_secs(2),
            max_delay: stream::MAX_AGENT_RETRY_DELAY,
            respect_retry_after: true,
            max_total_wait: None,
            auto_continue_after_wait: true,
            rate_limit_only_extended: false,
        }
    }
}

impl RetryPolicy {
    /// Builds a turn retry policy from a [`RateLimitRecoveryPolicy`].
    pub fn from_rate_limit_policy(cfg: &RateLimitRecoveryPolicy) -> Self {
        let clean = cfg.clone().sanitized();
        Self {
            enabled: clean.enabled,
            max_retries: clean.max_retries,
            base_delay: Duration::from_secs(clean.initial_backoff_seconds),
            max_delay: Duration::from_secs(clean.max_backoff_seconds),
            respect_retry_after: clean.respect_retry_after,
            max_total_wait: Some(Duration::from_secs(clean.max_total_wait_seconds)),
            auto_continue_after_wait: clean.auto_continue_after_wait,
            rate_limit_only_extended: true,
        }
    }

    /// Backoff before `attempt` (1-based): doubles from `base_delay`, capped at `max_delay`.
    pub(crate) fn delay(&self, attempt: u32) -> Duration {
        let doubling = 1_u32 << attempt.saturating_sub(1).min(16);
        self.base_delay.saturating_mul(doubling).min(self.max_delay)
    }

    /// Computes effective wait delay for `attempt`, honoring an explicit `retry_after`
    /// hint when configured and clamping cleanly to `max_delay`.
    pub(crate) fn delay_with_hint(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let backoff = self.delay(attempt);
        if self.respect_retry_after
            && let Some(hint) = retry_after
        {
            return hint.clamp(Duration::from_millis(250), self.max_delay);
        }
        backoff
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
    /// Total milliseconds spent waiting on bounded rate-limit/retry backoffs.
    pub total_retry_wait_ms: u64,
    /// True when rate-limit recovery exhausted retries/wait budget (or auto-continue
    /// was disabled) without switching providers or billing identities.
    pub rate_limit_exhausted: bool,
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
    let (_, origin_sid, origin_gen) = agent.state_with_identity();
    run_message_for_session(agent, &origin_sid, origin_gen, message, policy, notices)
}

/// R49A2-F08: Session- and generation-bound variant of [`run_message`] so a `/resume B` arriving
/// before the turn worker starts OR during pre-turn automatic compaction aborts cleanly without
/// submitting session A's prompt into session B!
pub fn run_message_for_session(
    agent: &agent::Agent,
    origin_session_id: &str,
    mut expected_generation: u64,
    message: llm::Message,
    policy: &RetryPolicy,
    notices: Option<&SessionNoticeSender>,
) -> Result<TurnReport, String> {
    install_turn_compaction(agent, notices);
    match auto_compact_for_session(agent, origin_session_id, expected_generation, notices) {
        AutoCompactOutcome::Compacted => {
            expected_generation = expected_generation.saturating_add(1);
        }
        AutoCompactOutcome::SkippedOrFailed => {}
        AutoCompactOutcome::StaleSession => {
            return Err(
                "session or transcript changed during automatic compaction; message was not sent"
                    .to_owned(),
            );
        }
    }
    agent
        .prompt_messages_for_session(origin_session_id, expected_generation, vec![message])
        .map_err(|error| error.to_string())?;
    finish_run(agent, origin_session_id, policy, notices, |delay| {
        agent.pause(delay)
    })
}

fn run_prompt_with_sleep(
    agent: &agent::Agent,
    prompt: impl Into<String>,
    policy: &RetryPolicy,
    notices: Option<&SessionNoticeSender>,
    sleep: impl Fn(Duration),
) -> Result<TurnReport, String> {
    let (_, origin_sid, mut expected_generation) = agent.state_with_identity();
    install_turn_compaction(agent, notices);
    // A failed automatic compaction is a notice, not a reason to drop the
    // prompt: pi reports "Auto-compaction failed" and sends the prompt
    // anyway (`agent-session.ts` `_runAutoCompaction`), so a transient
    // summary failure near the limit does not block every prompt — EXCEPT
    // when the active session/generation changed concurrently (R49A2-F08)!
    match auto_compact_for_session(agent, &origin_sid, expected_generation, notices) {
        AutoCompactOutcome::Compacted => {
            expected_generation = expected_generation.saturating_add(1);
        }
        AutoCompactOutcome::SkippedOrFailed => {}
        AutoCompactOutcome::StaleSession => {
            return Err(
                "session or transcript changed during automatic compaction; prompt was not sent"
                    .to_owned(),
            );
        }
    }
    let msg = llm::Message::User(llm::UserMessage::text(prompt, crate::activity::now_ms()));
    agent
        .prompt_messages_for_session(&origin_sid, expected_generation, vec![msg])
        .map_err(|error| error.to_string())?;
    finish_run(agent, &origin_sid, policy, notices, sleep)
}

/// RAII guard that resets an activity role to `Ready`/`Idle` when compaction exits.
struct CompactionActivityGuard {
    tracker: Option<crate::activity::ActivityTracker>,
    owner: String,
}

impl CompactionActivityGuard {
    fn enter(agent: &agent::Agent, detail: &str) -> Self {
        let tracker = agent.activity_tracker();
        let owner = {
            let (model, _, _, _) = agent.model_and_streaming_meta();
            if model.name.is_empty() {
                model.id
            } else {
                model.name
            }
        };
        if let Some(ref t) = tracker {
            t.set_role(
                crate::activity::RoleId::Summarizer,
                crate::activity::ActivityState::SummarizingContext,
                "Context compaction",
                detail,
                Some(detail.to_owned()),
                None,
            );
            t.set_role(
                crate::activity::RoleId::Executor,
                crate::activity::ActivityState::SummarizingContext,
                owner.clone(),
                detail,
                Some(detail.to_owned()),
                None,
            );
        }
        Self { tracker, owner }
    }
}

impl Drop for CompactionActivityGuard {
    fn drop(&mut self) {
        if let Some(ref t) = self.tracker {
            t.clear_role(
                crate::activity::RoleId::Summarizer,
                crate::activity::ActivityState::Idle,
                "Idle",
            );
            let snap = t.snapshot();
            if snap
                .role(crate::activity::RoleId::Executor)
                .is_some_and(|r| r.state == crate::activity::ActivityState::SummarizingContext)
            {
                t.set_role(
                    crate::activity::RoleId::Executor,
                    crate::activity::ActivityState::Ready,
                    self.owner.clone(),
                    "",
                    None,
                    None,
                );
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutoCompactOutcome {
    Compacted,
    SkippedOrFailed,
    StaleSession,
}

/// Threshold compaction that reports instead of failing: a cancelled one
/// (Esc) quietly, any other failure as a notice — while distinguishing
/// `StaleSnapshot` (session switched or transcript mutated concurrently) so
/// callers abort stale prompt submission instead of targeting the new session!
fn auto_compact_for_session(
    agent: &agent::Agent,
    expected_session_id: &str,
    expected_generation: u64,
    notices: Option<&SessionNoticeSender>,
) -> AutoCompactOutcome {
    let _guard = if compaction::needs_auto_compact(agent) {
        Some(CompactionActivityGuard::enter(
            agent,
            "Compacting session context",
        ))
    } else {
        None
    };
    match compaction::maybe_auto_compact_for_session(
        agent,
        expected_session_id,
        expected_generation,
    ) {
        Ok(Some(_)) => AutoCompactOutcome::Compacted,
        Ok(None) => AutoCompactOutcome::SkippedOrFailed,
        Err(compaction::CompactionError::Agent(agent::AgentError::StaleSnapshot { .. })) => {
            notify(
                notices,
                "compaction",
                "automatic compaction aborted: session or transcript changed",
            );
            AutoCompactOutcome::StaleSession
        }
        Err(compaction::CompactionError::Cancelled) => {
            notify(notices, "compaction", "automatic compaction cancelled");
            AutoCompactOutcome::SkippedOrFailed
        }
        Err(error) => {
            notify(
                notices,
                "compaction",
                format!("Auto-compaction failed: {error}"),
            );
            AutoCompactOutcome::SkippedOrFailed
        }
    }
}

/// Threshold compaction for mid-run `PrepareNextTurn` hooks (already serialized inside `run_loop`).
fn auto_compact(agent: &agent::Agent, notices: Option<&SessionNoticeSender>) -> bool {
    let (_, sid, session_gen) = agent.state_with_identity();
    auto_compact_for_session(agent, &sid, session_gen, notices) == AutoCompactOutcome::Compacted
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

/// Returns true when the assistant error reflects a temporary provider rate limit
/// (HTTP 429 / RPM / TPM / overload) rather than a generic network/5xx error.
pub(crate) fn is_rate_limit_error(message: &llm::AssistantMessage) -> bool {
    let low = message.error_message.to_ascii_lowercase();
    low.contains("429")
        || low.contains("rate limit")
        || low.contains("rate_limit")
        || low.contains("too many requests")
        || low.contains("overloaded")
        || low.contains("retry-after")
        || low.contains("retry after")
}

/// Parses an explicit `Retry-After` / `retry-after-ms` / `"retry in Ns"` hint from
/// a provider error message string (bounded cleanly).
pub(crate) fn parse_retry_after_hint_from_text(text: &str) -> Option<Duration> {
    let low = text.to_ascii_lowercase();
    // 1. Millisecond hint: `retry-after-ms: 1500` or `retry_after_ms=1500`
    for needle in ["retry-after-ms", "retry_after_ms"] {
        if let Some(idx) = low.find(needle) {
            let rest = low[idx + needle.len()..].trim_start_matches([':', '=', ' ', '\t']);
            let num: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(ms) = num.parse::<f64>()
                && ms.is_finite()
                && ms >= 0.0
            {
                return Some(Duration::from_millis(ms.round() as u64));
            }
        }
    }
    // 2. Seconds / duration hints: `retry-after: 45`, `retry after 30s`, `try again in 1m 20s`
    for needle in [
        "retry-after",
        "retry after",
        "try again in",
        "wait ",
        "resets in",
    ] {
        if let Some(idx) = low.find(needle) {
            let rest = low[idx + needle.len()..].trim_start_matches([':', '=', ' ', '\t']);
            let mut total_secs: f64 = 0.0;
            let mut matched = false;
            let mut cursor = rest;
            // Parse up to two adjacent unit components (e.g. "2m 15s" or "45s" or "30").
            for _ in 0..2 {
                cursor = cursor.trim_start();
                let num_len = cursor
                    .bytes()
                    .take_while(|b| b.is_ascii_digit() || *b == b'.')
                    .count();
                if num_len == 0 {
                    break;
                }
                let Ok(val) = cursor[..num_len].parse::<f64>() else {
                    break;
                };
                if !val.is_finite() || val < 0.0 {
                    break;
                }
                let after = cursor[num_len..].trim_start();
                let word = after.bytes().take_while(u8::is_ascii_alphabetic).count();
                let (mult, consumed) = if after.starts_with("ms") {
                    (0.001, 2)
                } else if matches!(&after[..word], "h" | "hr" | "hrs" | "hour" | "hours") {
                    (3_600.0, word)
                } else if matches!(&after[..word], "d" | "day" | "days") {
                    (86_400.0, word)
                } else if after.starts_with("minutes") {
                    (60.0, 7)
                } else if after.starts_with("minute") {
                    (60.0, 6)
                } else if after.starts_with("mins") {
                    (60.0, 4)
                } else if after.starts_with("min") {
                    (60.0, 3)
                } else if after.starts_with('m')
                    && after
                        .as_bytes()
                        .get(1)
                        .is_none_or(|b| !b.is_ascii_alphabetic())
                {
                    (60.0, 1)
                } else if after.starts_with("seconds") {
                    (1.0, 7)
                } else if after.starts_with("second") {
                    (1.0, 6)
                } else if after.starts_with("secs") {
                    (1.0, 4)
                } else if after.starts_with("sec") {
                    (1.0, 3)
                } else if after.starts_with('s')
                    && after
                        .as_bytes()
                        .get(1)
                        .is_none_or(|b| !b.is_ascii_alphabetic())
                {
                    (1.0, 1)
                } else if !matched {
                    // Bare number immediately after `retry-after:` means seconds.
                    (1.0, 0)
                } else {
                    break;
                };
                total_secs += val * mult;
                matched = true;
                cursor = &after[consumed..];
                if consumed == 0 {
                    break;
                }
            }
            if matched && total_secs > 0.0 {
                return Some(Duration::from_millis((total_secs * 1_000.0).round() as u64));
            }
        }
    }
    None
}

/// Extracts an official `Retry-After` wait hint from either cached HTTP/provider
/// rate-limit headers or the assistant error message text.
///
/// Multi-hour/multi-day subscription resets are NOT mistaken for short transient
/// HTTP 429 retry delays.
fn extract_retry_after_delay(
    last: &llm::AssistantMessage,
    max_delay: Duration,
) -> Option<Duration> {
    if !last.error_message.is_empty()
        && let Some(d) = parse_retry_after_hint_from_text(&last.error_message)
    {
        return Some(d);
    }
    if !last.provider.is_empty()
        && let Some(snap) = crate::providers::latest_rate_limits(&last.provider)
    {
        let now_ms = crate::activity::now_ms();
        // Only treat fresh (< 15 s old) rate-limited header snapshots as this turn's Retry-After.
        if now_ms.saturating_sub(snap.fetched_at_ms) <= 15_000 {
            let ceiling_ms = (max_delay.as_millis() as i64).saturating_mul(4).max(60_000);
            if let Some(delta_ms) = snap
                .windows
                .iter()
                .filter(|w| w.rate_limited)
                .filter_map(|w| w.resets_at_ms)
                .map(|r| r.saturating_sub(now_ms))
                .filter(|d| *d > 0 && *d <= ceiling_ms)
                .min()
            {
                return Some(Duration::from_millis(delta_ms as u64));
            }
        }
    }
    None
}

/// The post-run loop shared by every prompt path.
fn finish_run(
    agent: &agent::Agent,
    origin_session_id: &str,
    policy: &RetryPolicy,
    notices: Option<&SessionNoticeSender>,
    sleep: impl Fn(Duration),
) -> Result<TurnReport, String> {
    let mut report = TurnReport::default();
    let mut attempt = 0_u32;
    let mut total_waited = Duration::ZERO;
    let mut overflow_attempted = false;
    loop {
        let (state, loop_sid, loop_gen) = agent.state_with_identity();
        if loop_sid != origin_session_id {
            break;
        }
        let Some(last) = last_assistant(&state.messages) else {
            break;
        };
        if last.stop_reason != stream::STOP_ERROR {
            // pi resets the retry counter on any successful response.
            attempt = 0;
            total_waited = Duration::ZERO;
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

        // Case 1: a transient provider failure / rate limit. Context overflow is handled
        // by compaction, never by retrying the same request. Never silently switch
        // providers or billing identities when rate-limited.
        if !overflow && policy.enabled && stream::is_retryable_assistant_error(last) {
            let rate_limited = is_rate_limit_error(last);
            let effective_policy = if !rate_limited && policy.rate_limit_only_extended {
                let d = RetryPolicy::default();
                RetryPolicy {
                    enabled: policy.enabled,
                    max_retries: policy.max_retries.min(d.max_retries),
                    base_delay: policy.base_delay.min(d.base_delay),
                    max_delay: policy.max_delay.min(d.max_delay),
                    respect_retry_after: policy.respect_retry_after,
                    max_total_wait: policy.max_total_wait,
                    auto_continue_after_wait: true,
                    rate_limit_only_extended: false,
                }
            } else {
                *policy
            };
            if !effective_policy.auto_continue_after_wait && rate_limited {
                report.rate_limit_exhausted = true;
                notify(
                    notices,
                    "retry",
                    format!(
                        "rate-limited on {}/{}; auto-continue is disabled (will not silently switch providers): {}",
                        last.provider,
                        last.model,
                        error_summary(last)
                    ),
                );
            } else if attempt < effective_policy.max_retries {
                let next_attempt = attempt + 1;
                let retry_after = if effective_policy.respect_retry_after {
                    extract_retry_after_delay(last, effective_policy.max_delay)
                } else {
                    None
                };
                let mut delay = effective_policy.delay_with_hint(next_attempt, retry_after);
                let budget_exceeded = if let Some(cap) = effective_policy.max_total_wait {
                    if total_waited >= cap {
                        true
                    } else {
                        let remaining = cap.saturating_sub(total_waited);
                        if delay > remaining {
                            if remaining < Duration::from_secs(1) {
                                true
                            } else {
                                delay = remaining;
                                false
                            }
                        } else {
                            false
                        }
                    }
                } else {
                    false
                };
                if budget_exceeded {
                    if rate_limited {
                        report.rate_limit_exhausted = true;
                    }
                    notify(
                        notices,
                        "retry",
                        format!(
                            "rate-limit recovery wait budget exhausted ({:.0}s) after {} attempt(s) on {}/{} (preserving provider/billing identity): {}",
                            total_waited.as_secs_f64(),
                            attempt,
                            last.provider,
                            last.model,
                            error_summary(last)
                        ),
                    );
                } else {
                    attempt = next_attempt;
                    let summary = error_summary(last);
                    let source_tag = if retry_after.is_some() {
                        " (Retry-After)"
                    } else {
                        ""
                    };
                    if let Some(tracker) = agent.activity_tracker() {
                        let retry_at_ms =
                            crate::activity::now_ms().saturating_add(delay.as_millis() as i64);
                        tracker.set_retry(
                            crate::activity::RoleId::Executor,
                            rate_limited,
                            attempt,
                            effective_policy.max_retries,
                            retry_at_ms,
                            format!(
                                "Retry {attempt}/{} in {:.0}s{source_tag}: {summary}",
                                effective_policy.max_retries,
                                delay.as_secs_f64()
                            ),
                        );
                    }
                    notify(
                        notices,
                        "retry",
                        format!(
                            "retry {attempt} of {} in {:.0}s{source_tag}: {summary}",
                            effective_policy.max_retries,
                            delay.as_secs_f64(),
                        ),
                    );
                    let aborts = agent.abort_count();
                    sleep(delay);
                    total_waited = total_waited.saturating_add(delay);
                    report.total_retry_wait_ms = report
                        .total_retry_wait_ms
                        .saturating_add(delay.as_millis() as u64);
                    if agent.abort_count() != aborts {
                        // Esc during the wait: the error stays as the turn's
                        // last word instead of a retry nobody wants.
                        notify(notices, "retry", "cancelled");
                        break;
                    }
                    // R49A2-F07: Bind retry omission and continuation strictly to the exact
                    // originating `(session_id, generation, messages.len())` so switching sessions
                    // via `/resume B` during retry backoff NEVER omits B's valid assistant response
                    // or re-executes B's prior user turn!
                    let Some(after_omit_gen) = agent.omit_last_assistant_if_unchanged(
                        &loop_sid,
                        loop_gen,
                        state.messages.len(),
                    ) else {
                        notify(
                            notices,
                            "retry",
                            "cancelled: session or transcript changed during retry wait",
                        );
                        break;
                    };
                    match agent.continue_run_for_session(&loop_sid, after_omit_gen) {
                        Ok(()) => {}
                        Err(agent::AgentError::StaleSnapshot { .. }) => {
                            notify(
                                notices,
                                "retry",
                                "cancelled: session or transcript changed before retry dispatch",
                            );
                            break;
                        }
                        Err(error) => return Err(error.to_string()),
                    }
                    report.retries = report.retries.max(attempt);
                    continue;
                }
            } else {
                if rate_limited {
                    report.rate_limit_exhausted = true;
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
                let Some(after_omit_gen) = agent.omit_last_assistant_if_unchanged(
                    &loop_sid,
                    loop_gen,
                    state.messages.len(),
                ) else {
                    break;
                };
                let compact_res = {
                    let _guard =
                        CompactionActivityGuard::enter(agent, "Compacting context after overflow");
                    compaction::compact_for_session(agent, &loop_sid, after_omit_gen, "")
                };
                match compact_res {
                    Ok(_) => {
                        report.compactions += 1;
                        notify(
                            notices,
                            "compaction",
                            "context overflow: compacted and retrying the turn once",
                        );
                        match agent
                            .continue_run_for_session(&loop_sid, after_omit_gen.saturating_add(1))
                        {
                            Ok(()) => {}
                            Err(agent::AgentError::StaleSnapshot { .. }) => break,
                            Err(error) => return Err(error.to_string()),
                        }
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
                let compact_res = {
                    let _guard = CompactionActivityGuard::enter(
                        agent,
                        "Compacting context after window limit",
                    );
                    compaction::compact_for_session(agent, &loop_sid, loop_gen, "")
                };
                match compact_res {
                    Ok(_) => report.compactions += 1,
                    Err(error) => notify(
                        notices,
                        "compaction",
                        format!("context exceeded the window, and compaction failed: {error}"),
                    ),
                }
            }
        } else {
            match auto_compact_for_session(agent, &loop_sid, loop_gen, notices) {
                AutoCompactOutcome::Compacted => {
                    // Case 4: threshold crossed by a completed turn; compact between
                    // turns so a long tool-heavy run cannot outgrow the window before
                    // the next prompt. A failure is a notice, as before a prompt.
                    report.compactions += 1;
                }
                AutoCompactOutcome::SkippedOrFailed => {}
                AutoCompactOutcome::StaleSession => break,
            }
        }

        // Anything queued by a listener after the loop drained its queues
        // needs a continuation, as pi's post-run loop provides — unless a
        // caller-installed yield hook (e.g. Auto Mode mid-Ralph checkpoints)
        // asked to inspect queued follow-ups while the agent is idle or the
        // active session switched concurrently!
        let (_, post_sid, post_gen) = agent.state_with_identity();
        if post_sid == origin_session_id
            && agent.has_queued_messages()
            && !agent.should_yield_before_follow_up()
        {
            match agent.continue_run_for_session(&post_sid, post_gen) {
                Ok(()) => continue,
                Err(agent::AgentError::StaleSnapshot { .. }) => break,
                Err(error) => return Err(error.to_string()),
            }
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
/// out of the model context. Retained for internal tests; production retry loops
/// use [`agent::Agent::omit_last_assistant_if_unchanged`].
#[allow(dead_code)]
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
    fn retry_hints_in_hours_and_days_are_not_seconds() {
        for (text, seconds) in [
            ("try again in 6h12m", 22_320),
            ("try again in 2 hours", 7_200),
            ("resets in 1 day", 86_400),
            ("retry after 30s", 30),
        ] {
            assert_eq!(
                parse_retry_after_hint_from_text(text),
                Some(Duration::from_secs(seconds)),
                "{text}"
            );
        }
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
            ..RetryPolicy::default()
        };
        assert_eq!(policy.delay(3), Duration::from_secs(8));
        assert_eq!(policy.delay(9), stream::MAX_AGENT_RETRY_DELAY);
    }

    #[test]
    fn rate_limit_recovery_respects_retry_after_and_bounded_wait_cap() {
        assert_eq!(
            parse_retry_after_hint_from_text("HTTP 429 rate limit exceeded; Retry-After: 45"),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            parse_retry_after_hint_from_text("429 overloaded; retry-after-ms: 2500"),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(
            parse_retry_after_hint_from_text("Too many requests, try again in 1m 30s"),
            Some(Duration::from_secs(90))
        );

        let cfg = RateLimitRecoveryPolicy {
            enabled: true,
            max_retries: 5,
            initial_backoff_seconds: 5,
            max_backoff_seconds: 60,
            respect_retry_after: true,
            max_total_wait_seconds: 120,
            auto_continue_after_wait: true,
            never_fallback_to_metered: true,
        };
        let policy = RetryPolicy::from_rate_limit_policy(&cfg);
        assert_eq!(policy.delay(1), Duration::from_secs(5));
        assert_eq!(policy.delay(2), Duration::from_secs(10));
        // Retry-After is honored and clamped cleanly to max_delay.
        assert_eq!(
            policy.delay_with_hint(1, Some(Duration::from_secs(42))),
            Duration::from_secs(42)
        );
        assert_eq!(
            policy.delay_with_hint(1, Some(Duration::from_secs(500))),
            Duration::from_secs(60)
        );

        // Verify live Retry-After sleep + same-provider auto-continuation.
        let sleeps = Arc::new(Mutex::new(Vec::<Duration>::new()));
        let sleeps_cb = Arc::clone(&sleeps);
        let (agent, _) = scripted_agent(vec![
            assistant(
                "error",
                "",
                "provider request failed with status 429: Retry-After: 12",
            ),
            assistant("stop", "recovered on same provider", ""),
        ]);
        let report = run_prompt_with_sleep(&agent, "continue", &policy, None, move |d| {
            sleeps_cb.lock().expect("lock").push(d);
        })
        .expect("run");
        assert_eq!(report.retries, 1);
        assert!(!report.rate_limit_exhausted);
        assert_eq!(*sleeps.lock().expect("lock"), vec![Duration::from_secs(12)]);

        // Verify exhaustion sets rate_limit_exhausted without switching provider.
        let short_policy = RetryPolicy {
            enabled: true,
            max_retries: 2,
            base_delay: Duration::from_secs(10),
            max_delay: Duration::from_secs(10),
            respect_retry_after: true,
            max_total_wait: Some(Duration::from_secs(15)),
            auto_continue_after_wait: true,
            rate_limit_only_extended: true,
        };
        let (exhausted_agent, _) = scripted_agent(vec![
            assistant("error", "", "HTTP 429 rate limit Retry-After: 10"),
            assistant("error", "", "HTTP 429 rate limit Retry-After: 10"),
            assistant("error", "", "HTTP 429 rate limit Retry-After: 10"),
        ]);
        let ex_report =
            run_prompt_with_sleep(&exhausted_agent, "work", &short_policy, None, |_| {})
                .expect("run");
        assert!(ex_report.rate_limit_exhausted);
        assert_eq!(ex_report.retries, 2);
    }
}
