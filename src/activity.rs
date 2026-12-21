//! Unified live activity-state taxonomy for GoshCoder 2.3.3.
//!
//! Every engineering role (Executor, Advisor, Arbitrator, Decision Engine,
//! Context Summarizer, Mission Manager, Lifecycle, Background Jobs) reports its
//! true runtime activity through [`ActivityTracker`] rather than inferring
//! busyness from static profile bindings or generic "Responding" labels.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

/// Explicit, non-ambiguous activity states across the entire runtime.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivityState {
    #[default]
    Idle,
    Ready,
    StartingProvider,
    Connecting,
    WaitingForModel,
    ReceivingModelOutput,
    ExecutingTool,
    WaitingForTool,
    WaitingForBackgroundProcess,
    ConsultingAdvisor,
    WaitingForAdvisor,
    ReviewingRevisedSubmission,
    ConsultingArbitrator,
    WaitingForArbitration,
    SummarizingContext,
    RotatingContext,
    PersistingSession,
    RetryingProvider,
    RateLimited,
    WaitingForUserApproval,
    Paused,
    Cancelling,
    Failed,
    Completed,
}

impl ActivityState {
    /// Human-readable short label suitable for status bars and sidebar cards.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Ready => "Ready",
            Self::StartingProvider => "Starting provider",
            Self::Connecting => "Connecting",
            Self::WaitingForModel => "Waiting for model",
            Self::ReceivingModelOutput => "Receiving model output",
            Self::ExecutingTool => "Executing tool",
            Self::WaitingForTool => "Waiting for tool",
            Self::WaitingForBackgroundProcess => "Waiting for background process",
            Self::ConsultingAdvisor => "Consulting advisor",
            Self::WaitingForAdvisor => "Waiting for advisor",
            Self::ReviewingRevisedSubmission => "Reviewing revised submission",
            Self::ConsultingArbitrator => "Consulting arbitrator",
            Self::WaitingForArbitration => "Waiting for arbitration",
            Self::SummarizingContext => "Summarizing context",
            Self::RotatingContext => "Rotating context",
            Self::PersistingSession => "Persisting session",
            Self::RetryingProvider => "Retrying provider",
            Self::RateLimited => "Rate limited",
            Self::WaitingForUserApproval => "Waiting for user approval",
            Self::Paused => "Paused",
            Self::Cancelling => "Cancelling",
            Self::Failed => "Failed",
            Self::Completed => "Completed",
        }
    }

    /// Canonical kebab-case identifier used in status reports and snapshots.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Ready => "ready",
            Self::StartingProvider => "starting-provider",
            Self::Connecting => "connecting",
            Self::WaitingForModel => "waiting-for-model",
            Self::ReceivingModelOutput => "receiving-model-output",
            Self::ExecutingTool => "executing-tool",
            Self::WaitingForTool => "waiting-for-tool",
            Self::WaitingForBackgroundProcess => "waiting-for-background-process",
            Self::ConsultingAdvisor => "consulting-advisor",
            Self::WaitingForAdvisor => "waiting-for-advisor",
            Self::ReviewingRevisedSubmission => "reviewing-revised-submission",
            Self::ConsultingArbitrator => "consulting-arbitrator",
            Self::WaitingForArbitration => "waiting-for-arbitration",
            Self::SummarizingContext => "summarizing-context",
            Self::RotatingContext => "rotating-context",
            Self::PersistingSession => "persisting-session",
            Self::RetryingProvider => "retrying-provider",
            Self::RateLimited => "rate-limited",
            Self::WaitingForUserApproval => "waiting-for-user-approval",
            Self::Paused => "paused",
            Self::Cancelling => "cancelling",
            Self::Failed => "failed",
            Self::Completed => "completed",
        }
    }

    /// True when work is actively executing or waiting on an in-flight operation.
    pub const fn is_active(self) -> bool {
        !matches!(
            self,
            Self::Idle | Self::Ready | Self::Paused | Self::Failed | Self::Completed
        )
    }

    /// True specifically when waiting passively on a remote/external response,
    /// timer, approval, or background process rather than actively streaming
    /// output or running a foreground step.
    pub const fn is_waiting(self) -> bool {
        matches!(
            self,
            Self::StartingProvider
                | Self::Connecting
                | Self::WaitingForModel
                | Self::WaitingForTool
                | Self::WaitingForBackgroundProcess
                | Self::WaitingForAdvisor
                | Self::WaitingForArbitration
                | Self::RetryingProvider
                | Self::RateLimited
                | Self::WaitingForUserApproval
        )
    }
}

/// Distinct engineering roles represented in the live team roster.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum RoleId {
    #[default]
    Executor,
    Advisor,
    Arbitrator,
    Summarizer,
    MissionManager,
    Lifecycle,
    BackgroundJobs,
}

impl RoleId {
    pub const fn title(self) -> &'static str {
        match self {
            Self::Executor => "Coder",
            Self::Advisor => "Advisor",
            Self::Arbitrator => "Engineering Lead",
            Self::Summarizer => "Summarizer",
            Self::MissionManager => "Ralph",
            Self::Lifecycle => "Mission",
            Self::BackgroundJobs => "Background verification",
        }
    }
}

/// Live runtime activity record for one engineering role.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleActivity {
    pub state: ActivityState,
    /// Readable owner label (e.g. "Opus 5.5", "Gemini Neon", "Ember 1.1").
    pub owner: String,
    /// Concise live detail (e.g. "Executing verification", "Reviewing hardening").
    pub detail: String,
    /// Operation currently blocking progression, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocking_operation: Option<String>,
    /// Epoch milliseconds when the current activity state began.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    /// Epoch milliseconds when the last real provider/process event arrived.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_event_at_ms: Option<i64>,
    /// Last meaningful event description observed for this role.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_activity: String,
    /// Applicable timeout in seconds for the current operation, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
    /// Current retry attempt and max attempts `(attempt, max)`, if retrying.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_attempt: Option<(u32, u32)>,
    /// Epoch milliseconds when the next retry will fire, if waiting on backoff.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<i64>,
}

impl RoleActivity {
    pub fn elapsed_ms(&self, now_ms: i64) -> Option<u64> {
        self.started_at_ms
            .map(|s| now_ms.saturating_sub(s).max(0) as u64)
    }

    pub fn since_last_event_ms(&self, now_ms: i64) -> Option<u64> {
        self.last_event_at_ms
            .map(|t| now_ms.saturating_sub(t).max(0) as u64)
    }

    pub fn display_summary(&self) -> String {
        self.display_summary_at(now_ms())
    }

    pub fn display_summary_at(&self, now_ms: i64) -> String {
        if matches!(
            self.state,
            ActivityState::RateLimited | ActivityState::RetryingProvider
        ) && let Some(retry_at) = self.retry_at_ms
        {
            let rem_ms = retry_at.saturating_sub(now_ms).max(0) as u64;
            let rem_secs = rem_ms.div_ceil(1_000);
            let prefix = if self.state == ActivityState::RateLimited {
                "Rate limited"
            } else {
                "Retrying"
            };
            if let Some((attempt, max)) = self.retry_attempt {
                return if rem_secs == 0 {
                    format!("{prefix} · retry {attempt}/{max} now")
                } else {
                    format!(
                        "{prefix} · retry {attempt}/{max} in {}",
                        format_elapsed_ms(rem_secs * 1_000)
                    )
                };
            }
            return if rem_secs == 0 {
                format!("{prefix} · retrying now")
            } else {
                format!(
                    "{prefix} · retry in {}",
                    format_elapsed_ms(rem_secs * 1_000)
                )
            };
        }
        if !self.detail.trim().is_empty() {
            self.detail.trim().to_owned()
        } else {
            self.state.label().to_owned()
        }
    }
}

/// Snapshot of live activity across all engineering roles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ActivitySnapshot {
    pub roles: BTreeMap<RoleId, RoleActivity>,
    /// The highest-priority active operation currently governing foreground status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_role: Option<RoleId>,
    /// Last meaningful activity observed across any role.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_meaningful_activity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_event_at_ms: Option<i64>,
}

impl ActivitySnapshot {
    pub fn role(&self, id: RoleId) -> Option<&RoleActivity> {
        self.roles.get(&id)
    }

    /// Returns the most urgent active role (prioritizing cancellation, user
    /// approval, rate-limiting/retrying, arbitration, advisor, summarizer,
    /// context rotation, background wait, then executor).
    pub fn focal_active(&self) -> Option<(RoleId, &RoleActivity)> {
        let priority = [
            RoleId::Lifecycle,
            RoleId::Arbitrator,
            RoleId::Advisor,
            RoleId::Summarizer,
            RoleId::BackgroundJobs,
            RoleId::Executor,
            RoleId::MissionManager,
        ];
        // First pass: cancelling / approval / retrying / rate-limited anywhere.
        for role in priority {
            if let Some(act) = self.roles.get(&role)
                && matches!(
                    act.state,
                    ActivityState::Cancelling
                        | ActivityState::WaitingForUserApproval
                        | ActivityState::RetryingProvider
                        | ActivityState::RateLimited
                )
            {
                return Some((role, act));
            }
        }
        // Second pass: active specialist/orchestration roles before executor.
        for role in priority {
            if let Some(act) = self.roles.get(&role)
                && act.state.is_active()
            {
                return Some((role, act));
            }
        }
        None
    }

    /// Whether any engineering role is currently in an active or waiting state.
    pub fn any_active(&self) -> bool {
        self.roles.values().any(|r| r.state.is_active())
    }
}

/// Low-contention shared tracker updated by runtime threads and read by UI / CLI.
#[derive(Clone, Debug)]
pub struct ActivityTracker {
    inner: Arc<Mutex<ActivitySnapshot>>,
    revision: Arc<AtomicU64>,
}

impl Default for ActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityTracker {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ActivitySnapshot::default())),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Cheap monotonic revision counter for avoiding unnecessary clones/redraws.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> ActivitySnapshot {
        lock(&self.inner).clone()
    }

    /// Transitions a role into a new state, preserving `started_at_ms` when
    /// staying in the same active state unless `reset_timer` is requested.
    pub fn set_role(
        &self,
        role: RoleId,
        state: ActivityState,
        owner: impl Into<String>,
        detail: impl Into<String>,
        blocking_operation: Option<String>,
        timeout_seconds: Option<u64>,
    ) {
        let now = now_ms();
        let owner = owner.into();
        let detail = detail.into();
        let mut guard = lock(&self.inner);
        let entry = guard.roles.entry(role).or_default();
        let state_changed = entry.state != state;
        entry.state = state;
        if !matches!(
            state,
            ActivityState::RateLimited | ActivityState::RetryingProvider
        ) {
            // The wait is over: the role no longer stands out for it.
            entry.retry_attempt = None;
            entry.retry_at_ms = None;
        }
        if !owner.is_empty() {
            entry.owner = owner;
        }
        entry.detail = detail.clone();
        entry.blocking_operation = blocking_operation;
        entry.timeout_seconds = timeout_seconds;
        if state.is_active() {
            if state_changed || entry.started_at_ms.is_none() {
                entry.started_at_ms = Some(now);
            }
        } else {
            entry.started_at_ms = None;
            entry.retry_attempt = None;
            entry.retry_at_ms = None;
            entry.blocking_operation = None;
            entry.timeout_seconds = None;
        }
        entry.last_event_at_ms = Some(now);
        let summary = if detail.is_empty() {
            format!("{}: {}", role.title(), state.label())
        } else {
            format!("{}: {}", role.title(), detail)
        };
        entry.last_activity = summary.clone();
        guard.last_event_at_ms = Some(now);
        if state.is_active()
            || matches!(
                state,
                ActivityState::Completed | ActivityState::Failed | ActivityState::Paused
            )
        {
            guard.last_meaningful_activity = summary;
        }
        if state.is_active() {
            guard.primary_role = Some(role);
        } else if guard.primary_role == Some(role) {
            guard.primary_role = guard.focal_active().map(|(r, _)| r);
        }
        drop(guard);
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// Records retry / rate-limit wait metadata for a role without losing its owner.
    pub fn set_retry(
        &self,
        role: RoleId,
        rate_limited: bool,
        attempt: u32,
        max_attempts: u32,
        retry_at_ms: i64,
        detail: impl Into<String>,
    ) {
        let now = now_ms();
        let detail = detail.into();
        let state = if rate_limited {
            ActivityState::RateLimited
        } else {
            ActivityState::RetryingProvider
        };
        let mut guard = lock(&self.inner);
        let entry = guard.roles.entry(role).or_default();
        if entry.state != state || entry.started_at_ms.is_none() {
            entry.started_at_ms = Some(now);
        }
        entry.state = state;
        entry.detail = detail.clone();
        entry.blocking_operation = Some(detail.clone());
        entry.retry_attempt = Some((attempt, max_attempts));
        entry.retry_at_ms = Some(retry_at_ms);
        entry.last_event_at_ms = Some(now);
        let summary = format!("{}: {detail}", role.title());
        entry.last_activity = summary.clone();
        guard.last_event_at_ms = Some(now);
        guard.last_meaningful_activity = summary;
        guard.primary_role = Some(role);
        drop(guard);
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// Touches `last_event_at_ms` and optional detail when real streaming output
    /// or process activity arrives (never called speculatively).
    pub fn touch_event(&self, role: RoleId, detail: Option<&str>) {
        let now = now_ms();
        let mut guard = lock(&self.inner);
        let entry = guard.roles.entry(role).or_default();
        entry.last_event_at_ms = Some(now);
        if let Some(d) = detail
            && !d.trim().is_empty()
        {
            entry.detail = d.trim().to_owned();
            entry.last_activity = format!("{}: {}", role.title(), d.trim());
            guard.last_meaningful_activity = entry.last_activity.clone();
        }
        guard.last_event_at_ms = Some(now);
        drop(guard);
        self.revision.fetch_add(1, Ordering::Release);
    }

    /// Marks a role back to Idle (or Ready for Executor) cleanly.
    pub fn clear_role(
        &self,
        role: RoleId,
        settled_state: ActivityState,
        detail: impl Into<String>,
    ) {
        self.set_role(role, settled_state, "", detail, None, None);
    }
}

/// Formats an elapsed duration compactly matching the Engineering Team sidebar
/// style: `13s`, `2m 14s`, `1h 05m`.
pub fn format_elapsed_ms(elapsed_ms: u64) -> String {
    let total_secs = elapsed_ms / 1_000;
    let hours = total_secs / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else if mins > 0 {
        format!("{mins}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Formats how long ago an event was received (`just now`, `5s ago`, `2m 10s ago`).
pub fn format_age_ms(age_ms: u64) -> String {
    if age_ms < 2_000 {
        "just now".to_owned()
    } else {
        format!("{} ago", format_elapsed_ms(age_ms))
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_activity_states_have_distinct_canonical_names_and_wait_classification() {
        let all = [
            ActivityState::Idle,
            ActivityState::Ready,
            ActivityState::StartingProvider,
            ActivityState::Connecting,
            ActivityState::WaitingForModel,
            ActivityState::ReceivingModelOutput,
            ActivityState::ExecutingTool,
            ActivityState::WaitingForTool,
            ActivityState::WaitingForBackgroundProcess,
            ActivityState::ConsultingAdvisor,
            ActivityState::WaitingForAdvisor,
            ActivityState::ReviewingRevisedSubmission,
            ActivityState::ConsultingArbitrator,
            ActivityState::WaitingForArbitration,
            ActivityState::SummarizingContext,
            ActivityState::RotatingContext,
            ActivityState::PersistingSession,
            ActivityState::RetryingProvider,
            ActivityState::RateLimited,
            ActivityState::WaitingForUserApproval,
            ActivityState::Paused,
            ActivityState::Cancelling,
            ActivityState::Failed,
            ActivityState::Completed,
        ];
        assert_eq!(all.len(), 24);
        let unique: std::collections::BTreeSet<&str> = all.iter().map(|s| s.as_str()).collect();
        assert_eq!(unique.len(), 24);
        assert!(!ActivityState::Idle.is_active());
        assert!(!ActivityState::Ready.is_active());
        assert!(!ActivityState::Paused.is_active());
        assert!(ActivityState::WaitingForModel.is_waiting());
        assert!(!ActivityState::ReceivingModelOutput.is_waiting());
        assert!(ActivityState::WaitingForBackgroundProcess.is_waiting());
        assert!(!ActivityState::ExecutingTool.is_waiting());
    }

    #[test]
    fn tracker_tracks_independent_roles_and_prioritizes_active_operations() {
        let tracker = ActivityTracker::new();
        assert_eq!(tracker.revision(), 0);
        tracker.set_role(
            RoleId::Executor,
            ActivityState::ExecutingTool,
            "Opus 5.5",
            "Executing verification",
            None,
            Some(120),
        );
        tracker.set_role(
            RoleId::Advisor,
            ActivityState::WaitingForAdvisor,
            "Gemini Neon",
            "Reviewing hardening",
            Some("Mandatory hardening review".to_owned()),
            Some(180),
        );
        assert!(tracker.revision() >= 2);
        let snap = tracker.snapshot();
        assert_eq!(snap.focal_active().map(|(r, _)| r), Some(RoleId::Advisor));
        assert!(snap.any_active());

        tracker.clear_role(RoleId::Advisor, ActivityState::Idle, "Standby");
        let snap2 = tracker.snapshot();
        assert_eq!(snap2.focal_active().map(|(r, _)| r), Some(RoleId::Executor));
    }

    #[test]
    fn elapsed_formatting_matches_sidebar_style() {
        assert_eq!(format_elapsed_ms(0), "0s");
        assert_eq!(format_elapsed_ms(13_400), "13s");
        assert_eq!(format_elapsed_ms(134_000), "2m 14s");
        assert_eq!(format_elapsed_ms(726_000), "12m 06s");
        assert_eq!(format_elapsed_ms(3_900_000), "1h 05m");
    }
}
