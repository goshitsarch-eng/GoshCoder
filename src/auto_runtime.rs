//! Live session runtime for GoshCoder Auto Mode.
//!
//! Coordinates the structured Jev [`DecisionEngine`], independent
//! [`SummarizerService`], persistent [`PersistedAutoState`], and transactional
//! model/session switching across GoshCoder's existing [`SessionRuntime`],
//! [`AdvisorRuntime`], [`RalphRuntime`], and [`agents::Bridge`].
//!
//! Design guarantees:
//! - **Zero overhead when Manual:** [`AutoRuntime::is_active`] checks a single
//!   relaxed atomic mode flag before touching locks, files, or HTTP.
//! - **Exclusive transactional switching:** a non-blocking `try_lock` mutex
//!   prevents concurrent transitions or duplicate execution.
//! - **Strict preservation of authoritative state:** switching profiles or
//!   rotating sessions never resets usage budgets, Ralph iterations, or
//!   unresolved advisory objections, and never deletes archived session files.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::json;

use crate::{
    activity::{ActivityState, ActivityTracker, RoleId},
    advisor::{self, Redactor, Scope},
    advisor_runtime::AdvisorRuntime,
    agent::{AssistantResponder, CancellationToken},
    agents,
    auto_config::{
        AutoSettings, AutoStore, ContextStrategy, EngineeringProfile, OperatingMode,
        PortableAutoBundle, ProfileRole, RiskLevel, RoleTarget, TaskCategory, ValidationIssue,
        validate_settings,
    },
    auto_lifecycle::{
        AUDIT_RESULT_TOOL_NAME, AdvisorAuditApproval, ArchivedAuditAttempt, ArchivedSessionRecord,
        AuditCompletionStatus, AuditEvaluationContext, AuditResultRecord, AuditResultSubmission,
        CUSTOM_TYPE, ClassificationInput, ContinuationAction, DecisionAuthority,
        DecisionHistoryEntry, DecisionTrigger, HARDENING_RESOLUTION_TOOL_NAME,
        HardeningResolutionSubmission, LifecyclePhase, LiveAccountingSnapshot, LiveRoleStatus,
        LiveSessionSnapshot, MAX_AUDIT_CLARIFICATION_ATTEMPTS, NextAuditSchedule,
        OrchestrationPlan, OverrideStatus, PendingStageDispatch, PendingTransition,
        PersistedAutoState, ProfileDriftReport, RalphLifecycleStatus, RecoveryOutcome,
        RoleAssignmentDiff, RuntimeConsistencyIssue, RuntimeConsistencyReport, StageLifecycleState,
        TransitionStage, TransitionTransaction, UserProfileOverrideState,
        audit_result_tool_parameters, build_deterministic_audit_hardening_plan,
        build_deterministic_hardening_complete_plan, build_deterministic_stage1_to_stage2_plan,
        check_budget, check_decision_gate, check_total_budget, classify_and_plan_checkpoint,
        classify_and_plan_initial, compute_next_audit_schedule, evaluate_hardening_acceptance,
        explain_history_entry, extract_fenced_audit_result, extract_fenced_hardening_resolution,
        format_active_session_label, hardening_resolution_tool_parameters,
        is_periodic_audit_due_with_context, load_workspace_state_with_fallback,
        remove_live_session_snapshot, save_live_session_snapshot, save_workspace_state,
        substantive_changed_code_files_since, validate_audit_result_submission,
        validate_profile_phase_compatibility,
    },
    background::BackgroundJobManager,
    catalog::Catalog,
    compaction,
    decision::{
        Answer, DecisionBackend, DecisionEngine, DecisionRequest, HttpJevBackend, NoulCriteria,
        Question,
    },
    llm,
    ralph::{self, LoopStatus},
    ralph_runtime::RalphRuntime,
    session::{SessionCustomRecorder, SessionNoticeSender, SessionRuntime},
    stream,
    summarizer::{
        AuthoritativeRalph, AuthoritativeState, HandoverV1, SummarizerService,
        audit_result_contract_instructions, build_audit_clarification_prompt,
        build_audit_stage1_prompt, build_audit_stage2_prompt_with_evidence,
        build_hardening_kickoff_prompt,
    },
};

/// Notice kind emitted by Auto Mode in the session transcript.
pub const NOTICE_KIND: &str = "Auto";

/// Outcome of validating the structured audit result after an audit turn completes.
#[derive(Clone, Debug)]
pub enum AuditIngestionOutcome {
    /// A valid structured audit result is recorded and ready for mandatory advisor
    /// review (if configured) and deterministic checkpoint evaluation.
    Validated(Box<AuditResultRecord>),
    /// The executor produced only narrative prose or an invalid payload, and a
    /// bounded clarification attempt remains.
    NeedsClarification {
        prompt: String,
        attempt: u32,
        errors: Vec<String>,
    },
    /// Clarification attempts were exhausted, the audit was interrupted, or the
    /// executor explicitly reported an incomplete audit; pause safely (NEVER clean).
    PauseUnavailable {
        status: AuditCompletionStatus,
        reason: String,
    },
}

/// Source triggering the unified authoritative lifecycle reconciler.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReconcileSource {
    PostTurn { turn_failed: bool },
    Resume,
    ManualAuditSubmission,
    ApprovalCommitted,
    ProfileReapplied,
    BackgroundJobCompleted,
    ContextRotated,
    StartupRecovery,
}

/// Unified authoritative outcome returned by [`AutoRuntime::reconcile_lifecycle`].
#[derive(Clone, Debug, Default)]
pub struct ReconcileOutcome {
    pub rotated: bool,
    pub transitioned: bool,
    pub transitioned_to_implementation: bool,
    pub notices: Vec<String>,
    pub follow_up_prompt: Option<String>,
    /// Durable dispatch identifier to mark dispatched once execution starts.
    pub dispatch_id: Option<String>,
    pub waiting_for_background: bool,
    pub awaiting_user_approval: bool,
    pub paused: bool,
    pub stage_state: StageLifecycleState,
    pub summary: String,
}

/// Result of resuming Auto Mode with live session/advisor/Ralph context.
#[derive(Clone, Debug)]
pub struct ResumeOutcome {
    pub message: String,
    pub continuation: ContinuationAction,
    pub transitioned_to_implementation: bool,
    pub dispatch_id: Option<String>,
    pub notices: Vec<String>,
}

/// Result of safely validating and reapplying a configured engineering profile
/// onto an existing active or paused mission.
#[derive(Clone, Debug)]
pub struct ProfileReapplyOutcome {
    pub profile_name: String,
    pub previous_executor: String,
    pub new_executor: String,
    pub effective_thinking: String,
    pub restarted_independent_audit: bool,
    pub archived_session_id: Option<String>,
    pub follow_up_prompt: Option<String>,
    pub message: String,
}

/// Snapshot of Auto Mode status for sidebar rendering, `/auto status`, and panels.
#[derive(Clone, Debug)]
pub struct AutoOverview {
    pub settings: AutoSettings,
    pub mode: OperatingMode,
    pub mode_source: String,
    pub phase: LifecyclePhase,
    pub paused: bool,
    pub pause_reason: Option<String>,
    pub active_profile: String,
    pub current_category: Option<String>,
    pub current_complexity: Option<u8>,
    pub active_executor: String,
    pub active_advisor: String,
    pub active_arbitrator: String,
    pub ralph_summary: String,
    pub decision_engine: String,
    pub summarizer: String,
    pub last_decision: Option<DecisionHistoryEntry>,
    pub pending_transition: Option<PendingTransition>,
    pub context_rotations: u32,
    pub audits_completed: u32,
    pub audit_attempts: u32,
    pub audit_restarts: u32,
    pub open_audit_findings: usize,
    pub blocking_audit_findings: usize,
    pub suspected_audit_findings: usize,
    pub active_audit_status: Option<String>,
    pub stage_state: StageLifecycleState,
    pub unmet_prerequisite: Option<String>,
    pub audit_advisor_approval_summary: Option<String>,
    pub completed_stage1_recovery_notice: Option<String>,
    pub completed_stage2_recovery_notice: Option<String>,
    pub ralph_status: RalphLifecycleStatus,
    pub inconsistent_audit_notice: Option<String>,
    pub paused_verified_hardening_notice: Option<String>,
    pub hardening_cycles: u32,
    pub hardening_continuation_turns: u32,
    pub hardening_resolution_submitted: bool,
    pub hardening_advisor_reviewed: bool,
    pub escalations: u32,
    pub decisions_task: u32,
    pub decisions_session: u32,
    pub summarizations_task: u32,
    pub total_metered_cost_usd: f64,
    pub executor_cost_usd: f64,
    pub advisor_cost_usd: f64,
    pub arbitrator_cost_usd: f64,
    pub audits_cost_usd: f64,
    pub specialist_cost_usd: f64,
    pub decision_cost_usd: f64,
    pub summarizer_cost_usd: f64,
    pub executor_is_subscription: bool,
    pub advisor_is_subscription: bool,
    pub arbitrator_is_subscription: bool,
    pub active_background_jobs: usize,
    pub completed_background_jobs: usize,
    pub next_checkpoint: String,
    pub user_override_profile: Option<String>,
    pub user_override_phase: Option<LifecyclePhase>,
    pub override_state: Option<UserProfileOverrideState>,
    pub archived_sessions_count: usize,
    pub by_model: BTreeMap<String, crate::summarizer::ModelUsageCounter>,
    pub has_unknown_metered_costs: bool,
    pub profile_drift: ProfileDriftReport,
    pub next_audit_schedule: NextAuditSchedule,
    pub git_state: crate::git_auto::GitAutomationState,
    pub active_failover: Option<crate::failover::ActiveFailoverState>,
    pub provider_availability: crate::failover::ProviderAvailabilityTracker,
    pub pending_config_activation: Option<crate::presets::PendingConfigActivation>,
}

/// Connectivity test report returned by `/auto test`.
#[derive(Clone, Debug)]
pub struct ConnectionTestReport {
    pub decision_ok: bool,
    pub decision_summary: String,
    pub summarizer_checked: bool,
    pub summarizer_ok: bool,
    pub summarizer_summary: String,
    pub validation_issues: Vec<ValidationIssue>,
}

/// Result of handling a user prompt before submitting to the executor.
#[derive(Clone, Debug)]
pub enum PromptHookResult {
    /// Proceed immediately with user prompt (Manual mode, continuation, or applied Full Auto plan).
    Proceed {
        applied_plan: Option<OrchestrationPlan>,
        notices: Vec<String>,
    },
    /// Assisted Auto staged a consequential plan waiting for user approval (`/auto approve` / `/auto resume` / `/auto reject`).
    AwaitingApproval {
        plan: OrchestrationPlan,
        summary: String,
    },
    /// Auto Mode paused because policy or low-confidence/budget gate blocked automatic execution.
    Paused {
        reason: String,
        plan: Option<OrchestrationPlan>,
    },
}

/// Shadow evaluation result for one historical user prompt.
#[derive(Clone, Debug)]
pub struct ShadowEvalItem {
    pub index: usize,
    pub prompt_preview: String,
    pub plan: OrchestrationPlan,
}

type CachedEngine = Arc<Mutex<Option<(String, Arc<DecisionEngine>)>>>;

/// Tracks the last-synced AdvisorRuntime session totals so Auto Mode adds only
/// newly incurred advisor/arbitrator calls, tokens, and metered cost to
/// `PersistedAutoState.budgets`.
#[derive(Clone, Debug, Default)]
struct AdvisorSyncWatermark {
    session_id: String,
    advisor_calls: u32,
    advisor_in: u64,
    advisor_out: u64,
    advisor_cost_usd: f64,
    arbitrator_calls: u32,
    arbitrator_in: u64,
    arbitrator_out: u64,
    arbitrator_cost_usd: f64,
}

/// RAII guard that always clears `active_cancel` when a fallible operation returns.
struct CancelGuard<'a> {
    slot: &'a Mutex<Option<CancellationToken>>,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        *lock(self.slot) = None;
    }
}

/// Session-owned Auto Mode runtime.
#[derive(Clone)]
pub struct AutoRuntime {
    agent_dir: PathBuf,
    workspace_root: PathBuf,
    catalog: Catalog,
    responder: AssistantResponder,
    notices: SessionNoticeSender,
    recorder: SessionCustomRecorder,
    activity: ActivityTracker,
    background: BackgroundJobManager,
    started_at_ms: i64,
    /// Optional CLI `-auto=...` override preserved across `/trust` reloads.
    cli_mode_override: Option<OperatingMode>,
    /// Source of the effective mode (`cli-override`, `session-override`, `project-config`, `global-config`).
    mode_source: Arc<Mutex<String>>,
    /// Fast-path atomic encoding of `OperatingMode` (0=Manual, 1=Assisted, 2=Full).
    mode_atomic: Arc<AtomicU8>,
    store: Arc<Mutex<AutoStore>>,
    state: Arc<Mutex<PersistedAutoState>>,
    /// Optional injected backend for deterministic unit/integration tests.
    backend_override: Arc<Mutex<Option<Arc<dyn DecisionBackend>>>>,
    /// Cached decision engine rebuilt when decision settings change.
    engine: CachedEngine,
    /// Exclusive lock preventing simultaneous overlapping transitions.
    transition_lock: Arc<Mutex<()>>,
    /// Active cancellation token for in-flight classification/summarization/transition.
    active_cancel: Arc<Mutex<Option<CancellationToken>>>,
    /// Monotonic sequence number ensuring unique `tx_id`s within the same millisecond.
    tx_seq: Arc<AtomicU64>,
    /// Watermark preventing duplicate accounting of AdvisorRuntime session totals.
    advisor_sync_watermark: Arc<Mutex<AdvisorSyncWatermark>>,
    /// Short-TTL cache for `.ralph/` summary reads so 30 FPS sidebar frames avoid disk I/O.
    ralph_summary_cache: Arc<Mutex<(i64, String)>>,
    /// Test-only fault injection point for verifying transactional rollback at every stage.
    #[cfg(test)]
    inject_tx_failure: Arc<Mutex<Option<(TransitionStage, String)>>>,
}

impl AutoRuntime {
    /// Creates a new `AutoRuntime` for a workspace, loading two-layer settings
    /// and recovering any interrupted transition deterministically.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        agent_dir: PathBuf,
        workspace_root: PathBuf,
        project_trusted: bool,
        catalog: Catalog,
        responder: AssistantResponder,
        notices: SessionNoticeSender,
        recorder: SessionCustomRecorder,
        mode_override: Option<OperatingMode>,
    ) -> Self {
        let legacy_cwd = workspace_root.clone();
        Self::new_with_tracking(
            agent_dir,
            workspace_root,
            legacy_cwd,
            project_trusted,
            catalog,
            responder,
            notices,
            recorder,
            mode_override,
            ActivityTracker::new(),
            BackgroundJobManager::new(),
        )
    }

    /// Creates a new `AutoRuntime` wired to the session's shared [`ActivityTracker`]
    /// and [`BackgroundJobManager`], with legacy `cwd` fallback when upgrading from
    /// 2.3.2 subdirectory invocations.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_tracking(
        agent_dir: PathBuf,
        workspace_root: PathBuf,
        legacy_cwd: PathBuf,
        project_trusted: bool,
        catalog: Catalog,
        responder: AssistantResponder,
        notices: SessionNoticeSender,
        recorder: SessionCustomRecorder,
        mode_override: Option<OperatingMode>,
        activity: ActivityTracker,
        background: BackgroundJobManager,
    ) -> Self {
        let store = AutoStore::load(&agent_dir, Some(&workspace_root), project_trusted);
        for warning in store.warnings() {
            notices.push(NOTICE_KIND, warning.clone());
        }
        let mut settings = store.settings();
        let initial_source = if let Some(m) = mode_override {
            settings.mode = m;
            "cli-override".to_owned()
        } else if project_trusted && store.project_keys().contains("mode") {
            "project-config".to_owned()
        } else {
            "global-config".to_owned()
        };
        let (mut state, load_warning) =
            load_workspace_state_with_fallback(&agent_dir, &workspace_root, &legacy_cwd);
        if let Some(warn) = load_warning {
            notices.push(NOTICE_KIND, warn);
        }
        let recovery = state.recover_interrupted_transition();
        let mut dirty = false;
        if recovery != RecoveryOutcome::Clean {
            notices.push(NOTICE_KIND, format!("Recovery: {recovery}"));
            dirty = true;
        }
        if !state.background_jobs.is_empty() {
            background.restore_records(&state.background_jobs);
            let reconciled = background.list();
            if reconciled != state.background_jobs {
                state.background_jobs = reconciled;
                dirty = true;
            }
        }
        if dirty {
            let _ = save_workspace_state(&agent_dir, &workspace_root, &state);
        }
        let restored_wm = AdvisorSyncWatermark {
            session_id: state
                .advisor_sync_watermark_session
                .clone()
                .unwrap_or_default(),
            advisor_calls: state.advisor_sync_watermark_consultations,
            advisor_in: state.advisor_sync_watermark_in_tokens,
            advisor_out: state.advisor_sync_watermark_out_tokens,
            advisor_cost_usd: state.advisor_sync_watermark_cost_usd,
            arbitrator_calls: state.advisor_sync_watermark_arbitrations,
            arbitrator_in: state.arbitrator_sync_watermark_in_tokens,
            arbitrator_out: state.arbitrator_sync_watermark_out_tokens,
            arbitrator_cost_usd: state.arbitrator_sync_watermark_cost_usd,
        };

        let mode_code = encode_mode(settings.mode);
        Self {
            agent_dir,
            workspace_root,
            catalog,
            responder,
            notices,
            recorder,
            activity,
            background,
            started_at_ms: now_millis(),
            cli_mode_override: mode_override,
            mode_source: Arc::new(Mutex::new(initial_source)),
            mode_atomic: Arc::new(AtomicU8::new(mode_code)),
            store: Arc::new(Mutex::new(store)),
            state: Arc::new(Mutex::new(state)),
            backend_override: Arc::new(Mutex::new(None)),
            engine: Arc::new(Mutex::new(None)),
            transition_lock: Arc::new(Mutex::new(())),
            active_cancel: Arc::new(Mutex::new(None)),
            tx_seq: Arc::new(AtomicU64::new(1)),
            advisor_sync_watermark: Arc::new(Mutex::new(restored_wm)),
            ralph_summary_cache: Arc::new(Mutex::new((0, String::new()))),
            #[cfg(test)]
            inject_tx_failure: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    pub fn set_tx_failure_injection(&self, target: Option<(TransitionStage, String)>) {
        *lock(&self.inject_tx_failure) = target;
    }

    #[cfg(test)]
    fn check_tx_failure_injection(&self, stage: TransitionStage) -> Result<(), String> {
        let mut slot = lock(&self.inject_tx_failure);
        if let Some((target_stage, _)) = slot.as_ref()
            && *target_stage == stage
        {
            let (_, msg) = slot.take().expect("just checked");
            return Err(msg);
        }
        Ok(())
    }

    #[cfg(not(test))]
    #[inline]
    fn check_tx_failure_injection(&self, _stage: TransitionStage) -> Result<(), String> {
        Ok(())
    }

    /// Ultra-fast check: false in Manual Mode (zero locks, zero allocations).
    #[inline]
    pub fn is_active(&self) -> bool {
        self.mode_atomic.load(Ordering::Acquire) != 0
    }

    #[inline]
    pub fn mode(&self) -> OperatingMode {
        decode_mode(self.mode_atomic.load(Ordering::Acquire))
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub fn catalog_arc(&self) -> Arc<Catalog> {
        Arc::new(self.catalog.clone())
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    pub fn activity(&self) -> &ActivityTracker {
        &self.activity
    }

    pub fn background(&self) -> &BackgroundJobManager {
        &self.background
    }

    pub fn mode_source(&self) -> String {
        lock(&self.mode_source).clone()
    }

    pub fn invalidate_ralph_cache(&self) {
        lock(&self.ralph_summary_cache).0 = 0;
    }

    /// Persists the current [`BackgroundJobManager`] records into workspace state
    /// so surviving jobs are never lost or duplicated across restarts.
    pub fn persist_background_jobs(&self) {
        let jobs = self.background.list();
        let mut st = lock(&self.state);
        if st.background_jobs != jobs {
            st.background_jobs = jobs;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
    }

    /// Returns a recovery notice if workspace state was paused by 2.3.2 purely
    /// on low Jev confidence after all blocking hardening findings were closed.
    pub fn paused_verified_hardening_recovery_notice(&self) -> Option<String> {
        lock(&self.state).detect_paused_verified_hardening_recovery()
    }

    /// Returns a recovery notice if workspace state has a completed Stage 1
    /// structured audit awaiting deterministic progression to Stage 2.
    pub fn completed_stage1_recovery_notice(&self) -> Option<String> {
        lock(&self.state).detect_completed_stage1_recovery()
    }

    /// Returns a recovery notice if workspace state has a completed Stage 2
    /// structured audit awaiting deterministic transition.
    pub fn completed_stage2_recovery_notice(&self) -> Option<String> {
        lock(&self.state).detect_completed_stage2_recovery()
    }

    /// Returns a recovery notice if persisted state has an incompatible
    /// `(phase, active_profile)` pairing (such as Hardening running under `audit`)
    /// or an unapplied pending user profile override.
    pub fn mismatched_profile_phase_recovery_notice(&self) -> Option<String> {
        let settings = self.settings();
        lock(&self.state).detect_mismatched_profile_phase_recovery(&settings)
    }

    /// Evaluates full runtime/lifecycle consistency across phase, profile,
    /// live executor, advisor/arbitrator bindings, effective permissions,
    /// context ownership, and pending overrides before dispatching work.
    pub fn check_runtime_consistency(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
    ) -> RuntimeConsistencyReport {
        let settings = self.settings();
        let st = lock(&self.state).clone();
        let mut issues = Vec::new();
        let effective_phase = match (st.phase, st.pre_pause_phase) {
            (LifecyclePhase::Paused | LifecyclePhase::Blocked, Some(prev)) => prev,
            (p, _) => p,
        };
        if !matches!(
            effective_phase,
            LifecyclePhase::Idle | LifecyclePhase::Completed | LifecyclePhase::Cancelled
        ) && !st.active_profile.is_empty()
        {
            match settings.profiles.get(&st.active_profile) {
                Some(prof) => {
                    if let Err(err) =
                        validate_profile_phase_compatibility(effective_phase, prof, &settings)
                    {
                        issues.push(RuntimeConsistencyIssue {
                            code: "incompatible-profile-phase".to_owned(),
                            message: err,
                            requires_reconciliation: true,
                        });
                    }
                    // Check live executor, advisor & arbitrator bindings.
                    let drift = self.detect_profile_drift(session, advisor);
                    for diff in drift.diffs {
                        issues.push(RuntimeConsistencyIssue {
                            code: format!("stale-{}-binding", diff.role.to_ascii_lowercase()),
                            message: format!(
                                "{} binding mismatch: configured {}, effective {}",
                                diff.role, diff.configured, diff.effective
                            ),
                            requires_reconciliation: true,
                        });
                    }
                }
                None => {
                    issues.push(RuntimeConsistencyIssue {
                        code: "missing-active-profile".to_owned(),
                        message: format!(
                            "active profile {:?} is not defined in Auto Mode configuration",
                            st.active_profile
                        ),
                        requires_reconciliation: true,
                    });
                }
            }
            if let Some(ref ctx_prof) = st.active_context_profile
                && !ctx_prof.is_empty()
                && ctx_prof != &st.active_profile
            {
                issues.push(RuntimeConsistencyIssue {
                    code: "stale-context-ownership".to_owned(),
                    message: format!(
                        "active session context belongs to previous profile `{ctx_prof}` rather than committed profile `{}`",
                        st.active_profile
                    ),
                    requires_reconciliation: true,
                });
            }
            if let Some(bridge) = agents::bridge() {
                let model = session.agent().state().model;
                if agents::is_agent_api(&model.api) {
                    let expects_audit_ro = effective_phase.is_audit()
                        && agents::audit_read_only_enforcement(&model.provider)
                            .uses_read_only_permission();
                    let actual_ro = bridge.is_audit_read_only();
                    if expects_audit_ro && !actual_ro {
                        issues.push(RuntimeConsistencyIssue {
                            code: "permission-mismatch-audit".to_owned(),
                            message: format!(
                                "Independent Audit phase requires read-only enforcement on {}, but audit_read_only is inactive",
                                model.provider
                            ),
                            requires_reconciliation: true,
                        });
                    } else if !effective_phase.is_audit() && actual_ro {
                        issues.push(RuntimeConsistencyIssue {
                            code: "permission-mismatch-non-audit".to_owned(),
                            message: format!(
                                "Non-audit phase {} still has obsolete read-only audit restriction active",
                                effective_phase.title()
                            ),
                            requires_reconciliation: true,
                        });
                    }
                }
            }
        }
        if st.has_pending_override_to_apply()
            && let Some(ov) = st.effective_override_state()
        {
            issues.push(RuntimeConsistencyIssue {
                code: "pending-override".to_owned(),
                message: format!(
                    "pending override (profile={}, phase={}, status={}) has not yet been applied",
                    ov.requested_profile.as_deref().unwrap_or("auto"),
                    ov.requested_phase.map_or("auto", LifecyclePhase::as_str),
                    ov.status.as_str()
                ),
                requires_reconciliation: true,
            });
        }
        if st.has_unverified_legacy_hardening_advisor_flag() {
            issues.push(RuntimeConsistencyIssue {
                code: "unverified-hardening-advisor-flag".to_owned(),
                message: "legacy pre-implementation hardening advisor marker set without a bound post-fix approval".to_owned(),
                requires_reconciliation: true,
            });
        }
        RuntimeConsistencyReport {
            phase: st.phase,
            active_profile: st.active_profile,
            issues,
        }
    }

    /// Clears `RoleId::Lifecycle` out of `WaitingForUserApproval` whenever no
    /// pending transition awaits approval, preventing the bottom activity bar
    /// from remaining stuck on a consumed/superseded/rejected approval prompt.
    fn clear_pending_approval_activity(&self, summary: &str) {
        if self
            .activity
            .snapshot()
            .role(RoleId::Lifecycle)
            .is_some_and(|r| r.state == ActivityState::WaitingForUserApproval)
        {
            self.activity
                .clear_role(RoleId::Lifecycle, ActivityState::Idle, summary);
        }
    }

    /// Returns `true` when Full Auto is active, unpaused, and persisted state
    /// contains a deterministic continuation (an undispatched committed stage
    /// transition, a completed Stage 1 / Stage 2 audit result, a mismatched
    /// lifecycle/profile recovery, or an unapplied pending override) that should
    /// reconcile automatically upon `-continue` / `-resume` / application restart.
    pub fn should_auto_reconcile_on_startup(&self) -> bool {
        if !self.is_active() {
            return false;
        }
        let settings = self.settings();
        if settings.mode != OperatingMode::Full {
            return false;
        }
        let st = lock(&self.state);
        if st.paused || st.phase.is_terminal_or_halted() {
            return false;
        }
        st.pending_stage_dispatch
            .as_ref()
            .is_some_and(|d| !d.dispatched && d.target_phase == st.phase)
            || st.stage_state == StageLifecycleState::TransitionCommitted
            || st.detect_completed_stage1_recovery().is_some()
            || st.detect_completed_stage2_recovery().is_some()
            || st
                .detect_mismatched_profile_phase_recovery(&settings)
                .is_some()
    }

    /// Atomically marks a durable [`PendingStageDispatch`] as dispatched so a
    /// committed transition dispatches its next-stage execution at most once.
    /// Returns `false` if this `dispatch_id` was already marked dispatched.
    pub fn mark_stage_dispatched(&self, dispatch_id: &str) -> bool {
        let mut st = lock(&self.state);
        if let Some(ref mut pending) = st.pending_stage_dispatch
            && pending.dispatch_id == dispatch_id
        {
            if pending.dispatched {
                return false;
            }
            pending.dispatched = true;
            pending.dispatched_at_ms = Some(now_millis());
            pending.dispatch_attempts = pending.dispatch_attempts.saturating_add(1);
            st.last_dispatched_transition_id = Some(pending.transition_id.clone());
            st.stage_state = StageLifecycleState::NextStageDispatched;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            return true;
        }
        false
    }

    /// Persists a durable [`PendingStageDispatch`] for the current phase so
    /// crashes between transition commit and next-stage prompt dispatch recover
    /// cleanly without repeating the transition or losing the prompt.
    pub fn stage_pending_dispatch(
        &self,
        transition_id: String,
        target_phase: LifecyclePhase,
        target_profile: String,
        prompt: String,
        reason: String,
    ) -> String {
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let dispatch_id = format!("disp-{}-{seq}-{}", now_millis(), target_phase.as_str());
        let mut st = lock(&self.state);
        st.pending_stage_dispatch = Some(PendingStageDispatch {
            dispatch_id: dispatch_id.clone(),
            transition_id,
            target_phase,
            target_profile,
            prompt,
            reason,
            created_at_ms: now_millis(),
            dispatched: false,
            dispatched_at_ms: None,
            dispatch_attempts: 0,
        });
        st.stage_state = StageLifecycleState::TransitionCommitted;
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        dispatch_id
    }

    /// Records that an independent advisor returned `proceed` for hardening
    /// resolution in the current hardening cycle.
    pub fn mark_hardening_advisor_reviewed(&self, consultation_id: Option<u64>) {
        let mut st = lock(&self.state);
        if st.phase == LifecyclePhase::Hardening
            || st.pre_pause_phase == Some(LifecyclePhase::Hardening)
        {
            st.hardening_advisor_reviewed = true;
            if consultation_id.is_some() {
                st.hardening_advisor_consultation_id = consultation_id;
            }
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.invalidate_cache();
    }

    /// Records a structured, bound independent advisor approval for the current
    /// hardening cycle.
    pub fn mark_hardening_advisor_approved(&self, approval: AdvisorAuditApproval) {
        let mut st = lock(&self.state);
        if st.phase == LifecyclePhase::Hardening
            || st.pre_pause_phase == Some(LifecyclePhase::Hardening)
        {
            st.hardening_advisor_reviewed = true;
            st.hardening_advisor_consultation_id = Some(approval.consultation_id);
            st.hardening_advisor_approval = Some(approval);
            st.stage_state = StageLifecycleState::AdvisorReviewApproved;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.invalidate_cache();
    }

    /// Consumes an undelivered [`PendingStageDispatch`] if its target phase
    /// matches the current lifecycle phase, marking it dispatched atomically.
    pub fn consume_pending_dispatch_if_phase_matches(&self) -> Option<(String, String)> {
        let (dispatch_id, prompt) = {
            let st = lock(&self.state);
            let pending = st.pending_stage_dispatch.as_ref()?;
            if pending.dispatched || pending.target_phase != st.phase {
                return None;
            }
            (pending.dispatch_id.clone(), pending.prompt.clone())
        };
        if self.mark_stage_dispatched(&dispatch_id) {
            Some((dispatch_id, prompt))
        } else {
            None
        }
    }

    /// Builds a Ralph continuation prompt for the currently active Ralph loop,
    /// if any.
    pub fn build_ralph_continuation_prompt(
        &self,
        session: &SessionRuntime,
        ralph: Option<&RalphRuntime>,
    ) -> Option<String> {
        let ralph_rt = ralph?;
        let loop_state = ralph_rt.current().ok()??;
        if loop_state.status != LoopStatus::Active {
            return None;
        }
        let task_content = ralph_rt.store().read_task(&loop_state).unwrap_or_default();
        let (model, _, _, _) = session.agent().model_and_streaming_meta();
        let by_agent = agents::is_agent_provider(&model.provider);
        Some(format!(
            "{}\n{}",
            crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX,
            ralph::build_prompt_for(&loop_state, &task_content, false, by_agent)
        ))
    }

    /// Distinguishes all 5 Ralph lifecycle states cleanly without inventing
    /// historical iteration counts or silently ignoring suspended/paused loops.
    pub fn inspect_ralph_status(
        &self,
        ralph: Option<&RalphRuntime>,
        st: &PersistedAutoState,
        settings: &AutoSettings,
    ) -> RalphLifecycleStatus {
        let Some(ralph_rt) = ralph else {
            let return_prof_ralph = settings
                .profiles
                .get(&st.active_profile)
                .or_else(|| {
                    settings
                        .resolved_return_profile()
                        .and_then(|n| settings.profiles.get(n))
                })
                .is_some_and(|p| p.ralph_enabled);
            return if !return_prof_ralph {
                RalphLifecycleStatus::DisabledByConfig
            } else if let Some(ref name) = st.suspended_ralph_loop {
                RalphLifecycleStatus::Suspended {
                    name: name.clone(),
                    iteration: st.last_audit_ralph_iteration,
                    max_iterations: 0,
                }
            } else {
                RalphLifecycleStatus::NotYetCreated
            };
        };
        match ralph_rt.current() {
            Ok(Some(lp)) if lp.status == LoopStatus::Active => {
                return RalphLifecycleStatus::Active {
                    name: lp.name,
                    iteration: lp.iteration,
                    max_iterations: lp.max_iterations.max(0) as u64,
                    owned_by_other_session: false,
                };
            }
            Ok(Some(lp)) if lp.status == LoopStatus::Paused => {
                return RalphLifecycleStatus::Suspended {
                    name: lp.name,
                    iteration: lp.iteration,
                    max_iterations: lp.max_iterations.max(0) as u64,
                };
            }
            Err(err) => {
                return RalphLifecycleStatus::MissingOrDamaged {
                    detail: format!("failed reading active Ralph state: {err}"),
                };
            }
            _ => {}
        }
        if let Some(ref name) = st.suspended_ralph_loop {
            match ralph_rt.store().named(name) {
                Ok(lp) => {
                    return RalphLifecycleStatus::Suspended {
                        name: lp.name,
                        iteration: lp.iteration,
                        max_iterations: lp.max_iterations.max(0) as u64,
                    };
                }
                Err(err) => {
                    return RalphLifecycleStatus::MissingOrDamaged {
                        detail: format!(
                            "suspended Ralph loop `{name}` missing or unreadable: {err}"
                        ),
                    };
                }
            }
        }
        match ralph_rt.store().list(false) {
            Ok(loops) => {
                if let Some(lp) = loops.iter().find(|l| l.status == LoopStatus::Paused) {
                    return RalphLifecycleStatus::Suspended {
                        name: lp.name.clone(),
                        iteration: lp.iteration,
                        max_iterations: lp.max_iterations.max(0) as u64,
                    };
                }
                if let Some(lp) = loops.iter().find(|l| l.status == LoopStatus::Active) {
                    return RalphLifecycleStatus::Active {
                        name: lp.name.clone(),
                        iteration: lp.iteration,
                        max_iterations: lp.max_iterations.max(0) as u64,
                        owned_by_other_session: true,
                    };
                }
            }
            Err(err) => {
                return RalphLifecycleStatus::MissingOrDamaged {
                    detail: format!("workspace `.ralph/` store damaged or unreadable: {err}"),
                };
            }
        }
        let any_ralph_configured = settings
            .profiles
            .get(&st.active_profile)
            .is_some_and(|p| p.ralph_enabled)
            || settings
                .resolved_return_profile()
                .and_then(|n| settings.profiles.get(n))
                .is_some_and(|p| p.ralph_enabled);
        if any_ralph_configured {
            RalphLifecycleStatus::NotYetCreated
        } else {
            RalphLifecycleStatus::DisabledByConfig
        }
    }

    fn is_audit_advisor_required(
        &self,
        settings: &AutoSettings,
        st: &PersistedAutoState,
        advisor: &AdvisorRuntime,
    ) -> bool {
        let adv_ov = advisor.overview();
        settings
            .profiles
            .get(&st.active_profile)
            .is_some_and(|p| p.advisor_enabled)
            && adv_ov.settings.enabled
            && adv_ov.settings.target().is_configured()
    }

    fn stage_assisted_plan(
        &self,
        plan: &OrchestrationPlan,
        prompt_summary: &str,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
    ) -> String {
        let summary = format_plan_approval_summary(plan);
        {
            let mut st = lock(&self.state);
            st.pending_transition = Some(PendingTransition {
                created_at_ms: now_millis(),
                plan: plan.clone(),
                prompt_summary: prompt_summary.to_owned(),
            });
            st.stage_state = StageLifecycleState::TransitionPending;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.record_history(plan, false, "awaiting-approval");
        self.activity.set_role(
            RoleId::Lifecycle,
            ActivityState::WaitingForUserApproval,
            "Auto Mode",
            "Awaiting transition approval",
            Some("Run /auto approve or /auto reject".to_owned()),
            None,
        );
        self.sync_live_snapshot(session, advisor, ralph);
        summary
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_audit_advisor_review(
        &self,
        settings: &AutoSettings,
        st_snap: &mut PersistedAutoState,
        audit_rec: &AuditResultRecord,
        last_assistant_text: &str,
        review_purpose: &str,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        cancel: &CancellationToken,
        notices: &mut Vec<String>,
    ) -> Result<bool, ReconcileOutcome> {
        if !self.is_audit_advisor_required(settings, st_snap, advisor) {
            return Ok(true);
        }
        if audit_rec.has_valid_advisor_approval() {
            return Ok(true);
        }
        // Check if an existing audit-specific advisor approval already matches
        // this exact `(audit_id, stage, revision_number, content_hash)` (e.g.,
        // from an external bridge MCP `consult_advisor` call reviewing these findings).
        // Unrelated general `proceed` verdicts are strictly rejected!
        if let Some(approval) = advisor.find_matching_audit_approval(
            audit_rec,
            st_snap.last_audit_at_ms,
            review_purpose,
        ) {
            notices.push(format!(
                "Associated audit-specific advisor approval (#{} by {}, verdict={}) with `{}` stage {} rev {}.",
                approval.consultation_id,
                approval.advisor_identity,
                approval.verdict,
                approval.audit_id,
                approval.stage,
                approval.result_revision
            ));
            self.mark_audit_advisor_approved(approval);
            *st_snap = lock(&self.state).clone();
            return Ok(true);
        }
        // Only genuine blocking advisor gates (standoff or paused) block mandatory review.
        if advisor.has_blocking_audit_gate() {
            let reason = advisor.paused().unwrap_or_else(|| {
                "Advisor standoff or blocking gate requires operator resolution before advancing the audit."
                    .to_owned()
            });
            self.pause(Some(reason.clone()));
            self.sync_session_label(session);
            self.sync_live_snapshot(session, advisor, ralph);
            notices.push(format!("Auto Mode paused: {reason}"));
            return Err(ReconcileOutcome {
                paused: true,
                notices: std::mem::take(notices),
                ..ReconcileOutcome::default()
            });
        }
        // Mandatory review is genuinely missing for this audit result revision:
        // initiate it automatically now!
        self.mark_audit_awaiting_review();
        let narrative = if !last_assistant_text.trim().is_empty() {
            last_assistant_text.to_owned()
        } else if !audit_rec.raw_narrative_excerpt.trim().is_empty() {
            audit_rec.raw_narrative_excerpt.clone()
        } else {
            audit_rec.synthesized_stage1_summary()
        };
        match advisor.review_audit_phase_with_purpose(audit_rec, &narrative, review_purpose, cancel)
        {
            crate::advisor_runtime::AuditAdvisorReviewOutcome::Approved {
                consultation_id,
                summary,
                advisor_identity,
                timestamp_ms,
                verdict,
                review_purpose: purpose,
            } => {
                let approval = AdvisorAuditApproval {
                    audit_id: audit_rec.audit_id.clone(),
                    stage: audit_rec.stage,
                    result_revision: audit_rec.revision_number,
                    content_hash: audit_rec.effective_content_hash(),
                    advisor_identity,
                    consultation_id,
                    review_purpose: purpose,
                    verdict,
                    timestamp_ms,
                    outstanding_objections: Vec::new(),
                };
                self.mark_audit_advisor_approved(approval);
                *st_snap = lock(&self.state).clone();
                notices.push(format!(
                    "Audit-phase advisor review (#{consultation_id}) approved: {summary}"
                ));
                Ok(true)
            }
            crate::advisor_runtime::AuditAdvisorReviewOutcome::Revise {
                consultation_id,
                prompt,
                summary,
            } => {
                self.record_audit_advisor_revision(
                    consultation_id,
                    advisor.consultation_count(),
                    &summary,
                );
                self.sync_live_snapshot(session, advisor, ralph);
                notices.push(format!(
                    "Audit-phase advisor review (#{consultation_id}) requested revisions before advancing (full feedback delivered to executor; inspect with `/advisor history {consultation_id}`): {summary}"
                ));
                Err(ReconcileOutcome {
                    follow_up_prompt: Some(prompt),
                    notices: std::mem::take(notices),
                    ..ReconcileOutcome::default()
                })
            }
            crate::advisor_runtime::AuditAdvisorReviewOutcome::Paused { reason } => {
                // 2.4.0 Advisor Failover: a provider outage/exhaustion is NEVER an
                // engineering disagreement (never invokes arbitration). If failover
                // selects an eligible replacement advisor, perform a fresh independent
                // review on the replacement without transferring stale approvals!
                if settings.failover.strategy != crate::failover::FailoverStrategy::Disabled
                    && !reason.to_ascii_lowercase().contains("standoff")
                    && !reason.to_ascii_lowercase().contains("disagreement")
                {
                    let adv_ov = advisor.overview();
                    let failure = crate::failover::classify_provider_failure(
                        &adv_ov.settings.provider,
                        &adv_ov.settings.model,
                        None,
                        None,
                        &reason,
                        None,
                        None,
                        None,
                    );
                    if let crate::failover::FailoverOutcome::ApplyTemporaryTeam {
                        summary, ..
                    } = self.handle_role_failover(
                        crate::failover::FailoverRole::Advisor,
                        &failure,
                        false,
                        session,
                        advisor,
                        ralph,
                        &|| {},
                        cancel,
                    ) {
                        notices.push(summary);
                        match advisor.review_audit_phase_with_purpose(
                            audit_rec,
                            last_assistant_text,
                            review_purpose,
                            cancel,
                        ) {
                            crate::advisor_runtime::AuditAdvisorReviewOutcome::Approved {
                                consultation_id,
                                summary: rev_sum,
                                advisor_identity,
                                timestamp_ms,
                                verdict,
                                review_purpose: purpose,
                            } => {
                                let approval = AdvisorAuditApproval {
                                    audit_id: audit_rec.audit_id.clone(),
                                    stage: audit_rec.stage,
                                    result_revision: audit_rec.revision_number,
                                    content_hash: audit_rec.effective_content_hash(),
                                    advisor_identity,
                                    consultation_id,
                                    review_purpose: purpose,
                                    verdict,
                                    timestamp_ms,
                                    outstanding_objections: Vec::new(),
                                };
                                self.mark_audit_advisor_approved(approval);
                                *st_snap = lock(&self.state).clone();
                                notices.push(format!(
                                    "Replacement advisor review (#{consultation_id}) independently approved: {rev_sum}"
                                ));
                                return Ok(true);
                            }
                            crate::advisor_runtime::AuditAdvisorReviewOutcome::Revise {
                                consultation_id,
                                prompt,
                                summary: rev_sum,
                            } => {
                                self.record_audit_advisor_revision(
                                    consultation_id,
                                    advisor.consultation_count(),
                                    &rev_sum,
                                );
                                self.sync_live_snapshot(session, advisor, ralph);
                                notices.push(format!(
                                    "Replacement advisor review (#{consultation_id}) requested revisions: {rev_sum}"
                                ));
                                return Err(ReconcileOutcome {
                                    follow_up_prompt: Some(prompt),
                                    notices: std::mem::take(notices),
                                    ..ReconcileOutcome::default()
                                });
                            }
                            crate::advisor_runtime::AuditAdvisorReviewOutcome::Paused {
                                reason: retry_reason,
                            } => {
                                self.pause(Some(retry_reason.clone()));
                                self.sync_session_label(session);
                                self.sync_live_snapshot(session, advisor, ralph);
                                notices.push(retry_reason);
                                return Err(ReconcileOutcome {
                                    paused: true,
                                    notices: std::mem::take(notices),
                                    ..ReconcileOutcome::default()
                                });
                            }
                        }
                    }
                }
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                self.sync_live_snapshot(session, advisor, ralph);
                notices.push(reason);
                Err(ReconcileOutcome {
                    paused: true,
                    notices: std::mem::take(notices),
                    ..ReconcileOutcome::default()
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_final_audit_exit(
        &self,
        active_ctx_pct: Option<u8>,
        effective_code_changes: usize,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
        mut notices: Vec<String>,
    ) -> ReconcileOutcome {
        let prev_sid = session.agent().session_id();
        let prev_phase = lock(&self.state).phase;
        let checkpoint_res = self.on_checkpoint(
            DecisionTrigger::AuditComplete,
            active_ctx_pct,
            effective_code_changes,
            false,
            false,
            session,
            advisor,
            ralph,
            sync_runtime,
        );
        if let Err(err) = checkpoint_res {
            notices.push(format!("Audit completion checkpoint error: {err}"));
        }
        let rotated = session.agent().session_id() != prev_sid;
        let st_after = lock(&self.state).clone();
        if st_after.paused || st_after.phase.is_terminal_or_halted() {
            if let Some(ref reason) = st_after.pause_reason
                && !notices.iter().any(|n| n.contains(reason.as_str()))
            {
                notices.push(format!("Auto Mode paused: {reason}"));
            }
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                rotated,
                paused: true,
                notices,
                ..ReconcileOutcome::default()
            };
        }
        if st_after.pending_transition.is_some() {
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                rotated,
                awaiting_user_approval: true,
                notices,
                ..ReconcileOutcome::default()
            };
        }
        if st_after.phase == LifecyclePhase::Hardening && prev_phase != LifecyclePhase::Hardening {
            let prompt = self
                .build_hardening_kickoff_for_active_audit()
                .unwrap_or_else(|| {
                    format!(
                        "{} Enter feature-freeze hardening now: resolve the confirmed audit findings without adding unrelated scope, and run fresh verification checks.",
                        crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                    )
                });
            let tx_id = st_after
                .history
                .back()
                .map(|h| format!("h-{}", h.id))
                .unwrap_or_else(|| format!("hardening-{}", now_millis()));
            let dispatch_id = self.stage_pending_dispatch(
                tx_id,
                LifecyclePhase::Hardening,
                st_after.active_profile.clone(),
                prompt.clone(),
                "entering targeted hardening for confirmed blocking audit findings".to_owned(),
            );
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                rotated,
                transitioned: true,
                follow_up_prompt: Some(prompt),
                dispatch_id: Some(dispatch_id),
                notices,
                ..ReconcileOutcome::default()
            };
        }
        if st_after.phase == LifecyclePhase::Implementation && prev_phase.is_audit() {
            let prompt = self.build_ralph_continuation_prompt(session, ralph);
            let dispatch_id = prompt.as_ref().map(|p| {
                let tx_id = st_after
                    .history
                    .back()
                    .map(|h| format!("h-{}", h.id))
                    .unwrap_or_else(|| format!("impl-{}", now_millis()));
                self.stage_pending_dispatch(
                    tx_id,
                    LifecyclePhase::Implementation,
                    st_after.active_profile.clone(),
                    p.clone(),
                    "returning to sustained development after clean audit".to_owned(),
                )
            });
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                rotated,
                transitioned: true,
                transitioned_to_implementation: true,
                follow_up_prompt: prompt,
                dispatch_id,
                notices,
                ..ReconcileOutcome::default()
            };
        }
        self.sync_live_snapshot(session, advisor, ralph);
        ReconcileOutcome {
            rotated,
            notices,
            ..ReconcileOutcome::default()
        }
    }

    /// Unified authoritative lifecycle reconciliation checkpoint (2.3.5).
    ///
    /// Called across all execution paths: post-turn (native, Codex/Claude/Muse/ACP
    /// bridges, MCP relay), `/auto resume`, `goshcoder auto resume`, `/auto approve`,
    /// `/auto audit submit`, `/auto profile reapply`, background verification
    /// completion, and startup/restart recovery.
    #[allow(clippy::too_many_arguments)]
    pub fn reconcile_lifecycle(
        &self,
        source: ReconcileSource,
        last_assistant_text: &str,
        made_progress_hint: bool,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
        cancel: &CancellationToken,
    ) -> ReconcileOutcome {
        if !self.is_active() {
            return ReconcileOutcome::default();
        }
        self.sync_advisor_usage(advisor, &session.agent().session_id());
        let hardening_proceed_arrived = advisor.last_hardening_proceed_id().is_some();
        if let Some(cid) = advisor.last_hardening_proceed_id() {
            self.mark_hardening_advisor_reviewed(Some(cid));
            advisor.clear_hardening_proceed_marker();
        }
        self.reconcile_unmonitored_external_jobs_if_verified(advisor);

        if cancel.is_cancelled() {
            return ReconcileOutcome::default();
        }

        let settings = self.settings();
        let mut st_snap = lock(&self.state).clone();
        if st_snap.pending_transition.is_none() {
            self.clear_pending_approval_activity(st_snap.phase.title());
        }
        if st_snap.paused || st_snap.phase.is_terminal_or_halted() {
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                paused: st_snap.paused,
                ..ReconcileOutcome::default()
            };
        }
        if let Some(adv_pause) = advisor.paused() {
            {
                let mut st = lock(&self.state);
                st.stage_state = StageLifecycleState::PausedOrBlocked;
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            }
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                paused: true,
                notices: vec![format!("Advisor paused active mission: {adv_pause}")],
                ..ReconcileOutcome::default()
            };
        }
        if st_snap.pending_transition.is_some() {
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                awaiting_user_approval: true,
                ..ReconcileOutcome::default()
            };
        }

        // Safe-boundary 2.4.0 reconciliations BEFORE dispatching work:
        // 1. Activate any configuration changes queued while a prior operation ran.
        if let Some(cfg_msg) = self.apply_pending_config_if_safe(session, advisor, sync_runtime) {
            self.notices.push(NOTICE_KIND, cfg_msg);
        }
        // 2. Reconcile any interrupted Git publication against remote refs.
        if let Some(git_rec) = self.reconcile_pending_git_publication() {
            self.notices.push(NOTICE_KIND, git_rec.summary());
        }
        // 3. Evaluate safe restoration of an active temporary failover team.
        if !matches!(source, ReconcileSource::PostTurn { turn_failed: true }) {
            let at_milestone = matches!(
                st_snap.phase,
                LifecyclePhase::MilestoneCheckpoint | LifecyclePhase::FinalVerification
            );
            let _ = self.restore_failover_team(
                session,
                advisor,
                ralph,
                sync_runtime,
                false,
                at_milestone,
            );
        }

        // Safe-boundary reconciliation BEFORE any continuation or checkpoint:
        // 1. Clean up any legacy pre-implementation hardening advisor marker.
        // 2. Atomically reconcile an incompatible `(phase, active_profile)`
        //    (e.g. 2.3.5 Hardening running under `audit`) or apply any pending
        //    validated user override so no incompatible turn is ever dispatched!
        let (pre_transitioned, pre_notices) = match self.reconcile_profile_phase_and_override(
            session,
            advisor,
            ralph,
            sync_runtime,
        ) {
            Ok((switched, rec_notices)) => {
                st_snap = lock(&self.state).clone();
                (switched, rec_notices)
            }
            Err(err) => {
                let reason = format!(
                    "Safe-boundary profile/phase reconciliation failed ({err}); paused without dispatching an incompatible team."
                );
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                self.sync_live_snapshot(session, advisor, ralph);
                return ReconcileOutcome {
                    paused: true,
                    notices: vec![reason],
                    ..ReconcileOutcome::default()
                };
            }
        };

        let turn_failed = matches!(source, ReconcileSource::PostTurn { turn_failed: true });
        if turn_failed {
            let last_err_msg =
                session
                    .agent()
                    .state()
                    .messages
                    .iter()
                    .rev()
                    .find_map(|m| match m {
                        llm::Message::Assistant(a) if a.stop_reason == stream::STOP_ERROR => {
                            Some((a.clone(), crate::turns::is_rate_limit_error(a)))
                        }
                        _ => None,
                    });

            // 2.4.0 Intelligent Provider Failover on executor failure (when enabled).
            if settings.failover.strategy != crate::failover::FailoverStrategy::Disabled
                && let Some((ref err_msg, is_rl)) = last_err_msg
            {
                let (cur_model, _, _, _) = session.agent().model_and_streaming_meta();
                let err_text = err_msg.error_message.as_str();
                let failure = crate::failover::classify_provider_failure(
                    &cur_model.provider,
                    &cur_model.id,
                    if is_rl { Some(429) } else { None },
                    None,
                    err_text,
                    None,
                    None,
                    None,
                );
                // Only fail over when NOT a transient rate limit with remaining retry budget.
                if failure.class != crate::failover::ProviderFailureClass::TemporaryRateLimit
                    || !settings.rate_limit_recovery.never_fallback_to_metered
                {
                    match self.handle_role_failover(
                        crate::failover::FailoverRole::Executor,
                        &failure,
                        false,
                        session,
                        advisor,
                        ralph,
                        sync_runtime,
                        cancel,
                    ) {
                        crate::failover::FailoverOutcome::ApplyTemporaryTeam {
                            summary, ..
                        } => {
                            let mut out_notices = pre_notices;
                            out_notices.push(summary);
                            let prompt = self.build_ralph_continuation_prompt(session, ralph);
                            self.sync_live_snapshot(session, advisor, ralph);
                            return ReconcileOutcome {
                                transitioned: true,
                                follow_up_prompt: prompt,
                                notices: out_notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                        crate::failover::FailoverOutcome::RequestUserApproval {
                            summary, ..
                        } => {
                            let mut out_notices = pre_notices;
                            out_notices.push(format!(
                                "{summary} (awaiting user approval; run `/failover approve` or `/auto resume`)"
                            ));
                            self.pause(Some(
                                "Failover recommendation awaiting user approval".to_owned(),
                            ));
                            self.sync_live_snapshot(session, advisor, ralph);
                            return ReconcileOutcome {
                                awaiting_user_approval: true,
                                paused: true,
                                notices: out_notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                        crate::failover::FailoverOutcome::PauseSafe { reason, .. } => {
                            let mut out_notices = pre_notices;
                            out_notices.push(reason.clone());
                            self.pause(Some(reason));
                            self.sync_session_label(session);
                            self.sync_live_snapshot(session, advisor, ralph);
                            return ReconcileOutcome {
                                paused: true,
                                notices: out_notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                        _ => {}
                    }
                }
            }

            if settings.rate_limit_recovery.never_fallback_to_metered
                && last_err_msg.as_ref().is_some_and(|(_, is_rl)| *is_rl)
            {
                let reason = "Provider rate limit persisted after bounded recovery; paused without silently switching providers or metered API billing. Run `/auto resume` when ready.".to_owned();
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                self.sync_live_snapshot(session, advisor, ralph);
                return ReconcileOutcome {
                    paused: true,
                    notices: vec![reason],
                    ..ReconcileOutcome::default()
                };
            }
        }

        // Durable PendingStageDispatch recovery: if a prior transition committed
        // and crashed before the next-stage prompt was dispatched, deliver that
        // exact prompt without repeating the transition (unless the stage already
        // finished in the meantime).
        if let Some(pending) = st_snap.pending_stage_dispatch.clone() {
            if pending.target_phase != st_snap.phase {
                let mut st = lock(&self.state);
                st.pending_stage_dispatch = None;
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                st_snap = st.clone();
            } else if !pending.dispatched {
                let stage_already_done = match st_snap.phase {
                    LifecyclePhase::IndependentAuditStage1 => st_snap
                        .active_audit
                        .as_ref()
                        .is_some_and(AuditResultRecord::is_completed_stage1),
                    LifecyclePhase::IndependentAuditStage2 => st_snap
                        .active_audit
                        .as_ref()
                        .is_some_and(AuditResultRecord::is_completed_stage2),
                    _ => false,
                };
                if stage_already_done
                    || matches!(
                        source,
                        ReconcileSource::PostTurn { .. } | ReconcileSource::ManualAuditSubmission
                    )
                {
                    self.mark_stage_dispatched(&pending.dispatch_id);
                    st_snap = lock(&self.state).clone();
                } else {
                    self.sync_live_snapshot(session, advisor, ralph);
                    let mut out_notices = pre_notices;
                    out_notices.push(format!(
                        "Delivering pending {} dispatch ({}).",
                        pending.target_phase.title(),
                        pending.reason
                    ));
                    return ReconcileOutcome {
                        rotated: pre_transitioned,
                        transitioned: pre_transitioned,
                        follow_up_prompt: Some(pending.prompt),
                        dispatch_id: Some(pending.dispatch_id),
                        notices: out_notices,
                        ..ReconcileOutcome::default()
                    };
                }
            }
        }

        let active_ctx_pct = self.compute_active_context_percent(session);
        let ralph_cur = ralph.and_then(|r| r.current().ok().flatten());
        let ralph_iter = ralph_cur.as_ref().map_or(0, |l| l.iteration);
        let (git_code_changes, cur_git_commit, unchanged_since_audit) =
            substantive_changed_code_files_since(
                &self.workspace_root,
                st_snap.last_audit_git_commit.as_deref(),
            );
        let adv_ov = advisor.overview();
        let effective_code_changes = if cur_git_commit.is_some() {
            git_code_changes
        } else {
            adv_ov.snapshot.changes as usize
        };

        let mut notices = pre_notices;

        // -------------------------------------------------------------------
        // Phase 1: Independent Audit Stage 1
        if st_snap.phase == LifecyclePhase::IndependentAuditStage1 {
            // Ingest fenced JSON fallback on successful PostTurn if Stage 1 isn't registered yet.
            if matches!(source, ReconcileSource::PostTurn { turn_failed: false })
                && !st_snap
                    .active_audit
                    .as_ref()
                    .is_some_and(AuditResultRecord::is_completed_stage1)
                && let Some(fenced) = extract_fenced_audit_result(last_assistant_text)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(fenced)
                && let Ok(rec) = self.submit_audit_result_from_value(&val, "fenced-json")
            {
                if rec.status == AuditCompletionStatus::Incomplete {
                    let reason = "Auditor explicitly reported `completionStatus: \"incomplete\"`; pausing with findings/narrative preserved.".to_owned();
                    self.pause(Some(reason.clone()));
                    self.sync_session_label(session);
                    self.sync_live_snapshot(session, advisor, ralph);
                    return ReconcileOutcome {
                        paused: true,
                        notices: vec![reason],
                        ..ReconcileOutcome::default()
                    };
                }
                st_snap = lock(&self.state).clone();
            }

            // Refresh Stage 1 redacted narrative excerpt if new assistant prose arrived.
            if !last_assistant_text.trim().is_empty() {
                let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
                let excerpt: String = redactor
                    .redact(last_assistant_text.trim())
                    .chars()
                    .take(4_000)
                    .collect();
                if !excerpt.is_empty() {
                    let mut st = lock(&self.state);
                    if let Some(ref mut rec) = st.active_audit {
                        rec.raw_narrative_excerpt = excerpt;
                        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                    }
                    st_snap = st.clone();
                }
            }

            // Case 1A: Completed valid Stage 1 result exists on disk (MCP relay, native tool,
            // Claude/Muse bridge, fenced JSON, manual `/auto audit submit`, or 2.3.4 migration).
            if let Some(audit_rec) = st_snap
                .active_audit
                .clone()
                .filter(AuditResultRecord::is_completed_stage1)
            {
                if let Err(early) = self.ensure_audit_advisor_review(
                    &settings,
                    &mut st_snap,
                    &audit_rec,
                    last_assistant_text,
                    "audit-stage-1-review",
                    session,
                    advisor,
                    ralph,
                    cancel,
                    &mut notices,
                ) {
                    return early;
                }

                if settings.audit.two_stage_independent {
                    if self.mode() == OperatingMode::Assisted {
                        let plan = build_deterministic_stage1_to_stage2_plan(&st_snap, &settings);
                        let summary = self.stage_assisted_plan(
                            &plan,
                            "Advance completed Stage 1 to Stage 2",
                            session,
                            advisor,
                            ralph,
                        );
                        notices.push(summary);
                        return ReconcileOutcome {
                            awaiting_user_approval: true,
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                    let narrative = if !last_assistant_text.trim().is_empty() {
                        last_assistant_text.to_owned()
                    } else if !audit_rec.raw_narrative_excerpt.trim().is_empty() {
                        audit_rec.raw_narrative_excerpt.clone()
                    } else {
                        audit_rec.synthesized_stage1_summary()
                    };
                    match self.complete_audit_stage1_with_dispatch(
                        narrative,
                        Some(session),
                        advisor.consultation_count(),
                    ) {
                        Ok((stage2_prompt, dispatch_id)) => {
                            sync_runtime();
                            self.sync_live_snapshot(session, advisor, ralph);
                            let cycles = lock(&self.state).audits_in_task;
                            notices.push(format!(
                                "Independent Audit Stage 1 (`{}`) validated and approved; deterministically advancing to Stage 2 reconciliation (unique audit cycles preserved at {cycles}).",
                                audit_rec.audit_id
                            ));
                            return ReconcileOutcome {
                                transitioned: true,
                                follow_up_prompt: Some(stage2_prompt),
                                dispatch_id: Some(dispatch_id),
                                notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                        Err(err) => {
                            notices.push(format!("Stage 1 -> Stage 2 transition error: {err}"));
                            self.sync_live_snapshot(session, advisor, ralph);
                            return ReconcileOutcome {
                                notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                    }
                } else {
                    // Single-stage independent audit: advance directly through final audit exit!
                    return self.reconcile_final_audit_exit(
                        active_ctx_pct,
                        effective_code_changes,
                        session,
                        advisor,
                        ralph,
                        sync_runtime,
                        notices,
                    );
                }
            }

            // Case 1B: Stage 1 is genuinely incomplete.
            if turn_failed {
                let reason = "Independent Audit Stage 1 failed or was interrupted before completing; pausing without declaring audit clean.".to_owned();
                {
                    let mut st = lock(&self.state);
                    if let Some(ref mut rec) = st.active_audit {
                        rec.status = AuditCompletionStatus::Interrupted;
                    }
                    let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                }
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                self.sync_live_snapshot(session, advisor, ralph);
                return ReconcileOutcome {
                    paused: true,
                    notices: vec![reason],
                    ..ReconcileOutcome::default()
                };
            }
            if matches!(source, ReconcileSource::PostTurn { turn_failed: false }) {
                if settings.audit.two_stage_independent {
                    if advisor.has_blocking_audit_gate() {
                        let reason = advisor.paused().unwrap_or_else(|| {
                            "Independent Audit Stage 1 waiting on blocking advisor gate before advancing to Stage 2.".to_owned()
                        });
                        self.pause(Some(reason.clone()));
                        self.sync_session_label(session);
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            paused: true,
                            notices: vec![reason],
                            ..ReconcileOutcome::default()
                        };
                    }
                    if !last_assistant_text.trim().is_empty() {
                        if self.mode() == OperatingMode::Assisted {
                            let plan =
                                build_deterministic_stage1_to_stage2_plan(&st_snap, &settings);
                            let summary = self.stage_assisted_plan(
                                &plan,
                                "Advance Stage 1 assessment to Stage 2",
                                session,
                                advisor,
                                ralph,
                            );
                            notices.push(summary);
                            return ReconcileOutcome {
                                awaiting_user_approval: true,
                                notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                        if let Ok((stage2_prompt, dispatch_id)) = self
                            .complete_audit_stage1_with_dispatch(
                                last_assistant_text.to_owned(),
                                Some(session),
                                advisor.consultation_count(),
                            )
                        {
                            sync_runtime();
                            self.sync_live_snapshot(session, advisor, ralph);
                            notices.push(
                                "Independent Audit Stage 1 recorded; executing Stage 2 comparison and structured result submission."
                                    .to_owned(),
                            );
                            return ReconcileOutcome {
                                transitioned: true,
                                follow_up_prompt: Some(stage2_prompt),
                                dispatch_id: Some(dispatch_id),
                                notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                    }
                } else {
                    match self.ingest_audit_turn_output(last_assistant_text, false) {
                        AuditIngestionOutcome::NeedsClarification {
                            prompt,
                            attempt,
                            errors,
                        } => {
                            let err_detail = if errors.is_empty() {
                                "narrative prose without structured audit result".to_owned()
                            } else {
                                errors.join("; ")
                            };
                            notices.push(format!(
                                "Audit result not yet registered ({err_detail}); requesting structured submission (attempt {attempt}/{}).",
                                MAX_AUDIT_CLARIFICATION_ATTEMPTS
                            ));
                            self.sync_live_snapshot(session, advisor, ralph);
                            return ReconcileOutcome {
                                follow_up_prompt: Some(prompt),
                                notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                        AuditIngestionOutcome::PauseUnavailable { reason, .. } => {
                            self.pause(Some(reason.clone()));
                            self.sync_session_label(session);
                            self.sync_live_snapshot(session, advisor, ralph);
                            return ReconcileOutcome {
                                paused: true,
                                notices: vec![reason],
                                ..ReconcileOutcome::default()
                            };
                        }
                        AuditIngestionOutcome::Validated(audit_rec) => {
                            st_snap = lock(&self.state).clone();
                            if let Err(early) = self.ensure_audit_advisor_review(
                                &settings,
                                &mut st_snap,
                                &audit_rec,
                                last_assistant_text,
                                "audit-stage-1-review",
                                session,
                                advisor,
                                ralph,
                                cancel,
                                &mut notices,
                            ) {
                                return early;
                            }
                            return self.reconcile_final_audit_exit(
                                active_ctx_pct,
                                effective_code_changes,
                                session,
                                advisor,
                                ralph,
                                sync_runtime,
                                notices,
                            );
                        }
                    }
                }
            } else if matches!(source, ReconcileSource::Resume) {
                let prompt = format!(
                    "{} Continue Independent Audit Stage 1 now. Inspect the repository directly and complete your independent engineering assessment.",
                    crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                );
                self.sync_live_snapshot(session, advisor, ralph);
                return ReconcileOutcome {
                    follow_up_prompt: Some(prompt),
                    notices: vec!["Continuing incomplete Independent Audit Stage 1.".to_owned()],
                    ..ReconcileOutcome::default()
                };
            }
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                notices,
                ..ReconcileOutcome::default()
            };
        }

        // -------------------------------------------------------------------
        // Phase 2: Independent Audit Stage 2
        if st_snap.phase == LifecyclePhase::IndependentAuditStage2 {
            let already_valid_s2 = st_snap
                .active_audit
                .clone()
                .filter(AuditResultRecord::is_completed_stage2);
            let validated_rec = if let Some(mut rec) = already_valid_s2 {
                if !last_assistant_text.trim().is_empty() {
                    let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
                    let excerpt: String = redactor
                        .redact(last_assistant_text.trim())
                        .chars()
                        .take(4_000)
                        .collect();
                    if !excerpt.is_empty() {
                        let mut st = lock(&self.state);
                        if let Some(ref mut active) = st.active_audit {
                            active.raw_narrative_excerpt = excerpt.clone();
                            let _ =
                                save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                        }
                        rec.raw_narrative_excerpt = excerpt;
                        st_snap = st.clone();
                    }
                }
                Some(rec)
            } else if matches!(source, ReconcileSource::PostTurn { .. }) {
                match self.ingest_audit_turn_output(last_assistant_text, turn_failed) {
                    AuditIngestionOutcome::NeedsClarification {
                        prompt,
                        attempt,
                        errors,
                    } => {
                        let err_detail = if errors.is_empty() {
                            "narrative prose without structured audit result".to_owned()
                        } else {
                            errors.join("; ")
                        };
                        notices.push(format!(
                            "Audit result not yet registered ({err_detail}); requesting structured submission (attempt {attempt}/{}).",
                            MAX_AUDIT_CLARIFICATION_ATTEMPTS
                        ));
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            follow_up_prompt: Some(prompt),
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                    AuditIngestionOutcome::PauseUnavailable { reason, .. } => {
                        self.pause(Some(reason.clone()));
                        self.sync_session_label(session);
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            paused: true,
                            notices: vec![reason],
                            ..ReconcileOutcome::default()
                        };
                    }
                    AuditIngestionOutcome::Validated(rec) => {
                        st_snap = lock(&self.state).clone();
                        Some(*rec)
                    }
                }
            } else if matches!(source, ReconcileSource::Resume) {
                let audit_id = st_snap
                    .active_audit
                    .as_ref()
                    .map(|a| a.audit_id.clone())
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| {
                        format!(
                            "audit-{}-{}",
                            st_snap.task_id.max(1),
                            st_snap.audits_in_task.max(1)
                        )
                    });
                let (_, git_commit, _) = read_git_snapshot(&self.workspace_root);
                let contract = audit_result_contract_instructions(&audit_id, 2, &git_commit);
                let stage1_note = st_snap
                    .audit_stage1_result
                    .as_ref()
                    .map(|s1| {
                        format!(
                            "\n\nPreserved Stage 1 evidence:\n{}",
                            s1.synthesized_stage1_summary()
                        )
                    })
                    .or_else(|| {
                        st_snap
                            .audit_stage1_report
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| {
                                format!(
                                    "\n\nPreserved Stage 1 assessment:\n{}",
                                    s.chars().take(1_500).collect::<String>()
                                )
                            })
                    })
                    .unwrap_or_default();
                let prompt = format!(
                    "{} Continue Independent Audit Stage 2 reconciliation now (Stage 1 is already complete — do NOT repeat Stage 1). Reconcile findings and submit the authoritative Stage 2 structured audit result via `{}` (or fenced JSON).{stage1_note}\n\n{contract}",
                    crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX,
                    AUDIT_RESULT_TOOL_NAME
                );
                self.sync_live_snapshot(session, advisor, ralph);
                return ReconcileOutcome {
                    follow_up_prompt: Some(prompt),
                    notices: vec![
                        "Continuing incomplete Independent Audit Stage 2 reconciliation without repeating Stage 1.".to_owned(),
                    ],
                    ..ReconcileOutcome::default()
                };
            } else {
                None
            };

            if let Some(audit_rec) = validated_rec {
                if let Err(early) = self.ensure_audit_advisor_review(
                    &settings,
                    &mut st_snap,
                    &audit_rec,
                    last_assistant_text,
                    "audit-stage-2-review",
                    session,
                    advisor,
                    ralph,
                    cancel,
                    &mut notices,
                ) {
                    return early;
                }
                return self.reconcile_final_audit_exit(
                    active_ctx_pct,
                    effective_code_changes,
                    session,
                    advisor,
                    ralph,
                    sync_runtime,
                    notices,
                );
            }
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                notices,
                ..ReconcileOutcome::default()
            };
        }

        // -------------------------------------------------------------------
        // Phase 3: Hardening
        let mut made_progress = made_progress_hint || hardening_proceed_arrived;
        if st_snap.phase == LifecyclePhase::Hardening {
            if matches!(source, ReconcileSource::PostTurn { turn_failed: false }) {
                let open_before = st_snap.open_audit_findings_count();
                if let Some(res) = self.ingest_hardening_turn_output(last_assistant_text) {
                    match res {
                        Ok(msg) => {
                            st_snap = lock(&self.state).clone();
                            if st_snap.open_audit_findings_count() < open_before {
                                made_progress = true;
                            }
                            notices.push(msg);
                        }
                        Err(err) => notices.push(format!("Hardening resolution rejected: {err}")),
                    }
                }
            }

            if !turn_failed {
                let mut input = self.build_classification_input(
                    "Evaluate hardening completion",
                    DecisionTrigger::HardeningComplete,
                    &st_snap,
                    session,
                    advisor,
                    ralph,
                    Some(effective_code_changes),
                );
                input.active_context_percent = active_ctx_pct;
                input.current_git_commit = cur_git_commit.clone();
                input.unchanged_since_last_audit = unchanged_since_audit;
                let mut acceptance = evaluate_hardening_acceptance(
                    &st_snap,
                    &settings,
                    &self.catalog,
                    &input,
                    false,
                );

                // If ALL other hardening exit criteria are satisfied and only mandatory
                // hardening advisor approval is outstanding, invoke advisor automatically!
                let hardening_advisor_enabled =
                    self.is_audit_advisor_required(&settings, &st_snap, advisor);
                let only_missing_hardening_advisor = !acceptance.satisfied
                    && !acceptance.pause_required
                    && hardening_advisor_enabled
                    && !st_snap.hardening_advisor_reviewed
                    && st_snap.open_blocking_findings_count() == 0
                    && st_snap.hardening_resolution_submitted
                    && input.active_background_jobs_count == 0
                    && input.has_fresh_passing_checks
                    && !input.has_failed_checks
                    && !input.has_unresolved_objections
                    && !input.advisor_paused;
                if only_missing_hardening_advisor {
                    let audit_id_lookup = st_snap
                        .active_audit
                        .as_ref()
                        .or(st_snap.last_audit_result.as_ref())
                        .map(|a| a.audit_id.clone())
                        .unwrap_or_else(|| {
                            format!("hardening-{}", st_snap.hardening_cycles_in_task.max(1))
                        });
                    let audit_hash_lookup = st_snap
                        .active_audit
                        .as_ref()
                        .map(|a| a.effective_content_hash())
                        .unwrap_or_default();
                    if let Some(existing) = advisor.find_matching_hardening_approval(
                        &audit_id_lookup,
                        st_snap.hardening_cycles_in_task.max(1),
                        &audit_hash_lookup,
                    ) {
                        let cid = existing.consultation_id;
                        self.mark_hardening_advisor_approved(existing);
                        st_snap = lock(&self.state).clone();
                        notices.push(format!(
                            "Reused existing valid Hardening advisor approval (#{cid}) for audit `{audit_id_lookup}`."
                        ));
                        acceptance = evaluate_hardening_acceptance(
                            &st_snap,
                            &settings,
                            &self.catalog,
                            &input,
                            false,
                        );
                    } else {
                        match advisor.review_hardening_phase(&st_snap, last_assistant_text, cancel)
                        {
                            crate::advisor_runtime::AuditAdvisorReviewOutcome::Approved {
                                consultation_id,
                                summary,
                                advisor_identity,
                                timestamp_ms,
                                verdict,
                                review_purpose,
                            } => {
                                let audit_id = st_snap
                                    .active_audit
                                    .as_ref()
                                    .or(st_snap.last_audit_result.as_ref())
                                    .map(|a| a.audit_id.clone())
                                    .unwrap_or_else(|| {
                                        format!("hardening-{}", st_snap.hardening_cycles_in_task)
                                    });
                                let approval = AdvisorAuditApproval {
                                    audit_id,
                                    stage: 0,
                                    result_revision: st_snap.hardening_cycles_in_task.max(1),
                                    content_hash: st_snap
                                        .active_audit
                                        .as_ref()
                                        .map(|a| a.effective_content_hash())
                                        .unwrap_or_else(|| {
                                            format!(
                                                "hardening-cycle-{}",
                                                st_snap.hardening_cycles_in_task.max(1)
                                            )
                                        }),
                                    advisor_identity,
                                    consultation_id,
                                    review_purpose,
                                    verdict,
                                    timestamp_ms,
                                    outstanding_objections: Vec::new(),
                                };
                                self.mark_hardening_advisor_approved(approval);
                                st_snap = lock(&self.state).clone();
                                notices.push(format!(
                                    "Hardening advisor review (#{consultation_id}) approved: {summary}"
                                ));
                                acceptance = evaluate_hardening_acceptance(
                                    &st_snap,
                                    &settings,
                                    &self.catalog,
                                    &input,
                                    false,
                                );
                            }
                            crate::advisor_runtime::AuditAdvisorReviewOutcome::Revise {
                                consultation_id,
                                prompt,
                                summary,
                            } => {
                                self.sync_live_snapshot(session, advisor, ralph);
                                notices.push(format!(
                                    "Hardening advisor review (#{consultation_id}) requested revisions before returning to sustained development: {summary}"
                                ));
                                return ReconcileOutcome {
                                    follow_up_prompt: Some(prompt),
                                    notices,
                                    ..ReconcileOutcome::default()
                                };
                            }
                            crate::advisor_runtime::AuditAdvisorReviewOutcome::Paused {
                                reason,
                            } => {
                                if settings.failover.strategy
                                    != crate::failover::FailoverStrategy::Disabled
                                    && !reason.to_ascii_lowercase().contains("standoff")
                                {
                                    let adv_ov = advisor.overview();
                                    let failure = crate::failover::classify_provider_failure(
                                        &adv_ov.settings.provider,
                                        &adv_ov.settings.model,
                                        None,
                                        None,
                                        &reason,
                                        None,
                                        None,
                                        None,
                                    );
                                    if let crate::failover::FailoverOutcome::ApplyTemporaryTeam {
                                        summary: fo_sum,
                                        ..
                                    } = self.handle_role_failover(
                                        crate::failover::FailoverRole::Advisor,
                                        &failure,
                                        false,
                                        session,
                                        advisor,
                                        ralph,
                                        sync_runtime,
                                        cancel,
                                    ) {
                                        notices.push(fo_sum);
                                        if let crate::advisor_runtime::AuditAdvisorReviewOutcome::Approved {
                                            consultation_id,
                                            summary,
                                            advisor_identity,
                                            timestamp_ms,
                                            verdict,
                                            review_purpose,
                                        } = advisor.review_hardening_phase(
                                            &st_snap,
                                            last_assistant_text,
                                            cancel,
                                        ) {
                                            let audit_id = st_snap
                                                .active_audit
                                                .as_ref()
                                                .or(st_snap.last_audit_result.as_ref())
                                                .map(|a| a.audit_id.clone())
                                                .unwrap_or_else(|| {
                                                    format!("hardening-{}", st_snap.hardening_cycles_in_task)
                                                });
                                            let approval = AdvisorAuditApproval {
                                                audit_id,
                                                stage: 0,
                                                result_revision: st_snap.hardening_cycles_in_task.max(1),
                                                content_hash: st_snap
                                                    .active_audit
                                                    .as_ref()
                                                    .map(|a| a.effective_content_hash())
                                                    .unwrap_or_else(|| {
                                                        format!(
                                                            "hardening-cycle-{}",
                                                            st_snap.hardening_cycles_in_task.max(1)
                                                        )
                                                    }),
                                                advisor_identity,
                                                consultation_id,
                                                review_purpose,
                                                verdict,
                                                timestamp_ms,
                                                outstanding_objections: Vec::new(),
                                            };
                                            self.mark_hardening_advisor_approved(approval);
                                            st_snap = lock(&self.state).clone();
                                            notices.push(format!(
                                                "Replacement hardening advisor review (#{consultation_id}) independently approved: {summary}"
                                            ));
                                            acceptance = evaluate_hardening_acceptance(
                                                &st_snap,
                                                &settings,
                                                &self.catalog,
                                                &input,
                                                false,
                                            );
                                        }
                                    }
                                }
                                if !acceptance.satisfied {
                                    self.pause(Some(reason.clone()));
                                    self.sync_session_label(session);
                                    self.sync_live_snapshot(session, advisor, ralph);
                                    notices.push(reason);
                                    return ReconcileOutcome {
                                        paused: true,
                                        notices,
                                        ..ReconcileOutcome::default()
                                    };
                                }
                            }
                        }
                    }
                }

                if acceptance.satisfied {
                    // 2.4.0 Deterministic Git checkpoint & authorized remote publication
                    // for verified hardening completion (zero Jev calls, zero redundant
                    // advisor approval — reuses the already-verified hardening approval!).
                    if settings.git.mode != crate::git_auto::GitAutomationMode::Manual {
                        let cp_key = format!(
                            "hardening-{}-{}",
                            st_snap.hardening_cycles_in_task,
                            st_snap
                                .active_audit
                                .as_ref()
                                .map_or("cycle", |a| a.audit_id.as_str())
                        );
                        let cp_out = self.run_git_checkpoint(
                            crate::git_auto::GitCheckpointTrigger::HardeningComplete,
                            &cp_key,
                            Some("fix: verified hardening complete"),
                            advisor,
                            false,
                            false,
                        );
                        if !matches!(
                            cp_out,
                            crate::git_auto::GitOperationOutcome::Disabled
                                | crate::git_auto::GitOperationOutcome::SkippedNotGitRepo
                                | crate::git_auto::GitOperationOutcome::SkippedNoChanges
                        ) {
                            notices.push(cp_out.summary());
                        }
                        if settings.git.mode == crate::git_auto::GitAutomationMode::VerifiedPublish
                        {
                            let pub_out = self.run_git_publish(advisor, false, false, true);
                            if !matches!(
                                pub_out,
                                crate::git_auto::GitOperationOutcome::Disabled
                                    | crate::git_auto::GitOperationOutcome::SkippedNotGitRepo
                                    | crate::git_auto::GitOperationOutcome::AlreadyPublished { .. }
                            ) {
                                notices.push(pub_out.summary());
                            }
                        }
                    }

                    let prev_sid = session.agent().session_id();
                    if let Err(err) = self.on_checkpoint(
                        DecisionTrigger::HardeningComplete,
                        active_ctx_pct,
                        effective_code_changes,
                        false,
                        false,
                        session,
                        advisor,
                        ralph,
                        sync_runtime,
                    ) {
                        notices.push(format!("Hardening completion checkpoint error: {err}"));
                    }
                    let rotated = session.agent().session_id() != prev_sid;
                    let st_after = lock(&self.state).clone();
                    if st_after.phase == LifecyclePhase::Implementation {
                        let prompt = self.build_ralph_continuation_prompt(session, ralph);
                        let dispatch_id = prompt.as_ref().map(|p| {
                            let tx_id = st_after
                                .history
                                .back()
                                .map(|h| format!("h-{}", h.id))
                                .unwrap_or_else(|| format!("impl-{}", now_millis()));
                            self.stage_pending_dispatch(
                                tx_id,
                                LifecyclePhase::Implementation,
                                st_after.active_profile.clone(),
                                p.clone(),
                                "returning to sustained development after verified hardening"
                                    .to_owned(),
                            )
                        });
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            rotated,
                            transitioned: true,
                            transitioned_to_implementation: true,
                            follow_up_prompt: prompt,
                            dispatch_id,
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                    if st_after.pending_transition.is_some() {
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            rotated,
                            awaiting_user_approval: true,
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                    if st_after.paused {
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            rotated,
                            paused: true,
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                }

                // Hardening still incomplete: plan continuation (background wait, bounded follow-up, or pause).
                match self.plan_phase_continuation(session, advisor, ralph, made_progress) {
                    ContinuationAction::ContinuePhase { mut prompt, reason } => {
                        let commits_note = self.hardening_corrective_commits_summary(&st_snap);
                        if !commits_note.is_empty() {
                            prompt.push_str("\n\nExisting Corrective Work:");
                            prompt.push_str(&commits_note);
                        }
                        notices.push(format!("Auto Mode continuing Hardening: {reason}"));
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            rotated: pre_transitioned,
                            transitioned: pre_transitioned,
                            follow_up_prompt: Some(prompt),
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                    ContinuationAction::WaitForBackground { reason, .. } => {
                        notices.push(reason);
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            waiting_for_background: true,
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                    ContinuationAction::PauseWithReason { reason } => {
                        notices.push(format!("Auto Mode paused: {reason}"));
                        self.sync_live_snapshot(session, advisor, ralph);
                        return ReconcileOutcome {
                            paused: true,
                            notices,
                            ..ReconcileOutcome::default()
                        };
                    }
                    ContinuationAction::PhaseComplete => {
                        let prev_sid = session.agent().session_id();
                        let _ = self.on_checkpoint(
                            DecisionTrigger::HardeningComplete,
                            active_ctx_pct,
                            effective_code_changes,
                            false,
                            false,
                            session,
                            advisor,
                            ralph,
                            sync_runtime,
                        );
                        let rotated = session.agent().session_id() != prev_sid;
                        if lock(&self.state).phase == LifecyclePhase::Implementation {
                            let prompt = self.build_ralph_continuation_prompt(session, ralph);
                            self.sync_live_snapshot(session, advisor, ralph);
                            return ReconcileOutcome {
                                rotated,
                                transitioned: true,
                                transitioned_to_implementation: true,
                                follow_up_prompt: prompt,
                                notices,
                                ..ReconcileOutcome::default()
                            };
                        }
                    }
                    ContinuationAction::Idle => {}
                }
            }
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                notices,
                ..ReconcileOutcome::default()
            };
        }

        // -------------------------------------------------------------------
        // Phase 4: Implementation / Planning / Architecture / SpecialistEscalation
        if matches!(
            source,
            ReconcileSource::Resume
                | ReconcileSource::ApprovalCommitted
                | ReconcileSource::ProfileReapplied
        ) {
            if st_snap.phase == LifecyclePhase::Implementation
                && let Some(ralph_rt) = ralph
                && let Some(prof) = settings.profiles.get(&st_snap.active_profile)
            {
                let ralph_st = self.inspect_ralph_status(Some(ralph_rt), &st_snap, &settings);
                let should_restore = matches!(
                    ralph_st,
                    RalphLifecycleStatus::Suspended { .. }
                        | RalphLifecycleStatus::Active {
                            owned_by_other_session: true,
                            ..
                        }
                ) || (prof.ralph_enabled
                    && matches!(ralph_st, RalphLifecycleStatus::NotYetCreated));
                if should_restore {
                    let obj = st_snap.original_objective.clone();
                    if let Ok((created, resumed)) = self.ensure_ralph_loop(
                        ralph_rt,
                        prof,
                        &session.agent().session_id(),
                        &obj,
                        &mut notices,
                    ) && (created.is_some() || resumed.is_some())
                    {
                        let mut st = lock(&self.state);
                        st.suspended_ralph_loop = None;
                        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                        self.invalidate_ralph_cache();
                    }
                }
            }
            let prompt = self.build_ralph_continuation_prompt(session, ralph);
            let dispatch_id = prompt.as_ref().map(|p| {
                self.stage_pending_dispatch(
                    format!("resume-impl-{}", now_millis()),
                    st_snap.phase,
                    st_snap.active_profile.clone(),
                    p.clone(),
                    "continuing active Ralph mission".to_owned(),
                )
            });
            self.sync_live_snapshot(session, advisor, ralph);
            return ReconcileOutcome {
                follow_up_prompt: prompt,
                dispatch_id,
                notices,
                ..ReconcileOutcome::default()
            };
        }

        if matches!(source, ReconcileSource::PostTurn { .. }) {
            // 2.4.0 Deterministic Git checkpoint & authorized publication during
            // sustained development (strictly off during read-only audits; zero Jev calls!).
            if !turn_failed
                && !st_snap.phase.is_audit()
                && settings.git.mode != crate::git_auto::GitAutomationMode::Manual
            {
                let git_trigger = if ralph_cur
                    .as_ref()
                    .is_some_and(|l| l.status == LoopStatus::Active)
                {
                    crate::git_auto::GitCheckpointTrigger::RalphIteration
                } else {
                    crate::git_auto::GitCheckpointTrigger::VerifiedMilestone
                };
                let trigger_key = format!("turn-{}-iter-{}", st_snap.turn_counter, ralph_iter);
                let cp_out =
                    self.run_git_checkpoint(git_trigger, &trigger_key, None, advisor, false, false);
                if matches!(
                    cp_out,
                    crate::git_auto::GitOperationOutcome::Committed { .. }
                        | crate::git_auto::GitOperationOutcome::PausedAmbiguousOwnership { .. }
                        | crate::git_auto::GitOperationOutcome::PausedSecretsDetected { .. }
                ) {
                    notices.push(cp_out.summary());
                }
                if settings.git.mode == crate::git_auto::GitAutomationMode::VerifiedPublish
                    && matches!(
                        cp_out,
                        crate::git_auto::GitOperationOutcome::Committed { .. }
                    )
                {
                    let pub_out = self.run_git_publish(advisor, false, false, false);
                    if !matches!(
                        pub_out,
                        crate::git_auto::GitOperationOutcome::Disabled
                            | crate::git_auto::GitOperationOutcome::SkippedNotGitRepo
                            | crate::git_auto::GitOperationOutcome::AlreadyPublished { .. }
                    ) {
                        notices.push(pub_out.summary());
                    }
                }
            }

            let audit_due = is_periodic_audit_due_with_context(
                &settings,
                &st_snap,
                &AuditEvaluationContext {
                    ralph_iteration: ralph_iter,
                    verified_changed_code_files: effective_code_changes,
                    milestone_completed: false,
                    milestone_key: cur_git_commit.as_deref(),
                    release_readiness: false,
                    current_git_commit: cur_git_commit.as_deref(),
                    unchanged_since_last_audit: unchanged_since_audit,
                    has_critical_finding: st_snap
                        .audit_findings
                        .iter()
                        .any(|f| !f.resolved && f.severity.eq_ignore_ascii_case("critical")),
                    now_ms: now_millis(),
                },
            );
            let trigger = if audit_due.is_some() {
                Some(DecisionTrigger::AuditTriggered)
            } else if st_snap.consecutive_failures
                >= settings.escalation.consecutive_failures_threshold
                || st_snap.unproductive_turns >= settings.escalation.unproductive_turns_threshold
            {
                Some(DecisionTrigger::RepeatedFailure)
            } else if active_ctx_pct.is_some_and(|p| p >= settings.rotation.compact_at_percent) {
                Some(DecisionTrigger::ContextPressure)
            } else if ralph_cur
                .as_ref()
                .is_some_and(|l| l.status == LoopStatus::Active)
            {
                Some(DecisionTrigger::RalphIterationComplete)
            } else {
                None
            };
            if let Some(trigger) = trigger {
                let prev_sid = session.agent().session_id();
                let prev_phase = st_snap.phase;
                if let Err(err) = self.on_checkpoint(
                    trigger,
                    active_ctx_pct,
                    effective_code_changes,
                    false,
                    false,
                    session,
                    advisor,
                    ralph,
                    sync_runtime,
                ) {
                    notices.push(format!("Auto Mode checkpoint skipped: {err}"));
                }
                let rotated = session.agent().session_id() != prev_sid;
                let st_after = lock(&self.state).clone();
                if st_after.paused || st_after.phase.is_terminal_or_halted() {
                    self.sync_live_snapshot(session, advisor, ralph);
                    return ReconcileOutcome {
                        rotated,
                        paused: st_after.paused,
                        notices,
                        ..ReconcileOutcome::default()
                    };
                }
                if st_after.pending_transition.is_some() {
                    self.sync_live_snapshot(session, advisor, ralph);
                    return ReconcileOutcome {
                        rotated,
                        awaiting_user_approval: true,
                        notices,
                        ..ReconcileOutcome::default()
                    };
                }
                if st_after.phase == LifecyclePhase::IndependentAuditStage1
                    && prev_phase != LifecyclePhase::IndependentAuditStage1
                {
                    let prompt = format!(
                        "{} Begin Independent Audit Stage 1 now. Follow the isolated Stage 1 audit brief above and report your independent engineering assessment grounded in direct inspection of the repository.",
                        crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                    );
                    let tx_id = st_after
                        .history
                        .back()
                        .map(|h| format!("h-{}", h.id))
                        .unwrap_or_else(|| format!("audit1-{}", now_millis()));
                    let dispatch_id = self.stage_pending_dispatch(
                        tx_id,
                        LifecyclePhase::IndependentAuditStage1,
                        st_after.active_profile.clone(),
                        prompt.clone(),
                        "starting Independent Audit Stage 1".to_owned(),
                    );
                    self.sync_live_snapshot(session, advisor, ralph);
                    return ReconcileOutcome {
                        rotated,
                        transitioned: true,
                        follow_up_prompt: Some(prompt),
                        dispatch_id: Some(dispatch_id),
                        notices,
                        ..ReconcileOutcome::default()
                    };
                }
                if st_after.phase == LifecyclePhase::Hardening
                    && prev_phase != LifecyclePhase::Hardening
                {
                    let prompt = self
                        .build_hardening_kickoff_for_active_audit()
                        .unwrap_or_else(|| {
                            format!(
                                "{} Enter feature-freeze hardening now: resolve the confirmed audit findings without adding unrelated scope, and run fresh verification checks.",
                                crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                            )
                        });
                    let tx_id = st_after
                        .history
                        .back()
                        .map(|h| format!("h-{}", h.id))
                        .unwrap_or_else(|| format!("hardening-{}", now_millis()));
                    let dispatch_id = self.stage_pending_dispatch(
                        tx_id,
                        LifecyclePhase::Hardening,
                        st_after.active_profile.clone(),
                        prompt.clone(),
                        "entering hardening".to_owned(),
                    );
                    self.sync_live_snapshot(session, advisor, ralph);
                    return ReconcileOutcome {
                        rotated,
                        transitioned: true,
                        follow_up_prompt: Some(prompt),
                        dispatch_id: Some(dispatch_id),
                        notices,
                        ..ReconcileOutcome::default()
                    };
                }
                self.sync_live_snapshot(session, advisor, ralph);
                return ReconcileOutcome {
                    rotated,
                    transitioned: st_after.phase != prev_phase,
                    notices,
                    ..ReconcileOutcome::default()
                };
            }
        }

        self.sync_live_snapshot(session, advisor, ralph);
        ReconcileOutcome {
            notices,
            ..ReconcileOutcome::default()
        }
    }

    /// Injects a custom [`DecisionBackend`] (used by tests and offline simulations).
    pub fn set_decision_backend_override(&self, backend: Option<Arc<dyn DecisionBackend>>) {
        *lock(&self.backend_override) = backend;
        *lock(&self.engine) = None;
    }

    /// Cancels any in-flight classification, summarization, or transition.
    pub fn cancel(&self) -> bool {
        if let Some(token) = lock(&self.active_cancel).as_ref() {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Reloads two-layer config store when project `/trust` changes, preserving
    /// any active CLI `-auto=...` or `/auto mode` session override.
    pub fn reload_trust(&self, project_trusted: bool) {
        let store = AutoStore::load(&self.agent_dir, Some(&self.workspace_root), project_trusted);
        let store_mode = store.settings().mode;
        let project_sets_mode = project_trusted && store.project_keys().contains("mode");
        *lock(&self.store) = store;
        let current_source = lock(&self.mode_source).clone();
        if let Some(cli_mode) = self.cli_mode_override {
            self.mode_atomic
                .store(encode_mode(cli_mode), Ordering::Release);
        } else if !matches!(
            current_source.as_str(),
            "session-override" | "resumed-mission"
        ) {
            self.mode_atomic
                .store(encode_mode(store_mode), Ordering::Release);
            *lock(&self.mode_source) = if project_sets_mode {
                "project-config".to_owned()
            } else {
                "global-config".to_owned()
            };
        }
        *lock(&self.engine) = None;
    }

    /// Returns effective merged [`AutoSettings`].
    pub fn settings(&self) -> AutoSettings {
        let mut s = lock(&self.store).settings();
        s.mode = self.mode();
        s
    }

    /// Reads the underlying [`AutoStore`].
    pub fn with_store<T>(&self, read: impl FnOnce(&AutoStore) -> T) -> T {
        read(&lock(&self.store))
    }

    /// Mutates the [`AutoStore`], persists atomically, updates the fast-path
    /// mode flag, and invalidates cached decision engine state.
    pub fn edit_store<T>(
        &self,
        edit: impl FnOnce(&mut AutoStore) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut store = lock(&self.store);
        let result = edit(&mut store);
        if result.is_ok() {
            let current_source = lock(&self.mode_source).clone();
            if self.cli_mode_override.is_none()
                && !matches!(
                    current_source.as_str(),
                    "session-override" | "resumed-mission" | "cli-override"
                )
            {
                let new_mode = store.settings().mode;
                self.mode_atomic
                    .store(encode_mode(new_mode), Ordering::Release);
            }
            *lock(&self.engine) = None;
        }
        result
    }

    /// Switches operating mode (`Manual`, `Assisted`, `Full`) and saves it in `scope`.
    pub fn set_mode(&self, scope: Scope, mode: OperatingMode) -> Result<(), String> {
        self.edit_store(|store| store.set(scope, "mode", json!(mode.as_str())))?;
        let store_effective = lock(&self.store).settings().mode;
        // Apply the user's requested mode immediately even if a trusted project
        // layer shadows global `mode` (marking the truthful source).
        self.mode_atomic.store(encode_mode(mode), Ordering::Release);
        *lock(&self.mode_source) = if store_effective == mode {
            match scope {
                Scope::Project => "project-config".to_owned(),
                Scope::Global => "global-config".to_owned(),
            }
        } else {
            "session-override".to_owned()
        };
        let phase_title = {
            let mut st = lock(&self.state);
            if mode == OperatingMode::Manual {
                self.cancel();
                st.pending_transition = None;
                st.last_effective_mode = Some(OperatingMode::Manual);
            } else {
                st.last_effective_mode = Some(mode);
            }
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            st.phase.title()
        };
        if mode == OperatingMode::Manual {
            self.clear_pending_approval_activity(phase_title);
        }
        self.record_session_event("mode_change", json!({ "mode": mode.as_str() }));
        Ok(())
    }

    /// Sets mode for this session only without altering saved `auto.json`.
    pub fn set_session_mode(&self, mode: OperatingMode) {
        self.set_session_mode_with_source(mode, "session-override");
    }

    /// Sets session-only operating mode with an explicit `mode_source` label
    /// (for example `"resumed-mission"` when restoring an active Auto Mode mission).
    pub fn set_session_mode_with_source(&self, mode: OperatingMode, source: &str) {
        self.mode_atomic.store(encode_mode(mode), Ordering::Release);
        *lock(&self.mode_source) = source.to_owned();
        if mode == OperatingMode::Manual {
            self.cancel();
            let phase_title = {
                let mut st = lock(&self.state);
                st.pending_transition = None;
                st.phase.title()
            };
            self.clear_pending_approval_activity(phase_title);
        } else {
            let mut st = lock(&self.state);
            if st.last_effective_mode != Some(mode) {
                st.last_effective_mode = Some(mode);
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            }
        }
    }

    /// Reloads global and trusted-project `auto.json` from disk so external
    /// configuration updates (e.g. `goshcoder auto profiles set` or scripts)
    /// are detected without restarting the process. Preserves any active
    /// session/CLI operating mode override.
    pub fn reload_config_from_disk(&self) -> AutoSettings {
        let project_trusted = lock(&self.store).project_trusted();
        let store = AutoStore::load(&self.agent_dir, Some(&self.workspace_root), project_trusted);
        for warning in store.warnings() {
            self.notices.push(NOTICE_KIND, warning.clone());
        }
        let store_mode = store.settings().mode;
        let project_sets_mode = project_trusted && store.project_keys().contains("mode");
        *lock(&self.store) = store;
        let current_source = lock(&self.mode_source).clone();
        if self.cli_mode_override.is_none()
            && !matches!(
                current_source.as_str(),
                "session-override" | "resumed-mission"
            )
        {
            self.mode_atomic
                .store(encode_mode(store_mode), Ordering::Release);
            *lock(&self.mode_source) = if project_sets_mode {
                "project-config".to_owned()
            } else {
                "global-config".to_owned()
            };
        }
        *lock(&self.engine) = None;
        self.settings()
    }

    /// Synchronizes the live session name with the current Auto Mode phase and
    /// active profile so TUI headers, sidebars, and `/status` never show stale
    /// lifecycle phases (Section 13). Preserves explicit non-`Auto:` user names.
    pub fn sync_session_label(&self, session: &SessionRuntime) {
        if !self.is_active() {
            return;
        }
        let st = lock(&self.state).clone();
        self.sync_session_label_for_state(session, &st);
    }

    /// Lightweight change-detection key for the 60 FPS TUI title/panel sync.
    pub fn live_label_key(
        &self,
    ) -> (
        bool,
        LifecyclePhase,
        String,
        bool,
        Option<LifecyclePhase>,
        usize,
    ) {
        let active = self.is_active();
        if !active {
            return (false, LifecyclePhase::Idle, String::new(), false, None, 0);
        }
        let st = lock(&self.state);
        (
            true,
            st.phase,
            st.active_profile.clone(),
            st.paused,
            st.pre_pause_phase,
            st.history.len(),
        )
    }

    /// Live formatted session title when Auto Mode is active and out of `Idle`.
    pub fn active_session_label(&self) -> Option<String> {
        if !self.is_active() {
            return None;
        }
        let st = lock(&self.state);
        if st.phase == LifecyclePhase::Idle && st.active_profile.is_empty() {
            return None;
        }
        Some(format_active_session_label(
            st.phase,
            &st.active_profile,
            st.paused,
            st.pre_pause_phase,
        ))
    }

    /// Detects any disagreement between the currently configured `auto.json`
    /// active profile and the live/persisted runtime role assignments.
    pub fn detect_profile_drift(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
    ) -> ProfileDriftReport {
        let (model, thinking, _, _) = session.agent().model_and_streaming_meta();
        let adv_ov = advisor.overview();
        let eff_exec_ref = if model.provider.is_empty() {
            String::new()
        } else {
            format!("{}/{}", model.provider, model.id)
        };
        let eff_adv = if adv_ov.settings.enabled && adv_ov.settings.target().is_configured() {
            Some((
                format!(
                    "{}/{}",
                    adv_ov.settings.provider.trim(),
                    adv_ov.settings.model.trim()
                ),
                adv_ov.settings.thinking.trim().to_owned(),
            ))
        } else {
            None
        };
        let eff_arb = if adv_ov.settings.enabled && adv_ov.settings.arbitrator.is_active() {
            Some((
                format!(
                    "{}/{}",
                    adv_ov.settings.arbitrator.provider.trim(),
                    adv_ov.settings.arbitrator.model.trim()
                ),
                adv_ov.settings.arbitrator.thinking.trim().to_owned(),
            ))
        } else {
            None
        };
        self.detect_profile_drift_against(
            &eff_exec_ref,
            &thinking,
            eff_adv.as_ref().map(|(r, t)| (r.as_str(), t.as_str())),
            eff_arb.as_ref().map(|(r, t)| (r.as_str(), t.as_str())),
        )
    }

    /// Pure drift comparison against explicit effective runtime strings (usable
    /// for both live TUI sessions and persisted session inspection from CLI).
    pub fn detect_profile_drift_against(
        &self,
        effective_executor_ref: &str,
        effective_executor_thinking: &str,
        effective_advisor: Option<(&str, &str)>,
        effective_arbitrator: Option<(&str, &str)>,
    ) -> ProfileDriftReport {
        let settings = self.settings();
        let st = lock(&self.state).clone();
        let active_name = st.active_profile.clone();
        let in_active_audit =
            st.phase.is_audit() || st.pre_pause_phase.is_some_and(|p| p.is_audit());

        let format_ref_think = |r: &str, th: &str| -> String {
            if r.trim().is_empty() {
                "unselected".to_owned()
            } else if th.trim().is_empty() {
                r.trim().to_owned()
            } else {
                format!("{} [{}]", r.trim(), th.trim().to_ascii_uppercase())
            }
        };
        let eff_exec_str = format_ref_think(effective_executor_ref, effective_executor_thinking);
        let eff_adv_str = effective_advisor
            .map(|(r, t)| format_ref_think(r, t))
            .unwrap_or_else(|| "off".to_owned());
        let eff_arb_str = effective_arbitrator
            .map(|(r, t)| format_ref_think(r, t))
            .unwrap_or_else(|| "off".to_owned());

        let Some(base_prof) = (!active_name.is_empty())
            .then(|| settings.profiles.get(&active_name))
            .flatten()
        else {
            return ProfileDriftReport {
                active_profile: active_name,
                configured_executor: "none".to_owned(),
                effective_executor: eff_exec_str,
                configured_advisor: "none".to_owned(),
                effective_advisor: eff_adv_str,
                configured_arbitrator: "none".to_owned(),
                effective_arbitrator: eff_arb_str,
                in_active_audit,
                diffs: Vec::new(),
            };
        };
        let effective_prof_owned = st
            .active_failover
            .as_ref()
            .filter(|af| !af.awaiting_user_approval && af.original_profile == active_name)
            .map(|af| af.apply_to_profile(base_prof));
        let prof = effective_prof_owned.as_ref().unwrap_or(base_prof);

        let cfg_exec_ref = prof.executor.reference();
        let cfg_exec_thinking = if prof.executor.thinking.trim().is_empty() {
            llm::THINKING_MEDIUM.to_owned()
        } else {
            self.catalog
                .resolve_model(&cfg_exec_ref)
                .map(|r| stream::clamp_thinking_level(&r.model, prof.executor.thinking.trim()))
                .unwrap_or_else(|_| prof.executor.thinking.trim().to_owned())
        };
        let cfg_exec_str = format_ref_think(&cfg_exec_ref, &cfg_exec_thinking);

        let cfg_adv = (prof.advisor_enabled)
            .then(|| prof.advisor.as_ref().filter(|t| t.is_configured()))
            .flatten();
        let cfg_adv_str = cfg_adv
            .map(|t| format_ref_think(&t.reference(), &t.thinking))
            .unwrap_or_else(|| "off".to_owned());

        let cfg_arb = (prof.arbitrator_enabled)
            .then(|| prof.arbitrator.as_ref().filter(|t| t.is_configured()))
            .flatten();
        let cfg_arb_str = cfg_arb
            .map(|t| format_ref_think(&t.reference(), &t.thinking))
            .unwrap_or_else(|| "off".to_owned());

        let mut diffs = Vec::new();
        let exec_model_differs = !cfg_exec_ref.is_empty()
            && !effective_executor_ref.trim().is_empty()
            && !effective_executor_ref
                .trim()
                .eq_ignore_ascii_case(&cfg_exec_ref);
        let exec_think_differs = !cfg_exec_ref.is_empty()
            && !effective_executor_ref.trim().is_empty()
            && !effective_executor_thinking.trim().is_empty()
            && !effective_executor_thinking
                .trim()
                .eq_ignore_ascii_case(&cfg_exec_thinking);
        if exec_model_differs || exec_think_differs {
            let eff_prov = effective_executor_ref
                .split('/')
                .next()
                .unwrap_or("")
                .trim();
            let billing_changes = !eff_prov.is_empty()
                && !prof.executor.provider.trim().eq_ignore_ascii_case(eff_prov)
                && crate::auto_config::is_billing_change(
                    &self.catalog,
                    &RoleTarget::new(eff_prov, "unknown", "", None),
                    &prof.executor,
                );
            diffs.push(RoleAssignmentDiff {
                role: "Executor".to_owned(),
                configured: cfg_exec_str.clone(),
                effective: eff_exec_str.clone(),
                billing_changes,
                affects_audit_independence: in_active_audit && exec_model_differs,
            });
        }

        if let Some(cfg_a) = cfg_adv {
            let cfg_ref = cfg_a.reference();
            let eff_ref = effective_advisor.map(|(r, _)| r).unwrap_or("");
            if !eff_ref.eq_ignore_ascii_case(&cfg_ref) {
                diffs.push(RoleAssignmentDiff {
                    role: "Advisor".to_owned(),
                    configured: cfg_adv_str.clone(),
                    effective: eff_adv_str.clone(),
                    billing_changes: false,
                    affects_audit_independence: false,
                });
            }
        } else if effective_advisor.is_some() {
            diffs.push(RoleAssignmentDiff {
                role: "Advisor".to_owned(),
                configured: "off".to_owned(),
                effective: eff_adv_str.clone(),
                billing_changes: false,
                affects_audit_independence: false,
            });
        }

        if let Some(cfg_b) = cfg_arb {
            let cfg_ref = cfg_b.reference();
            let eff_ref = effective_arbitrator.map(|(r, _)| r).unwrap_or("");
            if !eff_ref.eq_ignore_ascii_case(&cfg_ref) {
                diffs.push(RoleAssignmentDiff {
                    role: "Arbitrator".to_owned(),
                    configured: cfg_arb_str.clone(),
                    effective: eff_arb_str.clone(),
                    billing_changes: false,
                    affects_audit_independence: false,
                });
            }
        } else if effective_arbitrator.is_some() {
            diffs.push(RoleAssignmentDiff {
                role: "Arbitrator".to_owned(),
                configured: "off".to_owned(),
                effective: eff_arb_str.clone(),
                billing_changes: false,
                affects_audit_independence: false,
            });
        }

        ProfileDriftReport {
            active_profile: active_name,
            configured_executor: cfg_exec_str,
            effective_executor: eff_exec_str,
            configured_advisor: cfg_adv_str,
            effective_advisor: eff_adv_str,
            configured_arbitrator: cfg_arb_str,
            effective_arbitrator: eff_arb_str,
            in_active_audit,
            diffs,
        }
    }

    /// Strictly validates a target profile's executor, advisor, arbitrator,
    /// provider availability, model resolution, reasoning capability, and
    /// authentication BEFORE mutating live session state.
    ///
    /// Never silently falls back to a previous provider or metered API billing.
    pub fn validate_profile_for_switch(
        &self,
        profile: &EngineeringProfile,
    ) -> Result<(llm::Model, String, Vec<String>), String> {
        let mut warnings = Vec::new();
        let (model, thinking) = self.resolve_executor_model(&profile.executor)?;
        if let Some(retired) = self.catalog.retired_login(&model.provider) {
            return Err(format!(
                "executor {}/{} cannot be used: {retired}",
                model.provider, model.id
            ));
        }
        // For external coding agents (Codex CLI, Claude Code, Muse Code, ACP),
        // verify the agent binary is installed/reachable (or a test bridge driver is registered).
        if agents::is_agent_api(&model.api) {
            let env_lookup = |name: &str| self.catalog.environment_value(name);
            let prog = agents::program(&model.provider);
            let driver_installed =
                agents::bridge().is_some_and(|b| b.handles_provider(&model.provider));
            let bin_found = match model.provider.as_str() {
                "codex-cli" => crate::agents_codex::find_binary(env_lookup).is_some(),
                "claude-code" => crate::agents_claude::find_binary(env_lookup).is_some(),
                "muse-code" => crate::agents_muse::find_binary(env_lookup).is_some(),
                _ if !prog.is_empty() => agents::find_on_path(prog, &env_lookup).is_some(),
                _ => true,
            };
            if !bin_found && !driver_installed {
                return Err(format!(
                    "coding agent provider `{}` binary (`{prog}`) is not installed or not on PATH; refusing to switch or silently fall back to another provider",
                    model.provider
                ));
            }
            if self.catalog.auth_overview(&model.provider).active.is_none() && !driver_installed {
                return Err(format!(
                    "coding agent provider `{}` is not available/authenticated in GoshCoder catalog",
                    model.provider
                ));
            }
        }
        if !profile.executor.thinking.trim().is_empty()
            && !profile
                .executor
                .thinking
                .trim()
                .eq_ignore_ascii_case(&thinking)
        {
            let supported = stream::supported_thinking_levels(&model).join(", ");
            warnings.push(format!(
                "Executor {}/{}: requested reasoning `{}` clamped to effective `{}` (supported: {supported})",
                model.provider, model.id, profile.executor.thinking, thinking
            ));
        }
        if profile.advisor_enabled
            && let Some(ref adv) = profile.advisor
            && adv.is_configured()
        {
            let adv_ref = adv.reference();
            let resolved = match adv.auth {
                Some(mech) => self.catalog.resolve_model_requiring(&adv_ref, mech),
                None => self.catalog.resolve_model(&adv_ref),
            };
            if let Err(err) = resolved {
                return Err(format!(
                    "advisor target `{adv_ref}` failed pre-switch validation: {err}"
                ));
            }
        }
        if profile.arbitrator_enabled
            && let Some(ref arb) = profile.arbitrator
            && arb.is_configured()
        {
            let arb_ref = arb.reference();
            let resolved = match arb.auth {
                Some(mech) => self.catalog.resolve_model_requiring(&arb_ref, mech),
                None => self.catalog.resolve_model(&arb_ref),
            };
            if let Err(err) = resolved {
                return Err(format!(
                    "arbitrator target `{arb_ref}` failed pre-switch validation: {err}"
                ));
            }
        }
        Ok((model, thinking, warnings))
    }

    /// Re-applies the currently persisted `active_profile`'s executor model,
    /// thinking level, advisor override, and session label to the live runtime.
    ///
    /// Returns `Err` without mutating the active executor if the configured
    /// profile fails validation (never silently falls back to a stale metered model).
    pub fn apply_active_profile(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        sync_runtime: &dyn Fn(),
    ) -> Result<(), String> {
        let (profile_name, active_failover) = {
            let st = lock(&self.state);
            (st.active_profile.clone(), st.active_failover.clone())
        };
        if !profile_name.is_empty()
            && let Some(base_prof) = self.settings().profiles.get(&profile_name)
        {
            let overlaid = active_failover
                .as_ref()
                .filter(|af| !af.awaiting_user_approval && af.original_profile == profile_name)
                .map(|af| af.apply_to_profile(base_prof));
            let prof = overlaid.as_ref().unwrap_or(base_prof);
            let (model, thinking, warnings) = self.validate_profile_for_switch(prof)?;
            for w in warnings {
                self.notices.push(NOTICE_KIND, w);
            }
            session.agent().set_model(model);
            session.agent().set_thinking_level(thinking);
            let _ = advisor.apply_profile_override(prof);
        }
        self.sync_session_label(session);
        sync_runtime();
        Ok(())
    }

    /// Explicitly reloads `auto.json` from disk, validates provider/model/reasoning/auth,
    /// and safely reassigns engineering roles within an existing active or paused mission.
    ///
    /// - Preserves mission state, budgets, completed findings, consultation history,
    ///   Git state, and Ralph iteration counts.
    /// - When replacing an interrupted auditor during an active/paused audit (or when
    ///   `force_restart_audit` is true), preserves audit independence by archiving
    ///   incomplete evidence & session non-destructively and opening a fresh isolated
    ///   Stage 1 audit session on the new auditor WITHOUT double-incrementing unique
    ///   `audits_in_task`.
    /// - Never silently falls back to the previous provider or metered API billing on error.
    #[allow(clippy::too_many_arguments)]
    pub fn reapply_active_profile(
        &self,
        profile_override: Option<&str>,
        force_restart_audit: bool,
        auto_resume: bool,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
    ) -> Result<ProfileReapplyOutcome, String> {
        let _guard = self.transition_lock.try_lock().map_err(|_| {
            "Another Auto Mode transition is already in progress; try again once it completes."
                .to_owned()
        })?;
        let settings = self.reload_config_from_disk();
        let st_before = lock(&self.state).clone();
        let target_profile_name = profile_override
            .map(crate::auto_config::sanitize_profile_name)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                (!st_before.active_profile.is_empty()).then(|| st_before.active_profile.clone())
            })
            .or_else(|| {
                if st_before.phase.is_audit()
                    || st_before.pre_pause_phase.is_some_and(|p| p.is_audit())
                {
                    settings.resolved_audit_profile().map(str::to_owned)
                } else {
                    settings.resolved_return_profile().map(str::to_owned)
                }
            })
            .ok_or_else(|| {
                "No active or configured profile to reapply; specify a profile name or configure `auto.json`."
                    .to_owned()
            })?;
        let profile = settings
            .profiles
            .get(&target_profile_name)
            .cloned()
            .ok_or_else(|| {
                format!("Profile `{target_profile_name}` does not exist in reloaded `auto.json`.")
            })?;

        // Validate provider, model, reasoning capability, and auth BEFORE any mutation!
        let (new_model, eff_thinking, validation_warnings) =
            self.validate_profile_for_switch(&profile)?;
        for w in &validation_warnings {
            self.notices.push(NOTICE_KIND, w.clone());
        }

        // Flush any unwatermarked metered spend from the outgoing executor before switching.
        self.flush_executor_usage(session);
        self.sync_advisor_usage(advisor, &session.agent().session_id());

        let (old_model, old_thinking, _, _) = session.agent().model_and_streaming_meta();
        let previous_executor = if old_model.provider.is_empty() {
            "unselected".to_owned()
        } else if old_thinking.is_empty() {
            format!("{}/{}", old_model.provider, old_model.id)
        } else {
            format!(
                "{}/{} [{}]",
                old_model.provider,
                old_model.id,
                old_thinking.to_ascii_uppercase()
            )
        };
        let new_executor_ref = format!("{}/{}", new_model.provider, new_model.id);
        let new_executor = format!("{new_executor_ref} [{}]", eff_thinking.to_ascii_uppercase());
        let executor_changed = !old_model.provider.eq_ignore_ascii_case(&new_model.provider)
            || !old_model.id.eq_ignore_ascii_case(&new_model.id);

        let effective_phase = match (st_before.phase, st_before.pre_pause_phase) {
            (LifecyclePhase::Paused | LifecyclePhase::Blocked, Some(prev)) => prev,
            (p, _) => p,
        };
        let in_audit = effective_phase.is_audit();
        // If Stage 1 is ALREADY validly completed on disk, reassigning the
        // executor without `--restart-audit` preserves the completed Stage 1
        // result and applies the new auditor for Stage 2 reconciliation rather
        // than discarding completed Stage 1 work!
        let stage1_already_completed = effective_phase == LifecyclePhase::IndependentAuditStage1
            && st_before
                .active_audit
                .as_ref()
                .is_some_and(AuditResultRecord::is_completed_stage1);
        let needs_independent_restart =
            in_audit && (force_restart_audit || (executor_changed && !stage1_already_completed));

        if needs_independent_restart {
            let source_session_id = session.agent().session_id();
            let source_session_path = session.path().map(|p| p.to_string_lossy().into_owned());
            let authoritative = self.capture_authoritative_state(
                session,
                advisor,
                ralph,
                LifecyclePhase::IndependentAuditStage1,
                &target_profile_name,
            );
            let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
            let diff_excerpt = git_diff_stat(&self.workspace_root);
            let mut stage1_prompt =
                build_audit_stage1_prompt(&authoritative, &[], "", "", &diff_excerpt, &redactor);
            let reuse_audit_id = st_before
                .active_audit
                .as_ref()
                .map(|a| a.audit_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "audit-{}-{}",
                        st_before.task_id.max(1),
                        st_before.audits_in_task.max(1)
                    )
                });
            if !settings.audit.two_stage_independent {
                stage1_prompt.push('\n');
                stage1_prompt.push_str(&audit_result_contract_instructions(
                    &reuse_audit_id,
                    1,
                    authoritative.git_commit.trim(),
                ));
            }
            let seed_msg = llm::Message::User(llm::UserMessage::text(stage1_prompt, now_millis()));
            let label = format_active_session_label(
                LifecyclePhase::IndependentAuditStage1,
                &target_profile_name,
                !auto_resume && st_before.paused,
                (!auto_resume && st_before.paused)
                    .then_some(LifecyclePhase::IndependentAuditStage1),
            );
            let handle = session
                .rotate_to_fresh_session(
                    Some(seed_msg),
                    Some((new_model.clone(), eff_thinking.clone())),
                    Some(label),
                )
                .map_err(|e| {
                    format!(
                        "failed opening fresh independent audit session on {new_executor_ref}: {e}"
                    )
                })?;
            let new_sid = handle
                .as_ref()
                .map(|h| h.id.clone())
                .unwrap_or_else(|| session.agent().session_id());
            let archived_session_id = Some(source_session_id.clone());

            let _ = advisor.apply_profile_override(&profile);

            let st_committed = {
                let mut st = lock(&self.state);
                // Archive incomplete audit evidence non-destructively.
                let prev_rec = st.active_audit.take();
                let attempt_rec = ArchivedAuditAttempt {
                    audit_id: reuse_audit_id.clone(),
                    stage: prev_rec.as_ref().map_or(1, |r| r.stage),
                    archived_at_ms: now_millis(),
                    previous_auditor: previous_executor.clone(),
                    replacement_auditor: new_executor.clone(),
                    reason: "auditor reassigned via profile reapply; restarted independently"
                        .to_owned(),
                    previous_session_id: Some(source_session_id.clone()),
                    narrative_excerpt: prev_rec
                        .as_ref()
                        .map(|r| r.raw_narrative_excerpt.clone())
                        .unwrap_or_default(),
                    confirmed_findings_count: prev_rec
                        .as_ref()
                        .map_or(0, |r| r.confirmed_findings.len()),
                    suspected_findings_count: prev_rec
                        .as_ref()
                        .map_or(0, |r| r.suspected_findings.len()),
                };
                st.push_archived_audit_attempt(attempt_rec);
                let archived_sess = ArchivedSessionRecord {
                    session_id: source_session_id.clone(),
                    session_path: source_session_path.unwrap_or_default(),
                    archived_at_ms: now_millis(),
                    reason: format!("auditor-reassigned: {previous_executor} -> {new_executor}"),
                    phase_at_archive: effective_phase.as_str().to_owned(),
                    profile_at_archive: st.active_profile.clone(),
                    handover_id: format!("audit-restart-{}", now_millis()),
                    successor_session_id: Some(new_sid),
                };
                st.push_archived_session(archived_sess);
                // Preserve unique audit cycle count (`audits_in_task`) — record as restart/attempt!
                if st.audits_in_task == 0 {
                    st.audits_in_task = 1;
                }
                st.audit_attempts_in_task = st.audit_attempts_in_task.saturating_add(1);
                st.audit_restarts_in_task = st.audit_restarts_in_task.saturating_add(1);
                st.audit_stage1_report = None;
                st.audit_stage1_result = None;
                st.pending_stage_dispatch = None;
                st.stage_state = StageLifecycleState::Incomplete;
                st.active_audit = Some(AuditResultRecord::new_in_progress(
                    reuse_audit_id,
                    1,
                    authoritative.git_commit.clone(),
                ));
                st.audit_start_advisor_consultations = advisor.overview().totals.consultations;
                st.decisions_in_session = 0;
                st.summarizations_in_session = 0;
                st.executor_msg_watermark_session = Some(session.agent().session_id());
                st.executor_msg_watermark_count = 0;
                st.active_profile = target_profile_name.clone();
                if auto_resume || !st.paused {
                    st.paused = false;
                    st.pause_reason = None;
                    st.pre_pause_phase = None;
                    st.phase = LifecyclePhase::IndependentAuditStage1;
                } else {
                    st.pre_pause_phase = Some(LifecyclePhase::IndependentAuditStage1);
                    st.phase = LifecyclePhase::Paused;
                    st.pause_reason = Some(format!(
                        "Reapplied profile `{target_profile_name}` ({new_executor}); incomplete audit archived and fresh Independent Audit Stage 1 staged. Run `/auto resume` to begin."
                    ));
                }
                if self.is_active() {
                    st.last_effective_mode = Some(self.mode());
                }
                let hist_entry = DecisionHistoryEntry {
                    id: 0,
                    timestamp_ms: now_millis(),
                    trigger: "profile_reapply".to_owned(),
                    category: st
                        .current_category
                        .map_or("independent_audit", |c| c.as_str())
                        .to_owned(),
                    complexity: st.current_complexity.unwrap_or(4),
                    risk: st.current_risk.map_or("high", |r| r.as_str()).to_owned(),
                    selected_profile: target_profile_name.clone(),
                    confidence: 0.0,
                    jev_confidence: None,
                    jev_recommendation: "user-profile-reapply".to_owned(),
                    confidence_kind: "user-override".to_owned(),
                    applied_threshold: None,
                    decision_authority: DecisionAuthority::UserOverride,
                    jev_recommendation_status: "profile-reapplied".to_owned(),
                    policy_outcome: "profile-reapplied-audit-restarted".to_owned(),
                    from_phase: effective_phase.as_str().to_owned(),
                    to_phase: LifecyclePhase::IndependentAuditStage1.as_str().to_owned(),
                    from_profile: st_before.active_profile.clone(),
                    to_profile: target_profile_name.clone(),
                    context_strategy: ContextStrategy::FreshSession.as_str().to_owned(),
                    succeeded: true,
                    rationale: format!(
                        "Safely reassigned auditor from {previous_executor} to {new_executor}; archived incomplete audit evidence and opened fresh isolated Stage 1 session (unique audit cycle count preserved at {}).",
                        st.audits_in_task
                    ),
                    budget_note: format!("metered=${:.4}", st.budgets.total_metered_cost_usd()),
                };
                st.push_history(hist_entry);
                save_workspace_state(&self.agent_dir, &self.workspace_root, &st)?;
                st.clone()
            };
            self.sync_session_label_for_state(session, &st_committed);
            sync_runtime();
            self.sync_live_snapshot(session, advisor, ralph);
            let follow_up_prompt = (!st_committed.paused).then(|| {
                format!(
                    "{} Begin Independent Audit Stage 1 now on the reassigned auditor ({new_executor}). Follow the isolated Stage 1 audit brief above and report your independent engineering assessment grounded in direct inspection of the repository.",
                    crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                )
            });
            let pause_note = if st_committed.paused {
                " Mission remains paused; run `/auto resume` (or start with `-continue -auto=full` and `/auto resume`) to begin Stage 1."
            } else {
                " Starting fresh Independent Audit Stage 1 now."
            };
            let msg = format!(
                "Reapplied profile `{target_profile_name}`: reassigned auditor {previous_executor} -> {new_executor}. Archived incomplete audit session `{}` and evidence; preserved mission state, budgets, findings, consultation history, Git state, Ralph counts, and unique audit cycle count ({}).{pause_note}",
                crate::sessionlog::short_id(&source_session_id),
                st_committed.audits_in_task
            );
            return Ok(ProfileReapplyOutcome {
                profile_name: target_profile_name,
                previous_executor,
                new_executor,
                effective_thinking: eff_thinking,
                restarted_independent_audit: true,
                archived_session_id,
                follow_up_prompt,
                message: msg,
            });
        }

        // Non-audit or same-auditor profile reapplication: switch in place cleanly,
        // preserving session, mission, budgets, findings, consultation history, Git & Ralph!
        session.agent().set_model(new_model);
        session.agent().set_thinking_level(eff_thinking.clone());
        let _ = session.sync();
        let _ = advisor.apply_profile_override(&profile);

        let st_committed = {
            let mut st = lock(&self.state);
            st.active_profile = target_profile_name.clone();
            if auto_resume && st.paused {
                st.paused = false;
                st.pause_reason = None;
                st.phase = st
                    .pre_pause_phase
                    .take()
                    .unwrap_or(LifecyclePhase::Implementation);
            }
            if self.is_active() {
                st.last_effective_mode = Some(self.mode());
            }
            let hist_entry = DecisionHistoryEntry {
                id: 0,
                timestamp_ms: now_millis(),
                trigger: "profile_reapply".to_owned(),
                category: st
                    .current_category
                    .map_or("project_continuation", |c| c.as_str())
                    .to_owned(),
                complexity: st.current_complexity.unwrap_or(3),
                risk: st
                    .current_risk
                    .map_or("moderate", |r| r.as_str())
                    .to_owned(),
                selected_profile: target_profile_name.clone(),
                confidence: 0.0,
                jev_confidence: None,
                jev_recommendation: "user-profile-reapply".to_owned(),
                confidence_kind: "user-override".to_owned(),
                applied_threshold: None,
                decision_authority: DecisionAuthority::UserOverride,
                jev_recommendation_status: "profile-reapplied".to_owned(),
                policy_outcome: "profile-reapplied".to_owned(),
                from_phase: st_before.phase.as_str().to_owned(),
                to_phase: st.phase.as_str().to_owned(),
                from_profile: st_before.active_profile.clone(),
                to_profile: target_profile_name.clone(),
                context_strategy: ContextStrategy::Continue.as_str().to_owned(),
                succeeded: true,
                rationale: format!(
                    "Validated and reapplied profile `{target_profile_name}` ({previous_executor} -> {new_executor}) while preserving mission state, budgets, findings, consultations, Git state, and Ralph counts."
                ),
                budget_note: format!("metered=${:.4}", st.budgets.total_metered_cost_usd()),
            };
            st.push_history(hist_entry);
            save_workspace_state(&self.agent_dir, &self.workspace_root, &st)?;
            st.clone()
        };
        self.sync_session_label_for_state(session, &st_committed);
        sync_runtime();
        self.sync_live_snapshot(session, advisor, ralph);
        let msg = format!(
            "Reapplied profile `{target_profile_name}`: {previous_executor} -> {new_executor}. Preserved mission state, budgets, findings, consultation history, Git state, and Ralph iteration counts."
        );
        Ok(ProfileReapplyOutcome {
            profile_name: target_profile_name,
            previous_executor,
            new_executor,
            effective_thinking: eff_thinking,
            restarted_independent_audit: false,
            archived_session_id: None,
            follow_up_prompt: None,
            message: msg,
        })
    }

    fn sync_session_label_for_state(&self, session: &SessionRuntime, st: &PersistedAutoState) {
        if st.phase == LifecyclePhase::Idle && st.active_profile.is_empty() {
            return;
        }
        let existing = session.name().unwrap_or_default();
        if !existing.is_empty() && !existing.starts_with("Auto:") {
            return;
        }
        let label = format_active_session_label(
            st.phase,
            &st.active_profile,
            st.paused,
            st.pre_pause_phase,
        );
        if existing != label {
            let _ = session.set_name(label);
        }
    }

    /// Pauses automatic transitions while preserving active state and pre-pause phase.
    pub fn pause(&self, reason: Option<String>) {
        let mut st = lock(&self.state);
        st.paused = true;
        st.pause_reason = reason.or_else(|| Some("paused by user".to_owned()));
        st.stage_state = StageLifecycleState::PausedOrBlocked;
        if !st.phase.is_terminal_or_halted() {
            st.pre_pause_phase = Some(st.phase);
            st.phase = LifecyclePhase::Paused;
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.record_session_event("paused", json!({ "reason": st.pause_reason }));
        drop(st);
        self.clear_pending_approval_activity("Paused");
    }

    /// Marks the active task as explicitly Blocked (will not silently resume).
    pub fn block(&self, reason: String) {
        let mut st = lock(&self.state);
        st.paused = true;
        st.pause_reason = Some(reason.clone());
        st.stage_state = StageLifecycleState::PausedOrBlocked;
        if !st.phase.is_terminal_or_halted() {
            st.pre_pause_phase = Some(st.phase);
            st.phase = LifecyclePhase::Blocked;
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.record_session_event("blocked", json!({ "reason": reason }));
        drop(st);
        self.clear_pending_approval_activity("Blocked");
    }

    /// Cancels the active Auto Mode task cleanly; cancelled tasks stay cancelled
    /// until explicitly resumed/reset.
    pub fn cancel_task(&self, reason: Option<String>) {
        self.cancel();
        let mut st = lock(&self.state);
        st.paused = false;
        st.pause_reason = reason.or_else(|| Some("cancelled by user".to_owned()));
        st.pre_pause_phase = None;
        st.pending_transition = None;
        if let Some(ref mut audit) = st.active_audit
            && !audit.status.is_valid_submitted_outcome()
        {
            audit.status = AuditCompletionStatus::Interrupted;
        }
        st.phase = LifecyclePhase::Cancelled;
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.record_session_event("cancelled", json!({ "reason": st.pause_reason }));
        drop(st);
        self.clear_pending_approval_activity("Cancelled");
    }

    /// Resumes Auto Mode from a paused, blocked, or cancelled state.
    pub fn resume(&self) {
        let mut st = lock(&self.state);
        st.paused = false;
        st.pause_reason = None;
        st.consecutive_no_progress_continuations = 0;
        st.hardening_continuation_turns = 0;
        match st.phase {
            LifecyclePhase::Paused | LifecyclePhase::Blocked => {
                st.phase = st.pre_pause_phase.take().unwrap_or_else(|| {
                    if st.original_objective.is_empty() {
                        LifecyclePhase::Idle
                    } else {
                        LifecyclePhase::Implementation
                    }
                });
            }
            LifecyclePhase::Cancelled => {
                st.pre_pause_phase = None;
                st.phase = LifecyclePhase::Idle;
            }
            _ => {}
        }
        if self.is_active() {
            st.last_effective_mode = Some(self.mode());
        }
        let phase_title = st.phase.title();
        let has_pending = st.pending_transition.is_some();
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.record_session_event("resumed", json!({ "phase": st.phase.as_str() }));
        drop(st);
        if !has_pending {
            self.clear_pending_approval_activity(phase_title);
        }
    }

    /// Resumes Auto Mode with live runtime handles:
    /// 1. Recovers existing 2.3.2 sessions paused purely on low Jev confidence
    ///    after all blocking hardening findings were verified and closed,
    ///    deterministically transitioning to the configured return profile and
    ///    resuming the suspended Ralph mission without repeating hardening.
    /// 2. Detects profile drift during active audits (refusing to silently mix
    ///    auditor models or fall back to metered billing; pass `reapply_profile = true`
    ///    via `resume_with_options` to archive incomplete evidence and restart cleanly).
    /// 3. Resumes incomplete hardening or interrupted audit sessions cleanly.
    pub fn resume_with_session(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> Result<ResumeOutcome, String> {
        self.resume_with_options(false, session, advisor, ralph, sync_advisor)
    }

    /// Resumes Auto Mode with optional explicit profile reapplication (`--reapply-profile`).
    ///
    /// Reconciles authoritative persisted state BEFORE dispatching work so
    /// already-completed stages (such as a completed Stage 1 awaiting advisor
    /// review or Stage 2 transition) are NEVER repeated or redispatched.
    pub fn resume_with_options(
        &self,
        reapply_profile: bool,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> Result<ResumeOutcome, String> {
        if reapply_profile {
            let outcome = self.reapply_active_profile(
                None,
                false,
                true,
                session,
                advisor,
                ralph,
                sync_advisor,
            )?;
            if let Some(prompt) = outcome.follow_up_prompt {
                let phase_now = lock(&self.state).phase;
                let prof_now = lock(&self.state).active_profile.clone();
                let did = self.stage_pending_dispatch(
                    format!("reapply-{}", now_millis()),
                    phase_now,
                    prof_now,
                    prompt.clone(),
                    format!(
                        "profile `{}` reapplied ({})",
                        outcome.profile_name, outcome.new_executor
                    ),
                );
                return Ok(ResumeOutcome {
                    message: outcome.message,
                    continuation: ContinuationAction::ContinuePhase {
                        prompt,
                        reason: format!(
                            "profile `{}` reapplied ({})",
                            outcome.profile_name, outcome.new_executor
                        ),
                    },
                    transitioned_to_implementation: false,
                    dispatch_id: Some(did),
                    notices: Vec::new(),
                });
            }
            let (cancel, _cancel_guard) = self.arm_cancellation();
            let rec = self.reconcile_lifecycle(
                ReconcileSource::ProfileReapplied,
                "",
                true,
                session,
                advisor,
                ralph,
                sync_advisor,
                &cancel,
            );
            let continuation = if let Some(prompt) = rec.follow_up_prompt {
                ContinuationAction::ContinuePhase {
                    prompt,
                    reason: format!(
                        "reconciled {} after profile reapply",
                        lock(&self.state).phase.title()
                    ),
                }
            } else if rec.waiting_for_background {
                ContinuationAction::WaitForBackground {
                    job_ids: self
                        .background
                        .monitored_running_jobs()
                        .into_iter()
                        .map(|j| j.id)
                        .collect(),
                    reason: "Waiting for background verification".to_owned(),
                }
            } else if rec.paused {
                ContinuationAction::PauseWithReason {
                    reason: lock(&self.state)
                        .pause_reason
                        .clone()
                        .unwrap_or_else(|| "paused".to_owned()),
                }
            } else {
                ContinuationAction::Idle
            };
            return Ok(ResumeOutcome {
                message: outcome.message,
                continuation,
                transitioned_to_implementation: rec.transitioned_to_implementation,
                dispatch_id: rec.dispatch_id,
                notices: rec.notices,
            });
        }

        let settings = self.settings();
        let st_snap = lock(&self.state).clone();
        if st_snap
            .detect_paused_verified_hardening_recovery()
            .is_some()
        {
            let mut st_eval = st_snap.clone();
            st_eval.paused = false;
            st_eval.pause_reason = None;
            st_eval.phase = LifecyclePhase::Hardening;
            st_eval.pre_pause_phase = None;
            let input = self.build_classification_input(
                "Recover 2.3.2 paused-low-confidence verified hardening session",
                DecisionTrigger::HardeningComplete,
                &st_eval,
                session,
                advisor,
                ralph,
                None,
            );
            let acceptance =
                evaluate_hardening_acceptance(&st_eval, &settings, &self.catalog, &input, true);
            if acceptance.satisfied {
                {
                    let mut st = lock(&self.state);
                    st.paused = false;
                    st.pause_reason = None;
                    st.phase = LifecyclePhase::Hardening;
                    st.pre_pause_phase = None;
                    st.hardening_resolution_submitted = true;
                    st.hardening_advisor_reviewed = true;
                    let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                }
                let plan = build_deterministic_hardening_complete_plan(
                    &st_eval,
                    &settings,
                    &input,
                    &acceptance,
                    None,
                    Some("recovered 2.3.2 paused-low-confidence hardening session"),
                    settings.decision.model.clone(),
                    0,
                    0,
                    0.0,
                );
                let notices = self.execute_plan(&plan, session, advisor, ralph, sync_advisor)?;
                self.invalidate_ralph_cache();
                self.sync_live_snapshot(session, advisor, ralph);
                let target_prof = plan
                    .effective_profile
                    .as_deref()
                    .unwrap_or("configured return profile");
                let summary = if notices.is_empty() {
                    format!(
                        "Recovered verified 2.3.2 hardening session deterministically: all blocking findings are resolved with evidence. Activated return profile `{target_prof}` without repeating hardening."
                    )
                } else {
                    format!(
                        "Recovered verified 2.3.2 hardening session deterministically (return profile `{target_prof}`):\n{}",
                        notices.join("\n")
                    )
                };
                return Ok(ResumeOutcome {
                    message: summary,
                    continuation: ContinuationAction::PhaseComplete,
                    transitioned_to_implementation: true,
                    dispatch_id: None,
                    notices: Vec::new(),
                });
            }
        }

        // Guard audit independence: if the configured audit profile's executor changed
        // during an INCOMPLETE audit session, do NOT silently mix models or keep the old one.
        // If Stage 1 is already validly completed on disk, preserve it and apply the updated
        // executor cleanly for Stage 2 reconciliation!
        let effective_phase_before = match (st_snap.phase, st_snap.pre_pause_phase) {
            (LifecyclePhase::Paused | LifecyclePhase::Blocked, Some(prev)) => prev,
            (p, _) => p,
        };
        let stage1_already_completed = effective_phase_before
            == LifecyclePhase::IndependentAuditStage1
            && st_snap
                .active_audit
                .as_ref()
                .is_some_and(AuditResultRecord::is_completed_stage1);
        let drift = self.detect_profile_drift(session, advisor);
        if drift.affects_audit_independence() && !stage1_already_completed {
            let reason = format!(
                "Profile drift detected during active audit (configured: {}, effective session: {}). Run `/auto profile reapply --resume` (or `/auto resume --reapply-profile`) to archive incomplete audit evidence and restart Independent Audit Stage 1 cleanly on the updated auditor.",
                drift.configured_executor, drift.effective_executor
            );
            self.pause(Some(reason.clone()));
            self.sync_session_label(session);
            self.sync_live_snapshot(session, advisor, ralph);
            return Ok(ResumeOutcome {
                message: reason.clone(),
                continuation: ContinuationAction::PauseWithReason { reason },
                transitioned_to_implementation: false,
                dispatch_id: None,
                notices: Vec::new(),
            });
        }

        // Validate & apply active profile BEFORE unpausing so failures never silently fall back!
        // Skip direct `apply_active_profile` when the active profile is incompatible with the
        // effective phase (e.g., 2.3.5 Hardening stuck on `audit`) or a pending override is
        // queued; `reconcile_lifecycle` immediately below will atomically reconcile it!
        advisor.clear_unavailable_cooldowns();
        let settings_now = self.settings();
        let needs_safe_profile_reconcile = st_snap
            .detect_mismatched_profile_phase_recovery(&settings_now)
            .is_some();
        if !needs_safe_profile_reconcile
            && let Err(err) = self.apply_active_profile(session, advisor, sync_advisor)
        {
            let reason = format!(
                "Cannot resume: configured profile `{}` failed validation ({err}); keeping mission paused without falling back to a previous provider or metered API.",
                st_snap.active_profile
            );
            self.pause(Some(reason.clone()));
            self.sync_session_label(session);
            self.sync_live_snapshot(session, advisor, ralph);
            return Ok(ResumeOutcome {
                message: reason.clone(),
                continuation: ContinuationAction::PauseWithReason { reason },
                transitioned_to_implementation: false,
                dispatch_id: None,
                notices: Vec::new(),
            });
        }

        self.resume();
        self.sync_session_label(session);
        sync_advisor();
        self.invalidate_ralph_cache();

        // Unified deterministic lifecycle reconciliation: never blindly re-dispatch
        // an already-completed stage!
        let (cancel, _cancel_guard) = self.arm_cancellation();
        let rec = self.reconcile_lifecycle(
            ReconcileSource::Resume,
            "",
            true,
            session,
            advisor,
            ralph,
            sync_advisor,
            &cancel,
        );
        let phase_now = lock(&self.state).phase;
        let continuation = if rec.transitioned_to_implementation {
            if let Some(prompt) = rec.follow_up_prompt {
                ContinuationAction::ContinuePhase {
                    prompt,
                    reason: format!("transitioned to {} and restored mission", phase_now.title()),
                }
            } else {
                ContinuationAction::PhaseComplete
            }
        } else if let Some(prompt) = rec.follow_up_prompt {
            let reason = if rec.transitioned {
                format!("advanced deterministically to {}", phase_now.title())
            } else {
                format!("continuing resumed {}", phase_now.title())
            };
            ContinuationAction::ContinuePhase { prompt, reason }
        } else if rec.waiting_for_background {
            ContinuationAction::WaitForBackground {
                job_ids: self
                    .background
                    .monitored_running_jobs()
                    .into_iter()
                    .map(|j| j.id)
                    .collect(),
                reason: "Waiting for monitored background verification job(s)".to_owned(),
            }
        } else if rec.paused {
            ContinuationAction::PauseWithReason {
                reason: lock(&self.state)
                    .pause_reason
                    .clone()
                    .or_else(|| rec.notices.last().cloned())
                    .unwrap_or_else(|| "paused awaiting operator resolution".to_owned()),
            }
        } else {
            ContinuationAction::Idle
        };

        let msg = if rec.awaiting_user_approval {
            format!(
                "Auto Mode reconciled in {} (Assisted Auto transition staged; run `/auto approve` or `/auto reject`).",
                phase_now.title()
            )
        } else {
            match &continuation {
                ContinuationAction::ContinuePhase { reason, .. } => {
                    format!(
                        "Auto Mode resumed in {} ({reason}); continuing active mission without repeating completed work.",
                        phase_now.title()
                    )
                }
                ContinuationAction::WaitForBackground { job_ids, reason } => {
                    format!(
                        "Auto Mode resumed in {}; waiting for {} active background job(s) ({}): {reason}",
                        phase_now.title(),
                        job_ids.len(),
                        job_ids.join(", ")
                    )
                }
                ContinuationAction::PauseWithReason { reason } => {
                    format!("Auto Mode paused: {reason}")
                }
                ContinuationAction::PhaseComplete | ContinuationAction::Idle => {
                    format!("Auto Mode resumed in {}.", phase_now.title())
                }
            }
        };
        Ok(ResumeOutcome {
            message: msg,
            continuation,
            transitioned_to_implementation: rec.transitioned_to_implementation,
            dispatch_id: rec.dispatch_id,
            notices: rec.notices,
        })
    }

    /// Separates lifecycle retention from execution continuation (Sections 7, 8, 9, 10).
    ///
    /// Called after a turn completes when `on_checkpoint` retained the current
    /// phase (e.g., low-confidence Jev retention or active workload deferral).
    /// Ensures incomplete Hardening or active background verification NEVER
    /// silently returns to an ordinary idle `Ready` prompt while Ralph is
    /// suspended.
    pub fn plan_phase_continuation(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        last_turn_made_progress: bool,
    ) -> ContinuationAction {
        if !self.is_active() {
            return ContinuationAction::Idle;
        }
        self.persist_background_jobs();
        let settings = self.settings();
        let st_snap = lock(&self.state).clone();
        if st_snap.paused
            || st_snap.phase.is_terminal_or_halted()
            || st_snap.pending_transition.is_some()
        {
            return ContinuationAction::Idle;
        }

        // 1. Deliver completed background job results immediately if any finished.
        let unnotified = self.background.unnotified_finished_jobs();
        if !unnotified.is_empty()
            && (st_snap.phase == LifecyclePhase::Hardening || st_snap.phase.is_audit())
        {
            let ids: Vec<String> = unnotified.iter().map(|j| j.id.clone()).collect();
            let mut lines = Vec::new();
            for job in &unnotified {
                let exit_str = job
                    .exit_code
                    .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
                lines.push(format!(
                    "- Job `{}` (`{}`): status={}, exit_code={}, verification={}. {}",
                    job.id,
                    job.display_label(),
                    job.status.as_str(),
                    exit_str,
                    job.verification_status.as_str(),
                    job.completion_result.as_deref().unwrap_or("")
                ));
            }
            self.background.mark_notified(&ids);
            self.persist_background_jobs();
            let prompt = format!(
                "[GoshCoder Background Verification Update]\n\
                 The following monitored background job(s) completed during {}:\n{}\n\n\
                 Inspect the actual results/logs above (never assume pass for unconfirmed exits), \
                 do NOT re-run already-passing suites or duplicate still-running jobs, execute any \
                 remaining required verification checks, and call `{}` once all blocking audit \
                 findings are verified and resolved.",
                st_snap.phase.title(),
                lines.join("\n"),
                HARDENING_RESOLUTION_TOOL_NAME
            );
            return ContinuationAction::ContinuePhase {
                prompt,
                reason: format!("background verification completed ({})", ids.join(", ")),
            };
        }

        // 2. If monitored background jobs are still running, wait efficiently without
        //    spawning duplicate jobs or silently dropping to Ready!
        let monitored = self.background.monitored_running_jobs();
        if !monitored.is_empty() {
            let ids: Vec<String> = monitored.iter().map(|j| j.id.clone()).collect();
            let first_label = monitored[0].display_label();
            let reason = if monitored.len() == 1 {
                format!("Waiting for background job `{first_label}` to finish before continuing")
            } else {
                format!(
                    "Waiting for {} background jobs (`{first_label}`, …) to finish before continuing",
                    monitored.len()
                )
            };
            self.activity.set_role(
                RoleId::BackgroundJobs,
                ActivityState::WaitingForBackgroundProcess,
                first_label.clone(),
                "Waiting for completion before continuing",
                Some(reason.clone()),
                Some(monitored[0].timeout_seconds),
            );
            self.activity.set_role(
                RoleId::Executor,
                ActivityState::WaitingForBackgroundProcess,
                "",
                format!("Waiting for {first_label}"),
                Some(reason.clone()),
                Some(monitored[0].timeout_seconds),
            );
            return ContinuationAction::WaitForBackground {
                job_ids: ids,
                reason,
            };
        }

        // 3. Phase-specific autonomous continuation (independent of suspended Ralph).
        if st_snap.phase == LifecyclePhase::Hardening {
            let input = self.build_classification_input(
                "Evaluate hardening continuation",
                DecisionTrigger::HardeningComplete,
                &st_snap,
                session,
                advisor,
                ralph,
                None,
            );
            let acceptance =
                evaluate_hardening_acceptance(&st_snap, &settings, &self.catalog, &input, false);
            if acceptance.satisfied {
                return ContinuationAction::PhaseComplete;
            }
            if acceptance.pause_required {
                let reason = format!(
                    "Hardening cannot exit automatically: {}",
                    acceptance.missing_requirements.join("; ")
                );
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                return ContinuationAction::PauseWithReason { reason };
            }
            if let Some(budget_err) =
                check_total_budget(&st_snap.budgets, &settings.budgets.total_task)
            {
                let reason = format!("Hardening paused: {budget_err}");
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                return ContinuationAction::PauseWithReason { reason };
            }

            // Check unmonitored external agent background jobs explicitly (Section 10).
            let unmonitored = self.background.unmonitored_external_jobs();
            let (turns_now, no_progress_now) = {
                let mut st = lock(&self.state);
                st.hardening_continuation_turns = st.hardening_continuation_turns.saturating_add(1);
                if last_turn_made_progress {
                    st.consecutive_no_progress_continuations = 0;
                } else {
                    st.consecutive_no_progress_continuations =
                        st.consecutive_no_progress_continuations.saturating_add(1);
                }
                let out = (
                    st.hardening_continuation_turns,
                    st.consecutive_no_progress_continuations,
                );
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                out
            };

            if turns_now > settings.max_hardening_continuation_turns {
                let reason = format!(
                    "Hardening reached autonomous continuation limit ({}/{}); remaining requirements: {}",
                    turns_now.saturating_sub(1),
                    settings.max_hardening_continuation_turns,
                    acceptance.missing_requirements.join("; ")
                );
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                return ContinuationAction::PauseWithReason { reason };
            }
            if no_progress_now >= 3 {
                let reason = if !unmonitored.is_empty() {
                    let labels: Vec<String> =
                        unmonitored.iter().map(|j| j.display_label()).collect();
                    format!(
                        "Hardening paused after {no_progress_now} check-ins with no observable progress while unmonitored external background job(s) ({}) remain open (external provider does not expose PID or exit notifications). Remaining requirements: {}",
                        labels.join(", "),
                        acceptance.missing_requirements.join("; ")
                    )
                } else {
                    format!(
                        "Hardening paused after {no_progress_now} consecutive continuation turns with no observable file, test, or finding progress. Remaining requirements: {}",
                        acceptance.missing_requirements.join("; ")
                    )
                };
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                return ContinuationAction::PauseWithReason { reason };
            }

            let open_findings_list: Vec<String> = st_snap
                .audit_findings
                .iter()
                .filter(|f| !f.resolved && f.blocking)
                .take(12)
                .map(|f| format!("- [{}] {}: {}", f.finding_id, f.severity, f.summary))
                .collect();
            let unmonitored_note = if unmonitored.is_empty() {
                String::new()
            } else {
                let items: Vec<String> = unmonitored
                    .iter()
                    .map(|j| {
                        format!(
                            "- `{}` ({}): {}",
                            j.display_label(),
                            j.provider,
                            j.monitoring_limitation.as_deref().unwrap_or(
                                "provider does not expose PID or out-of-turn exit notifications"
                            )
                        )
                    })
                    .collect();
                format!(
                    "\nUnmonitored external background task(s):\n{}\nCheck their status/output explicitly before assuming completion.\n",
                    items.join("\n")
                )
            };
            let findings_section = if open_findings_list.is_empty() {
                "All blocking findings are marked resolved; complete the remaining verification/review requirements below.".to_owned()
            } else {
                format!(
                    "Open blocking findings ({}):\n{}",
                    st_snap.open_blocking_findings_count(),
                    open_findings_list.join("\n")
                )
            };
            let prompt = format!(
                "[GoshCoder Hardening Continuation {turns_now}/{}]\n\
                 Hardening phase remains active and incomplete (Ralph is suspended until hardening exit criteria pass).\n\n\
                 Missing exit requirements:\n- {}\n\n\
                 {findings_section}{unmonitored_note}\n\
                 Instructions:\n\
                 1. Continue directly from current commits and working tree — do NOT restart already-completed passing tests or duplicate running background jobs.\n\
                 2. Finish remaining fixes and verification checks with real command evidence.\n\
                 3. Once all blocking findings are fixed and verified, call `{}` with concrete resolution and verification evidence.",
                settings.max_hardening_continuation_turns,
                acceptance.missing_requirements.join("\n- "),
                HARDENING_RESOLUTION_TOOL_NAME
            );
            return ContinuationAction::ContinuePhase {
                prompt,
                reason: format!(
                    "hardening incomplete ({} missing requirement(s), turn {turns_now}/{})",
                    acceptance.missing_requirements.len(),
                    settings.max_hardening_continuation_turns
                ),
            };
        }

        ContinuationAction::Idle
    }

    /// Marks any unmonitored external jobs from `session_id` resolved when the
    /// executor has subsequently recorded fresh passing checks.
    pub fn reconcile_unmonitored_external_jobs_if_verified(&self, advisor: &AdvisorRuntime) {
        if !advisor.has_fresh_passing_checks() {
            return;
        }
        let unmonitored = self.background.unmonitored_external_jobs();
        if unmonitored.is_empty() {
            return;
        }
        for job in unmonitored {
            let _ = self.background.complete(
                &job.id,
                crate::background::BackgroundJobStatus::Completed,
                Some(0),
                crate::background::BackgroundVerificationStatus::Passed,
                "Confirmed complete via subsequent fresh passing verification checks.",
            );
            self.background.mark_notified(std::slice::from_ref(&job.id));
        }
        self.persist_background_jobs();
    }

    /// Sets or clears explicit user profile or phase overrides.
    ///
    /// Validates the requested profile (existence, provider/auth/reasoning
    /// readiness, and phase compatibility) immediately, clearly distinguishing
    /// a requested/validated pending override from an applied override.
    pub fn set_override(
        &self,
        profile: Option<String>,
        phase: Option<LifecyclePhase>,
    ) -> Result<String, String> {
        let settings = self.settings();
        let current_phase = lock(&self.state).phase;
        let current_active = lock(&self.state).active_profile.clone();
        if profile.is_none() && phase.is_none() {
            let mut st = lock(&self.state);
            st.user_override_profile = None;
            st.user_override_phase = None;
            st.override_state = None;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            self.invalidate_cache();
            return Ok("Cleared Auto Mode overrides; normal policy selection restored.".to_owned());
        }
        let target_phase = phase.unwrap_or(current_phase);
        if let Some(ref p) = profile {
            let Some(prof) = settings.profiles.get(p) else {
                let reason = format!("unknown engineering profile {p:?}");
                self.record_rejected_override(profile.clone(), phase, &reason);
                return Err(reason);
            };
            if let Err(compat_err) =
                validate_profile_phase_compatibility(target_phase, prof, &settings)
            {
                self.record_rejected_override(profile.clone(), phase, &compat_err);
                return Err(compat_err);
            }
            if let Err(val_err) = self.validate_profile_for_switch(prof) {
                self.record_rejected_override(profile.clone(), phase, &val_err);
                return Err(val_err);
            }
        }
        let already_applied = profile.as_deref().is_none_or(|p| p == current_active)
            && phase.is_none_or(|ph| ph == current_phase);
        let now = now_millis();
        let scope_phase = if target_phase.is_audit() || target_phase == LifecyclePhase::Hardening {
            Some(target_phase)
        } else {
            None
        };
        let status = if already_applied {
            OverrideStatus::Applied
        } else {
            OverrideStatus::Validated
        };
        let ov_state = UserProfileOverrideState {
            requested_profile: profile.clone(),
            requested_phase: phase,
            status,
            scope_phase,
            requested_at_ms: now,
            applied_at_ms: already_applied.then_some(now),
            reason: (!already_applied)
                .then_some("validated; queued for next safe execution boundary".to_owned()),
        };
        {
            let mut st = lock(&self.state);
            st.user_override_profile = profile.clone();
            st.user_override_phase = phase;
            st.override_state = Some(ov_state);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.invalidate_cache();
        Ok(if already_applied {
            format!(
                "Override applied: profile={}, phase={} (already active)",
                profile.as_deref().unwrap_or("auto"),
                phase.map_or("auto", LifecyclePhase::as_str)
            )
        } else {
            format!(
                "Override pending (validated): profile={}, phase={} — will apply at the next safe execution boundary (currently running: {}).",
                profile.as_deref().unwrap_or("auto"),
                phase.map_or("auto", LifecyclePhase::as_str),
                if current_active.is_empty() {
                    "none"
                } else {
                    current_active.as_str()
                }
            )
        })
    }

    fn record_rejected_override(
        &self,
        profile: Option<String>,
        phase: Option<LifecyclePhase>,
        reason: &str,
    ) {
        let mut st = lock(&self.state);
        st.override_state = Some(UserProfileOverrideState {
            requested_profile: profile,
            requested_phase: phase,
            status: OverrideStatus::Rejected,
            scope_phase: None,
            requested_at_ms: now_millis(),
            applied_at_ms: None,
            reason: Some(reason.to_owned()),
        });
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    /// Validates and applies `/auto override <profile>` immediately when at a
    /// safe execution boundary (not streaming), or stages it as `Validated`
    /// pending the next safe boundary when a turn or tool is currently running.
    pub fn apply_override_with_session(
        &self,
        profile: Option<String>,
        phase: Option<LifecyclePhase>,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
    ) -> Result<String, String> {
        let msg = self.set_override(profile.clone(), phase)?;
        if profile.is_none() && phase.is_none() {
            self.sync_live_snapshot(session, advisor, ralph);
            return Ok(msg);
        }
        // Do NOT interrupt a running tool or model turn unsafely!
        if session.agent().state().is_streaming {
            self.sync_live_snapshot(session, advisor, ralph);
            return Ok(msg);
        }
        let (switched, notices) =
            self.reconcile_profile_phase_and_override(session, advisor, ralph, sync_runtime)?;
        self.sync_live_snapshot(session, advisor, ralph);
        if switched {
            let st = lock(&self.state).clone();
            let detail = if notices.is_empty() {
                String::new()
            } else {
                format!("\n{}", notices.join("\n"))
            };
            Ok(format!(
                "Override applied atomically: active profile is now `{}` in phase {}.{detail}",
                st.active_profile,
                st.phase.title()
            ))
        } else {
            Ok(msg)
        }
    }

    /// Safe-boundary atomic reconciliation for:
    /// 1. Legacy poisoned `hardeningAdvisorReviewed = true` without bound approval.
    /// 2. Incompatible `(phase, active_profile)` (e.g., 2.3.5 Hardening stuck on `audit`).
    /// 3. Unapplied `Pending` / `Validated` user profile or phase overrides.
    pub fn reconcile_profile_phase_and_override(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
    ) -> Result<(bool, Vec<String>), String> {
        let mut notices = Vec::new();
        let settings = self.settings();

        // 1. Clear unverified legacy pre-implementation hardening advisor marker
        //    so mandatory post-fix independent review is never silently skipped.
        {
            let mut st = lock(&self.state);
            if st.has_unverified_legacy_hardening_advisor_flag() {
                let prev_cid = st.hardening_advisor_consultation_id;
                st.hardening_advisor_reviewed = false;
                st.hardening_advisor_consultation_id = None;
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                notices.push(format!(
                    "Cleared unverified legacy pre-implementation hardening advisor marker (consultation #{}); mandatory independent post-fix review remains required before lifting feature freeze.",
                    prev_cid.map_or_else(|| "?".to_owned(), |id| id.to_string())
                ));
            }
        }

        let st = lock(&self.state).clone();
        if matches!(
            st.phase,
            LifecyclePhase::Idle
                | LifecyclePhase::Completed
                | LifecyclePhase::Cancelled
                | LifecyclePhase::Paused
                | LifecyclePhase::Blocked
        ) {
            return Ok((false, notices));
        }

        // 2. Determine whether current `(phase, active_profile)` is incompatible
        //    OR whether a validated/pending override requests a different profile/phase.
        let active_incompatible = !st.active_profile.is_empty()
            && settings
                .profiles
                .get(&st.active_profile)
                .map(|p| validate_profile_phase_compatibility(st.phase, p, &settings).is_err())
                .unwrap_or(true);
        let pending_ov = st.effective_override_state().filter(|ov| {
            matches!(
                ov.status,
                OverrideStatus::Pending | OverrideStatus::Validated
            ) && (ov
                .requested_profile
                .as_deref()
                .is_some_and(|p| p != st.active_profile)
                || ov.requested_phase.is_some_and(|ph| ph != st.phase))
        });

        if !active_incompatible && pending_ov.is_none() {
            return Ok((false, notices));
        }

        let (target_phase, target_profile_name, is_override_driven, rationale) =
            if active_incompatible {
                // Non-destructive recovery from incompatible profile/phase (e.g. Hardening + audit).
                let preferred_override = pending_ov
                    .as_ref()
                    .and_then(|ov| ov.requested_profile.as_deref())
                    .filter(|name| {
                        settings.profiles.get(*name).is_some_and(|p| {
                            validate_profile_phase_compatibility(st.phase, p, &settings).is_ok()
                        })
                    });
                let resolved = preferred_override
                    .or_else(|| match st.phase {
                        LifecyclePhase::Hardening => settings.resolved_hardening_profile(),
                        LifecyclePhase::IndependentAuditStage1
                        | LifecyclePhase::IndependentAuditStage2 => settings.resolved_audit_profile(),
                        _ => settings
                            .resolved_return_profile()
                            .or(settings.default_profile.as_deref()),
                    })
                    .ok_or_else(|| {
                        format!(
                            "no compatible engineering profile configured to recover {} from incompatible profile `{}`",
                            st.phase.title(),
                            st.active_profile
                        )
                    })?
                    .to_owned();
                let commits_note = self.hardening_corrective_commits_summary(&st);
                let rat = format!(
                    "Non-destructive recovery: reconciled incompatible ({}, `{}`) -> profile `{resolved}` while preserving all completed audit results, approvals, findings, commits, budgets, and Ralph progress.{commits_note}",
                    st.phase.title(),
                    st.active_profile
                );
                (st.phase, resolved, false, rat)
            } else {
                let ov = pending_ov.expect("checked above");
                let target_ph = ov.requested_phase.unwrap_or(st.phase);
                let target_pr = ov
                    .requested_profile
                    .clone()
                    .unwrap_or_else(|| st.active_profile.clone());
                let Some(prof) = settings.profiles.get(&target_pr) else {
                    let err = format!("unknown engineering profile {target_pr:?}");
                    self.record_rejected_override(ov.requested_profile, ov.requested_phase, &err);
                    notices.push(format!("Rejected pending override: {err}"));
                    return Ok((false, notices));
                };
                if let Err(compat_err) =
                    validate_profile_phase_compatibility(target_ph, prof, &settings)
                {
                    self.record_rejected_override(
                        ov.requested_profile,
                        ov.requested_phase,
                        &compat_err,
                    );
                    notices.push(format!(
                        "Rejected incompatible pending override: {compat_err}"
                    ));
                    return Ok((false, notices));
                }
                if let Err(val_err) = self.validate_profile_for_switch(prof) {
                    self.record_rejected_override(
                        ov.requested_profile,
                        ov.requested_phase,
                        &val_err,
                    );
                    return Err(val_err);
                }
                let rat = format!(
                    "Applied validated user override at safe execution boundary: {} (`{}`) -> {} (`{target_pr}`).",
                    st.phase.title(),
                    st.active_profile,
                    target_ph.title()
                );
                (target_ph, target_pr, true, rat)
            };

        let target_prof = settings
            .profiles
            .get(&target_profile_name)
            .ok_or_else(|| format!("target profile `{target_profile_name}` missing from config"))?;
        let context_strategy = if target_profile_name != st.active_profile
            || target_phase != st.phase
            || target_prof.context_policy == ContextStrategy::FreshSession
        {
            ContextStrategy::FreshSession
        } else {
            ContextStrategy::Continue
        };

        let plan = OrchestrationPlan {
            trigger: if is_override_driven {
                DecisionTrigger::ExplicitUserRequest
            } else {
                DecisionTrigger::LifecycleRecovery
            },
            is_continuation: true,
            is_substantive: true,
            category: st
                .current_category
                .unwrap_or(TaskCategory::FeatureFreezeHardening),
            complexity: st.current_complexity.unwrap_or(5),
            risk: st.current_risk.unwrap_or(RiskLevel::High),
            overall_confidence: 0.0,
            jev_confidence: None,
            jev_recommendation: if is_override_driven {
                "user-override-applied".to_owned()
            } else {
                "profile-phase-recovery".to_owned()
            },
            decision_authority: if is_override_driven {
                DecisionAuthority::UserOverride
            } else {
                DecisionAuthority::DeterministicPolicy
            },
            jev_recommendation_status: if is_override_driven {
                "user-override".to_owned()
            } else {
                "deterministic-recovery".to_owned()
            },
            confidence_kind: if is_override_driven {
                "user-override".to_owned()
            } else {
                "deterministic-recovery".to_owned()
            },
            applied_threshold: None,
            recommended_profile: Some(target_profile_name.clone()),
            effective_profile: Some(target_profile_name.clone()),
            target_phase,
            activate_ralph: target_prof.ralph_enabled
                && target_phase == LifecyclePhase::Implementation,
            enable_advisor: target_prof.advisor_enabled,
            context_strategy,
            trigger_audit: false,
            escalate_specialist: false,
            requires_user_approval: false,
            pause_required: false,
            accepted_by_policy: true,
            warnings: Vec::new(),
            rejections: Vec::new(),
            rationale,
            jev_model: settings.decision.model.clone(),
            jev_cached: false,
            jev_duration_ms: 0,
            jev_input_tokens: 0,
            jev_cost_usd: 0.0,
            ..OrchestrationPlan::default()
        };

        let mut tx_notices = self.execute_plan(&plan, session, advisor, ralph, sync_runtime)?;
        notices.append(&mut tx_notices);

        // Update override status cleanly to `Applied` (scoped to phase for protected phases).
        {
            let mut st_mut = lock(&self.state);
            let now = now_millis();
            if st_mut.user_override_profile.as_deref() == Some(target_profile_name.as_str())
                || is_override_driven
            {
                let scope_phase =
                    if target_phase.is_audit() || target_phase == LifecyclePhase::Hardening {
                        Some(target_phase)
                    } else {
                        None
                    };
                st_mut.override_state = Some(UserProfileOverrideState {
                    requested_profile: Some(target_profile_name.clone()),
                    requested_phase: st_mut.user_override_phase,
                    status: OverrideStatus::Applied,
                    scope_phase,
                    requested_at_ms: st_mut
                        .override_state
                        .as_ref()
                        .map_or(now, |o| o.requested_at_ms),
                    applied_at_ms: Some(now),
                    reason: Some("applied atomically at safe execution boundary".to_owned()),
                });
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st_mut);
            }
        }
        Ok((true, notices))
    }

    /// Inspects local git history (read-only) to summarize any corrective commits
    /// already landed since `active_audit.source_revision` so Hardening recovery
    /// verifies existing work rather than repeating completed implementation.
    fn hardening_corrective_commits_summary(&self, st: &PersistedAutoState) -> String {
        if st.phase != LifecyclePhase::Hardening {
            return String::new();
        }
        let Some(base_rev) = st
            .active_audit
            .as_ref()
            .map(|a| a.source_revision.trim())
            .filter(|r| !r.is_empty() && *r != "unknown")
        else {
            return String::new();
        };
        let out = std::process::Command::new("git")
            .args(["log", "--oneline", &format!("{base_rev}..HEAD")])
            .current_dir(&self.workspace_root)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                if lines.is_empty() {
                    String::new()
                } else {
                    format!(
                        " Recognized {} existing corrective commit(s) ahead of audited revision `{base_rev}` (HEAD: {}); inspect and verify existing commits rather than repeating completed fixes.",
                        lines.len(),
                        lines[0]
                    )
                }
            }
            _ => String::new(),
        }
    }

    /// Resets workspace Auto Mode lifecycle state, cache, and counters.
    pub fn reset_state(&self) {
        self.cancel();
        let fresh = PersistedAutoState::default();
        *lock(&self.state) = fresh.clone();
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &fresh);
        self.invalidate_cache();
        self.invalidate_ralph_cache();
        self.clear_pending_approval_activity("Idle");
        self.record_session_event("reset", json!({}));
    }

    pub fn invalidate_cache(&self) {
        if let Some((_, engine)) = lock(&self.engine).as_ref() {
            engine.invalidate_cache();
        }
    }

    /// Returns a copy of persisted state for inspection, history, or tests.
    pub fn state_snapshot(&self) -> PersistedAutoState {
        lock(&self.state).clone()
    }

    #[cfg(test)]
    pub(crate) fn mutate_state_for_test(&self, f: impl FnOnce(&mut PersistedAutoState)) {
        let mut st = lock(&self.state);
        f(&mut st);
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    /// Returns bounded decision history (newest last).
    pub fn history(&self) -> Vec<DecisionHistoryEntry> {
        lock(&self.state).history.iter().cloned().collect()
    }

    /// Returns archived session records (non-destructively preserved).
    pub fn archived_sessions(&self) -> Vec<ArchivedSessionRecord> {
        lock(&self.state)
            .archived_sessions
            .iter()
            .cloned()
            .collect()
    }

    /// Explains the Nth (or latest) decision history entry in plain language.
    pub fn explain_decision(&self, id: Option<u64>) -> Result<String, String> {
        let st = lock(&self.state);
        let entry = match id {
            Some(target) => st.history.iter().find(|e| e.id == target),
            None => st.history.back(),
        };
        entry
            .map(explain_history_entry)
            .ok_or_else(|| "No Auto Mode decisions have been recorded yet.".to_owned())
    }

    /// Exports portable credential-free JSON bundle of profiles & rubric.
    pub fn export_bundle(&self) -> Result<String, String> {
        let settings = self.settings();
        PortableAutoBundle::from_settings(&settings).to_json_pretty()
    }

    /// Imports a validated credential-free JSON bundle into `scope`.
    pub fn import_bundle(&self, scope: Scope, raw_json: &str) -> Result<usize, String> {
        let bundle = PortableAutoBundle::from_json(raw_json)?;
        self.edit_store(|store| store.import_bundle(scope, &bundle))
    }

    /// Atomically persists a live runtime snapshot so external `goshcoder auto status`
    /// commands inspect real active mode, models, activities, background jobs, and
    /// accounting instead of presenting global Manual defaults.
    pub fn sync_live_snapshot(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
    ) {
        let ov = self.overview(session, advisor, ralph);
        let (model, thinking, _, _) = session.agent().model_and_streaming_meta();
        let (session_tokens, session_cost_usd, has_unknown_session_cost) =
            session.agent().session_usage_totals();
        let act_snap = self.activity.snapshot();
        let adv_ov = advisor.overview();

        let role_status = |role: RoleId, model_name: String, reasoning: String, billing: String| {
            let entry = act_snap.role(role);
            LiveRoleStatus {
                role: role.title().to_owned(),
                model: model_name,
                reasoning,
                billing,
                state: entry
                    .map(|e| e.state.as_str().to_owned())
                    .unwrap_or_else(|| ActivityState::Idle.as_str().to_owned()),
                detail: entry.map(|e| e.display_summary()).unwrap_or_default(),
                started_at_ms: entry.and_then(|e| e.started_at_ms),
                last_event_at_ms: entry.and_then(|e| e.last_event_at_ms),
            }
        };

        let exec_billing = if ov.executor_is_subscription || agents::is_agent_api(&model.api) {
            "subscription/agent".to_owned()
        } else {
            "metered-api".to_owned()
        };
        let adv_billing = if ov.advisor_is_subscription {
            "subscription/agent".to_owned()
        } else {
            "metered-api".to_owned()
        };
        let arb_billing = if ov.arbitrator_is_subscription {
            "subscription/agent".to_owned()
        } else {
            "metered-api".to_owned()
        };

        let roles = vec![
            role_status(
                RoleId::Executor,
                ov.active_executor.clone(),
                thinking,
                exec_billing,
            ),
            role_status(
                RoleId::Advisor,
                ov.active_advisor.clone(),
                adv_ov.settings.thinking.clone(),
                adv_billing,
            ),
            role_status(
                RoleId::Arbitrator,
                ov.active_arbitrator.clone(),
                adv_ov.settings.arbitrator.thinking.clone(),
                arb_billing,
            ),
            role_status(
                RoleId::DecisionEngine,
                ov.decision_engine.clone(),
                String::new(),
                "metered-api".to_owned(),
            ),
            role_status(
                RoleId::Summarizer,
                ov.summarizer.clone(),
                ov.settings.summarizer.thinking.clone(),
                "metered-api".to_owned(),
            ),
            role_status(
                RoleId::MissionManager,
                "Ralph".to_owned(),
                String::new(),
                "local".to_owned(),
            ),
        ];

        let snapshot = LiveSessionSnapshot {
            schema_version: 1,
            pid: std::process::id(),
            started_at_ms: self.started_at_ms,
            updated_at_ms: now_millis(),
            session_id: session.agent().session_id(),
            workspace: self.workspace_root.to_string_lossy().into_owned(),
            effective_mode: ov.mode.as_str().to_owned(),
            mode_source: ov.mode_source.clone(),
            phase: ov.phase.as_str().to_owned(),
            paused: ov.paused,
            pause_reason: ov.pause_reason.clone(),
            active_profile: ov.active_profile.clone(),
            executor: ov.active_executor.clone(),
            advisor: ov.active_advisor.clone(),
            arbitrator: ov.active_arbitrator.clone(),
            decision_engine: ov.decision_engine.clone(),
            summarizer: ov.summarizer.clone(),
            ralph_summary: ov.ralph_summary.clone(),
            roles,
            background_jobs: self.background.list(),
            accounting: LiveAccountingSnapshot {
                current_session_metered_usd: session_cost_usd,
                executor_task_metered_usd: ov.executor_cost_usd
                    + ov.audits_cost_usd
                    + ov.specialist_cost_usd,
                advisor_task_metered_usd: ov.advisor_cost_usd,
                arbitrator_task_metered_usd: ov.arbitrator_cost_usd,
                decision_engine_task_metered_usd: ov.decision_cost_usd,
                summarizer_task_metered_usd: ov.summarizer_cost_usd,
                total_known_metered_task_usd: ov.total_metered_cost_usd,
                executor_subscription_backed: ov.executor_is_subscription
                    || agents::is_agent_api(&model.api),
                advisor_subscription_backed: ov.advisor_is_subscription,
                arbitrator_subscription_backed: ov.arbitrator_is_subscription,
                has_unknown_costs: has_unknown_session_cost || ov.has_unknown_metered_costs,
                session_cumulative_tokens: session_tokens,
                active_context_percent: self.compute_active_context_percent(session),
                by_model: ov.by_model.values().cloned().collect(),
            },
            profile_drift: Some(ov.profile_drift.clone()),
            next_audit_schedule: Some(self.compute_live_audit_schedule(ralph)),
            stage_state: ov.stage_state.title().to_owned(),
            unmet_prerequisite: ov.unmet_prerequisite.clone(),
            ralph_status: Some(ov.ralph_status.clone()),
            active_failover: ov.active_failover.clone(),
            git_mode: ov.settings.git.mode.as_str().to_owned(),
            git_last_checkpoint: ov.git_state.last_checkpoint.as_ref().map(|c| {
                format!(
                    "{} ({}, {})",
                    c.short_sha,
                    c.branch,
                    if c.verified {
                        "verified"
                    } else {
                        "intermediate"
                    }
                )
            }),
            git_last_published: ov.git_state.last_published.as_ref().map(|p| {
                format!(
                    "{} -> {}/{}",
                    p.short_sha, p.remote_name, p.destination_branch
                )
            }),
            git_pending_publication: ov.git_state.pending_publication.as_ref().map(|p| {
                format!(
                    "{} -> {}/{} [{}]",
                    p.target_sha.chars().take(12).collect::<String>(),
                    p.remote_name,
                    p.destination_branch,
                    p.stage.as_str()
                )
            }),
            git_last_failure: ov.git_state.last_failure.clone(),
            pending_config_activation: ov.pending_config_activation.clone(),
        };
        let _ = save_live_session_snapshot(&self.agent_dir, &self.workspace_root, &snapshot);
    }

    /// Computes the full audit schedule including exact Git code-change counts
    /// since the last completed audit/hardening commit (off the 30 FPS render path).
    pub fn compute_live_audit_schedule(&self, ralph: Option<&RalphRuntime>) -> NextAuditSchedule {
        let settings = self.settings();
        let st = lock(&self.state).clone();
        let ralph_iter = ralph
            .and_then(|r| r.current().ok().flatten())
            .map_or(0, |l| l.iteration);
        let (code_changes, _, unchanged) = substantive_changed_code_files_since(
            &self.workspace_root,
            st.last_audit_git_commit.as_deref(),
        );
        compute_next_audit_schedule(
            &settings,
            &st,
            ralph_iter,
            code_changes,
            unchanged,
            now_millis(),
        )
    }

    /// Removes this process's live runtime snapshot cleanly on exit.
    pub fn clear_live_snapshot(&self) {
        remove_live_session_snapshot(&self.agent_dir, &self.workspace_root, std::process::id());
    }

    fn read_ralph_summary_cached(
        &self,
        ralph: Option<&RalphRuntime>,
        st: &PersistedAutoState,
        settings: &AutoSettings,
    ) -> (String, RalphLifecycleStatus) {
        let status = self.inspect_ralph_status(ralph, st, settings);
        let now = now_millis();
        let summary = status.summary_text();
        *lock(&self.ralph_summary_cache) = (now, summary.clone());
        (summary, status)
    }

    /// Produces an [`AutoOverview`] for sidebar and `/auto status` without
    /// cloning the agent's full transcript (`Vec<llm::Message>`).
    pub fn overview(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
    ) -> AutoOverview {
        let settings = self.settings();
        let mode_source = self.mode_source();
        let st = lock(&self.state).clone();
        let (model, _, _, _) = session.agent().model_and_streaming_meta();
        let adv_ov = advisor.overview();
        let active_executor = if model.provider.is_empty() {
            "unselected".to_owned()
        } else {
            format!("{}/{}", model.provider, model.id)
        };
        let active_advisor = if adv_ov.settings.enabled && adv_ov.settings.target().is_configured()
        {
            format!(
                "{}/{} ({})",
                adv_ov.settings.provider,
                adv_ov.settings.model,
                adv_ov.settings.policy.as_str()
            )
        } else {
            "off".to_owned()
        };
        let active_arbitrator = if adv_ov.settings.enabled && adv_ov.settings.arbitrator.is_active()
        {
            format!(
                "{}/{}",
                adv_ov.settings.arbitrator.provider, adv_ov.settings.arbitrator.model
            )
        } else {
            "off".to_owned()
        };
        let (ralph_summary, ralph_status) = self.read_ralph_summary_cached(ralph, &st, &settings);
        let decision_engine = format!(
            "{}/{}",
            settings.decision.provider.as_str(),
            settings.decision.model
        );
        let summarizer = if settings.summarizer.enabled && settings.summarizer.is_configured() {
            format!(
                "{}/{}",
                settings.summarizer.provider, settings.summarizer.model
            )
        } else {
            "disabled".to_owned()
        };
        let jobs = self.background.list();
        let active_background_jobs = jobs.iter().filter(|j| j.status.is_active()).count();
        let completed_background_jobs = jobs.iter().filter(|j| j.status.is_terminal()).count();
        let ralph_iter_fast = match &ralph_status {
            RalphLifecycleStatus::Active { iteration, .. }
            | RalphLifecycleStatus::Suspended { iteration, .. } => *iteration,
            _ => 0,
        };
        let next_audit_schedule = compute_next_audit_schedule(
            &settings,
            &st,
            ralph_iter_fast,
            adv_ov.snapshot.changes as usize,
            false,
            now_millis(),
        );
        let profile_drift = self.detect_profile_drift(session, advisor);
        let stage_state = st.effective_stage_state(&settings, advisor.paused().is_some());
        let audit_advisor_enabled = self.is_audit_advisor_required(&settings, &st, advisor);
        let unmet_prerequisite = if st.paused {
            st.pause_reason.clone()
        } else if st.pending_transition.is_some() {
            Some("Waiting for user approval (/auto approve or /auto reject)".to_owned())
        } else if active_background_jobs > 0 {
            Some(format!(
                "Waiting for {active_background_jobs} active background verification job(s)"
            ))
        } else if st.phase == LifecyclePhase::IndependentAuditStage1
            && st
                .active_audit
                .as_ref()
                .is_some_and(AuditResultRecord::is_completed_stage1)
        {
            let rec = st.active_audit.as_ref().expect("checked");
            if audit_advisor_enabled && !rec.has_valid_advisor_approval() {
                Some(format!(
                    "Waiting for mandatory advisor review on Stage 1 `{}` rev {} before Stage 2 transition",
                    rec.audit_id, rec.revision_number
                ))
            } else {
                Some(format!(
                    "Transition pending: completed Stage 1 `{}` ready to advance to Stage 2",
                    rec.audit_id
                ))
            }
        } else if st.phase == LifecyclePhase::IndependentAuditStage2
            && st
                .active_audit
                .as_ref()
                .is_some_and(AuditResultRecord::is_completed_stage2)
        {
            let rec = st.active_audit.as_ref().expect("checked");
            if audit_advisor_enabled && !rec.has_valid_advisor_approval() {
                Some(format!(
                    "Waiting for mandatory advisor review on Stage 2 `{}` rev {}",
                    rec.audit_id, rec.revision_number
                ))
            } else {
                Some(format!(
                    "Transition pending: completed Stage 2 `{}` ready to reconcile",
                    rec.audit_id
                ))
            }
        } else if st
            .pending_stage_dispatch
            .as_ref()
            .is_some_and(|p| !p.dispatched && p.target_phase == st.phase)
        {
            Some(format!(
                "Transition pending: next-stage dispatch for {} queued",
                st.phase.title()
            ))
        } else if st.phase == LifecyclePhase::Hardening {
            let open_blk = st.open_blocking_findings_count();
            if open_blk > 0 {
                Some(format!(
                    "{open_blk} open blocking audit finding(s) remain in hardening"
                ))
            } else if !st.hardening_resolution_submitted {
                Some(
                    "Waiting for structured hardening resolution (`resolve_audit_findings`)"
                        .to_owned(),
                )
            } else if audit_advisor_enabled && !st.hardening_advisor_reviewed {
                Some("Waiting for mandatory hardening advisor review".to_owned())
            } else {
                None
            }
        } else {
            None
        };
        let next_checkpoint = if st.pending_transition.is_some() {
            "awaiting approval (/auto approve)".to_owned()
        } else if st.paused {
            "paused (/auto resume)".to_owned()
        } else if st.phase == LifecyclePhase::Completed {
            "mission completed".to_owned()
        } else if active_background_jobs > 0 {
            format!("waiting for background verification ({active_background_jobs} job(s))")
        } else if stage_state == StageLifecycleState::AdvisorReviewPending {
            "waiting for mandatory review".to_owned()
        } else if stage_state == StageLifecycleState::TransitionPending
            || st
                .pending_stage_dispatch
                .as_ref()
                .is_some_and(|p| !p.dispatched && p.target_phase == st.phase)
        {
            "transition pending".to_owned()
        } else if st.phase == LifecyclePhase::IndependentAuditStage1
            && st
                .active_audit
                .as_ref()
                .is_some_and(AuditResultRecord::is_completed_stage1)
        {
            if audit_advisor_enabled
                && !st
                    .active_audit
                    .as_ref()
                    .is_some_and(AuditResultRecord::has_valid_advisor_approval)
            {
                "waiting for mandatory review (Stage 1 -> Stage 2)".to_owned()
            } else {
                "transition pending (Stage 1 -> Stage 2)".to_owned()
            }
        } else if st.phase == LifecyclePhase::Hardening {
            let open_blk = st.open_blocking_findings_count();
            if open_blk > 0 {
                format!("hardening ({open_blk} blocking left)")
            } else if audit_advisor_enabled && !st.hardening_advisor_reviewed {
                "waiting for mandatory review (hardening)".to_owned()
            } else {
                "hardening completion gate".to_owned()
            }
        } else if settings.audit.enabled && settings.audit.every_n_ralph_iterations > 0 {
            let next_iter = st
                .effective_audit_ralph_checkpoint()
                .saturating_add(settings.audit.every_n_ralph_iterations);
            format!("audit at Ralph iter {next_iter}")
        } else {
            "next milestone / turn end".to_owned()
        };

        let open_audit_findings = st.open_audit_findings_count();
        let blocking_audit_findings = st.open_blocking_findings_count().max(
            st.active_audit
                .as_ref()
                .map_or(0, AuditResultRecord::open_blocking_count),
        );
        let suspected_audit_findings = st
            .active_audit
            .as_ref()
            .map_or(0, AuditResultRecord::open_suspected_count);
        let active_audit_status = st.active_audit.as_ref().map(|a| {
            format!(
                "{} (stage {}, rev {}, advisor_reviewed={})",
                a.status.as_str(),
                a.stage,
                a.revision_number,
                a.has_valid_advisor_approval()
            )
        });
        let audit_advisor_approval_summary = st.active_audit.as_ref().and_then(|a| {
            a.advisor_approval.as_ref().map(|ap| {
                format!(
                    "#{} {} ({}, audit={} stage {} rev {})",
                    ap.consultation_id,
                    ap.verdict,
                    ap.advisor_identity,
                    ap.audit_id,
                    ap.stage,
                    ap.result_revision
                )
            })
        });
        let inconsistent_audit_notice = st.inconsistent_audit_notice.clone();
        let paused_verified_hardening_notice = st.detect_paused_verified_hardening_recovery();
        let completed_stage1_recovery_notice = st.detect_completed_stage1_recovery();
        let completed_stage2_recovery_notice = st.detect_completed_stage2_recovery();
        let archived_sessions_count = st.archived_sessions.len();
        let last_decision = st.history.back().cloned();
        let audit_attempts = st.audit_attempts_in_task.max(st.audits_in_task);
        let audit_restarts = st.audit_restarts_in_task;
        let override_state = st.effective_override_state();
        AutoOverview {
            mode: settings.mode,
            mode_source,
            phase: st.phase,
            stage_state,
            unmet_prerequisite,
            paused: st.paused,
            pause_reason: st.pause_reason,
            active_profile: st.active_profile,
            current_category: st.current_category.map(|c| c.title().to_owned()),
            current_complexity: st.current_complexity,
            active_executor,
            active_advisor,
            active_arbitrator,
            ralph_summary,
            ralph_status,
            decision_engine,
            summarizer,
            last_decision,
            pending_transition: st.pending_transition,
            context_rotations: st.rotations_in_task,
            audits_completed: st.audits_in_task,
            audit_attempts,
            audit_restarts,
            open_audit_findings,
            blocking_audit_findings,
            suspected_audit_findings,
            active_audit_status,
            audit_advisor_approval_summary,
            inconsistent_audit_notice,
            paused_verified_hardening_notice,
            completed_stage1_recovery_notice,
            completed_stage2_recovery_notice,
            hardening_cycles: st.hardening_cycles_in_task,
            hardening_continuation_turns: st.hardening_continuation_turns,
            hardening_resolution_submitted: st.hardening_resolution_submitted,
            hardening_advisor_reviewed: st.hardening_advisor_reviewed,
            escalations: st.escalations_in_task,
            decisions_task: st.decisions_in_task,
            decisions_session: st.decisions_in_session,
            summarizations_task: st.summarizations_in_task,
            total_metered_cost_usd: st.budgets.total_metered_cost_usd(),
            executor_cost_usd: st.budgets.executor.metered_cost_usd,
            advisor_cost_usd: st.budgets.advisor.metered_cost_usd,
            arbitrator_cost_usd: st.budgets.arbitrator.metered_cost_usd,
            audits_cost_usd: st.budgets.audits.metered_cost_usd,
            specialist_cost_usd: st.budgets.specialist.metered_cost_usd,
            decision_cost_usd: st.budgets.decision_engine.metered_cost_usd,
            summarizer_cost_usd: st.budgets.summarizer.metered_cost_usd,
            executor_is_subscription: st.budgets.executor.is_subscription_or_agent
                || agents::is_agent_api(&model.api),
            advisor_is_subscription: st.budgets.advisor.is_subscription_or_agent,
            arbitrator_is_subscription: st.budgets.arbitrator.is_subscription_or_agent,
            active_background_jobs,
            completed_background_jobs,
            next_checkpoint,
            user_override_profile: st.user_override_profile.clone(),
            user_override_phase: st.user_override_phase,
            override_state,
            archived_sessions_count,
            by_model: st.budgets.by_model,
            has_unknown_metered_costs: st.budgets.has_unknown_metered_costs,
            profile_drift,
            next_audit_schedule,
            git_state: st.git_state,
            active_failover: st.active_failover,
            provider_availability: st.provider_availability,
            pending_config_activation: st.pending_config_activation,
            settings,
        }
    }

    // -----------------------------------------------------------------------
    // GoshCoder 2.4.0: Deterministic Git Automation, Failover & Safe Config Activation

    /// Records a file created/modified by a GoshCoder agent tool so Git
    /// checkpoints stage strictly agent-owned paths and preserve dirty user files.
    pub fn record_git_agent_edit(&self, path: &Path) {
        let mut st = lock(&self.state);
        if !st.git_state.provenance.baseline_captured {
            let snap = crate::git_auto::inspect_repository(&self.workspace_root, 15);
            if snap.is_git_repo {
                st.git_state
                    .provenance
                    .capture_baseline(&self.workspace_root, &snap);
            }
        }
        st.git_state
            .provenance
            .record_agent_path(&self.workspace_root, path);
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    /// Captures a pre-turn Git worktree fingerprint map (initializing baseline
    /// on first turn so pre-existing dirty user files are always preserved).
    pub fn capture_git_turn_baseline(&self) -> BTreeMap<String, String> {
        let snap = crate::git_auto::inspect_repository(&self.workspace_root, 15);
        if !snap.is_git_repo {
            return BTreeMap::new();
        }
        let mut st = lock(&self.state);
        if !st.git_state.provenance.baseline_captured {
            st.git_state
                .provenance
                .capture_baseline(&self.workspace_root, &snap);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        crate::git_auto::snapshot_worktree_fingerprints(&self.workspace_root, &snap)
    }

    /// Attributes newly modified files from a completed agent turn cleanly.
    pub fn attribute_git_turn_changes(&self, before: &BTreeMap<String, String>) {
        let snap = crate::git_auto::inspect_repository(&self.workspace_root, 15);
        if !snap.is_git_repo {
            return;
        }
        let mut st = lock(&self.state);
        st.git_state
            .provenance
            .attribute_turn_changes(&self.workspace_root, before, &snap);
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    /// Returns a formatted multi-line Git automation status report for CLI/TUI.
    pub fn git_status_report(&self) -> String {
        let settings = self.settings();
        let st = lock(&self.state).clone();
        crate::git_auto::format_git_status_report(
            &self.workspace_root,
            &settings.git,
            &st.git_state,
        )
    }

    fn build_git_gate_context(
        &self,
        st: &PersistedAutoState,
        settings: &AutoSettings,
        advisor: &AdvisorRuntime,
        is_hardening_release: bool,
    ) -> crate::git_auto::GitGateContext {
        let adv_ov = advisor.overview();
        let (has_failed_checks, bg_pending, _, _) = advisor.verification_signals();
        let active_bg = self
            .background
            .list()
            .into_iter()
            .filter(|j| j.status.is_active())
            .count()
            + usize::from(bg_pending);
        let advisor_required = self.is_audit_advisor_required(settings, st, advisor)
            || settings
                .profiles
                .get(&st.active_profile)
                .is_some_and(|p| p.advisor_enabled);
        let advisor_approval_valid = if !advisor_required {
            true
        } else if st.phase == LifecyclePhase::Hardening || is_hardening_release {
            st.hardening_advisor_approval
                .as_ref()
                .is_some_and(AdvisorAuditApproval::is_approved_verdict)
        } else {
            !advisor.has_blocking_audit_gate() && adv_ov.snapshot.objection.is_none()
        };
        let failed_checks = usize::from(has_failed_checks);
        let has_passing_check = advisor.has_fresh_passing_checks();
        let verification_required = settings
            .profiles
            .get(&st.active_profile)
            .is_none_or(|p| p.verification_required);
        let verification_passed =
            failed_checks == 0 && (!verification_required || has_passing_check);

        crate::git_auto::GitGateContext {
            in_read_only_audit: st.phase.is_audit(),
            verification_passed,
            failed_verification_checks: failed_checks,
            advisor_required,
            advisor_approval_valid,
            open_blocking_findings: st.open_blocking_findings_count(),
            pending_background_jobs: active_bg,
            is_hardening_release,
        }
    }

    /// Deterministically executes a local Git checkpoint commit.
    pub fn run_git_checkpoint(
        &self,
        trigger: crate::git_auto::GitCheckpointTrigger,
        trigger_key: &str,
        proposed_message: Option<&str>,
        advisor: &AdvisorRuntime,
        allow_manual_in_manual_mode: bool,
        force_intermediate_opt_in: bool,
    ) -> crate::git_auto::GitOperationOutcome {
        let settings = self.settings();
        let st_snap = lock(&self.state).clone();
        let gate = self.build_git_gate_context(&st_snap, &settings, advisor, false);
        let mut git_state = st_snap.git_state;
        let outcome = crate::git_auto::create_checkpoint(
            &self.workspace_root,
            &settings.git,
            &mut git_state,
            trigger,
            trigger_key,
            proposed_message,
            &gate,
            allow_manual_in_manual_mode,
            force_intermediate_opt_in,
        );
        {
            let mut st = lock(&self.state);
            st.git_state = git_state;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        outcome
    }

    /// Reconciles any interrupted remote Git push on startup/checkpoint.
    pub fn reconcile_pending_git_publication(
        &self,
    ) -> Option<crate::git_auto::GitOperationOutcome> {
        let settings = self.settings();
        let mut git_state = lock(&self.state).git_state.clone();
        git_state.pending_publication.as_ref()?;
        let outcome = crate::git_auto::reconcile_pending_publication(
            &self.workspace_root,
            &settings.git,
            &mut git_state,
        )?;
        {
            let mut st = lock(&self.state);
            st.git_state = git_state;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        Some(outcome)
    }

    /// Deterministically publishes verified commits to an authorized remote.
    pub fn run_git_publish(
        &self,
        advisor: &AdvisorRuntime,
        explicit_manual_publish: bool,
        dry_run: bool,
        is_hardening_release: bool,
    ) -> crate::git_auto::GitOperationOutcome {
        let settings = self.settings();
        let st_snap = lock(&self.state).clone();
        let gate = self.build_git_gate_context(&st_snap, &settings, advisor, is_hardening_release);
        let mut git_state = st_snap.git_state;
        let agent_dir = self.agent_dir.clone();
        let workspace_root = self.workspace_root.clone();
        let state_arc = Arc::clone(&self.state);
        let outcome = crate::git_auto::publish_verified_changes(
            &self.workspace_root,
            &settings.git,
            &mut git_state,
            &gate,
            explicit_manual_publish,
            dry_run,
            move |gs| {
                let mut st = lock(&state_arc);
                st.git_state = gs.clone();
                let _ = save_workspace_state(&agent_dir, &workspace_root, &st);
            },
        );
        {
            let mut st = lock(&self.state);
            st.git_state = git_state;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        outcome
    }

    /// Explicitly authorizes the current repository, remote, and destination branch.
    pub fn authorize_current_git_repo(
        &self,
        scope: Scope,
        remote_name: &str,
        destination_branch: &str,
        allow_publish: bool,
        allow_hardening_fast_forward: bool,
    ) -> Result<String, String> {
        let settings = self.settings();
        let repo = crate::git_auto::inspect_repository(
            &self.workspace_root,
            settings.git.command_timeout_seconds,
        );
        if !repo.is_git_repo {
            return Err("workspace is not a Git repository".to_owned());
        }
        let remote_url = repo
            .remotes
            .get(remote_name)
            .cloned()
            .ok_or_else(|| format!("remote {remote_name:?} not found in this repository"))?;
        let dest_branch = destination_branch.trim();
        if dest_branch.is_empty() {
            return Err(
                "destination branch must be specified explicitly (GoshCoder never assumes `main`)"
                    .to_owned(),
            );
        }
        let auth = crate::git_auto::AuthorizedGitRepository {
            repo_id: repo.repo_identity(),
            repo_root: repo.repo_root.as_ref().map(|p| p.display().to_string()),
            remote_name: remote_name.to_owned(),
            remote_url: remote_url.clone(),
            destination_branch: dest_branch.to_owned(),
            allow_publish,
            allow_hardening_fast_forward,
            require_verification: true,
            require_advisor_approval: true,
            authorized_at_ms: now_millis(),
        };
        let mut updated = settings;
        updated.git.authorize_repository(auth);
        if allow_publish && updated.git.mode == crate::git_auto::GitAutomationMode::Manual {
            updated.git.mode = crate::git_auto::GitAutomationMode::VerifiedPublish;
        }
        self.edit_store(|store| store.save_settings(scope, &updated))?;
        Ok(format!(
            "Authorized Git destination {remote_name} ({remote_url}) -> branch `{dest_branch}` (publish={allow_publish}, hardening-ff={allow_hardening_fast_forward})."
        ))
    }

    /// Revokes automated remote publication authorization for the current repository.
    pub fn revoke_current_git_repo(&self, scope: Scope) -> Result<String, String> {
        let mut settings = self.settings();
        let repo = crate::git_auto::inspect_repository(
            &self.workspace_root,
            settings.git.command_timeout_seconds,
        );
        if !repo.is_git_repo {
            return Err("workspace is not a Git repository".to_owned());
        }
        let repo_id = repo.repo_identity();
        let removed = settings.git.revoke_repository(&repo_id);
        if !removed {
            return Ok(
                "No Git publication authorization was recorded for this repository.".to_owned(),
            );
        }
        self.edit_store(|store| store.save_settings(scope, &settings))?;
        Ok(format!(
            "Revoked automated Git publication authorization for repository `{repo_id}`."
        ))
    }

    /// Returns a formatted multi-line failover status report for CLI/TUI.
    pub fn failover_status_report(&self) -> String {
        let settings = self.settings();
        let st = lock(&self.state).clone();
        crate::failover::format_failover_status_report(
            &settings.failover,
            st.active_failover.as_ref(),
            &st.provider_availability,
            now_millis(),
        )
    }

    /// Runs a non-mutating failover simulation (`goshcoder failover test` / `/failover test`).
    pub fn test_failover(
        &self,
        role: crate::failover::FailoverRole,
        class: crate::failover::ProviderFailureClass,
        session: &SessionRuntime,
    ) -> crate::failover::FailoverOutcome {
        let settings = self.settings();
        let st = lock(&self.state).clone();
        let profile_name = if !st.active_profile.is_empty() {
            st.active_profile.clone()
        } else {
            settings
                .default_profile
                .clone()
                .or_else(|| settings.profiles.keys().next().cloned())
                .unwrap_or_default()
        };
        let Some(profile) = settings.profiles.get(&profile_name) else {
            return crate::failover::FailoverOutcome::PauseSafe {
                reason: "no engineering profile configured to test failover against".to_owned(),
                diagnostics: Vec::new(),
            };
        };
        let current_team = st
            .active_failover
            .as_ref()
            .filter(|af| af.original_profile == profile_name)
            .map(|af| af.effective_team.clone())
            .unwrap_or_else(|| crate::failover::TeamAssignment::from_profile(profile, &settings));
        let failed_target = current_team.role_target(role).cloned().unwrap_or_else(|| {
            let (m, th, _, _) = session.agent().model_and_streaming_meta();
            RoleTarget::new(m.provider, m.id, th, None)
        });
        let failure = crate::failover::ProviderFailureReport {
            provider_id: failed_target.provider,
            model_id: failed_target.model,
            class,
            retry_after_ms: (class == crate::failover::ProviderFailureClass::TemporaryRateLimit)
                .then_some(30_000),
            reset_at_ms: None,
            detail: format!("simulated {} for failover test", class.label()),
        };
        let remaining_budget = settings
            .budgets
            .total_task
            .max_spend_usd
            .map(|lim| (lim - st.budgets.total_metered_cost_usd()).max(0.0));
        let req = crate::failover::FailoverRequest {
            phase: st.phase,
            profile_name: &profile_name,
            profile,
            current_team: &current_team,
            failed_role: role,
            failure: &failure,
            task_complexity: st.current_complexity.unwrap_or(3),
            risk_level: st.current_risk.unwrap_or(RiskLevel::Moderate).as_str(),
            remaining_task_budget_usd: remaining_budget,
            attempts_in_task: st.failover_attempts_in_task,
            active_standoff: false,
            retry_budget_remaining: class
                == crate::failover::ProviderFailureClass::TemporaryRateLimit,
            visited_chain: st
                .active_failover
                .as_ref()
                .map_or(&[], |af| af.visited_chain.as_slice()),
            now_ms: now_millis(),
        };
        let mut temp_tracker = st.provider_availability;
        crate::failover::plan_failover(
            &self.catalog,
            &settings,
            &mut temp_tracker,
            &req,
            None,
            &CancellationToken::default(),
        )
    }

    /// Executes intelligent or deterministic failover for a failed role while
    /// preserving the permanent configured profile untouched.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_role_failover(
        &self,
        role: crate::failover::FailoverRole,
        failure: &crate::failover::ProviderFailureReport,
        active_standoff: bool,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
        cancel: &CancellationToken,
    ) -> crate::failover::FailoverOutcome {
        let settings = self.settings();
        let st_snap = lock(&self.state).clone();
        let profile_name = st_snap.active_profile.clone();
        let Some(profile) = settings.profiles.get(&profile_name) else {
            return crate::failover::FailoverOutcome::PauseSafe {
                reason: format!("no configured profile {profile_name:?} available for failover"),
                diagnostics: Vec::new(),
            };
        };
        let current_team = st_snap
            .active_failover
            .as_ref()
            .filter(|af| af.original_profile == profile_name)
            .map(|af| af.effective_team.clone())
            .unwrap_or_else(|| crate::failover::TeamAssignment::from_profile(profile, &settings));
        let remaining_budget = settings
            .budgets
            .total_task
            .max_spend_usd
            .map(|lim| (lim - st_snap.budgets.total_metered_cost_usd()).max(0.0));
        let prior_failures = st_snap
            .provider_availability
            .records
            .get(&failure.provider_id.to_ascii_lowercase())
            .filter(|r| r.failure_class == crate::failover::ProviderFailureClass::TemporaryRateLimit)
            .map_or(0, |r| r.consecutive_failures);
        let retry_budget_remaining = settings.rate_limit_recovery.enabled
            && failure.class == crate::failover::ProviderFailureClass::TemporaryRateLimit
            && prior_failures < settings.rate_limit_recovery.max_retries;
        let req = crate::failover::FailoverRequest {
            phase: st_snap.phase,
            profile_name: &profile_name,
            profile,
            current_team: &current_team,
            failed_role: role,
            failure,
            task_complexity: st_snap.current_complexity.unwrap_or(3),
            risk_level: st_snap.current_risk.unwrap_or(RiskLevel::Moderate).as_str(),
            remaining_task_budget_usd: remaining_budget,
            attempts_in_task: st_snap.failover_attempts_in_task,
            active_standoff,
            retry_budget_remaining,
            visited_chain: st_snap
                .active_failover
                .as_ref()
                .map_or(&[], |af| af.visited_chain.as_slice()),
            now_ms: now_millis(),
        };

        // Optional Jev backend (never used recursively when DecisionEngine itself fails!).
        let jev_backend_arc: Option<Arc<dyn DecisionBackend>> = if role
            != crate::failover::FailoverRole::DecisionEngine
            && matches!(
                settings.failover.effective_strategy(&profile_name, role),
                crate::failover::FailoverStrategy::IntelligentRecommendation
                    | crate::failover::FailoverStrategy::RecommendationWithApproval
            ) {
            lock(&self.backend_override).clone().or_else(|| {
                crate::decision::HttpJevBackend::new(
                    settings.decision.to_http_config(),
                    self.catalog.clone(),
                )
                .ok()
                .map(|b| Arc::new(b) as Arc<dyn DecisionBackend>)
            })
        } else {
            None
        };

        let mut tracker = st_snap.provider_availability;
        let outcome = crate::failover::plan_failover(
            &self.catalog,
            &settings,
            &mut tracker,
            &req,
            jev_backend_arc.as_deref(),
            cancel,
        );

        match &outcome {
            crate::failover::FailoverOutcome::ApplyTemporaryTeam { state: af, .. } => {
                let effective_prof = af.apply_to_profile(profile);
                if let Err(err) = self.apply_temporary_failover_team(
                    &effective_prof,
                    af.clone(),
                    tracker,
                    session,
                    advisor,
                    sync_runtime,
                ) {
                    return crate::failover::FailoverOutcome::PauseSafe {
                        reason: format!("failed to commit failover team atomically: {err}"),
                        diagnostics: Vec::new(),
                    };
                }
                self.sync_live_snapshot(session, advisor, ralph);
            }
            crate::failover::FailoverOutcome::RequestUserApproval { state: af, .. } => {
                let mut st = lock(&self.state);
                st.provider_availability = tracker;
                st.active_failover = Some(af.clone());
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            }
            _ => {
                let mut st = lock(&self.state);
                st.provider_availability = tracker;
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            }
        }
        outcome
    }

    fn apply_temporary_failover_team(
        &self,
        effective_prof: &EngineeringProfile,
        af: crate::failover::ActiveFailoverState,
        tracker: crate::failover::ProviderAvailabilityTracker,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        sync_runtime: &dyn Fn(),
    ) -> Result<(), String> {
        let _guard = self
            .transition_lock
            .try_lock()
            .map_err(|_| "another lifecycle transition is currently in flight".to_owned())?;
        let (model, thinking, warnings) = self.validate_profile_for_switch(effective_prof)?;
        for w in warnings {
            self.notices.push(NOTICE_KIND, w);
        }
        if let Some(bridge) = agents::bridge() {
            bridge.close_live_coding_sessions();
        }
        session.agent().set_model(model);
        session.agent().set_thinking_level(thinking);
        let _ = advisor.apply_profile_override(effective_prof);

        {
            let mut st = lock(&self.state);
            // If advisor model changed, NEVER transfer prior uncompleted approvals as if
            // the replacement model issued them; existing bound approvals keep their true
            // `advisor_identity` while fresh review flag records that replacement review is owed.
            st.provider_availability = tracker;
            st.failover_attempts_in_task = st.failover_attempts_in_task.saturating_add(1);
            st.active_failover = Some(af);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.sync_session_label(session);
        sync_runtime();
        Ok(())
    }

    /// Approves a pending `RecommendationWithApproval` temporary failover team.
    pub fn approve_pending_failover(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
    ) -> Result<String, String> {
        let settings = self.settings();
        let st_snap = lock(&self.state).clone();
        let Some(mut af) = st_snap.active_failover.clone() else {
            return Err("no pending failover recommendation to approve".to_owned());
        };
        if !af.awaiting_user_approval {
            return Err("active failover is already committed".to_owned());
        }
        let Some(profile) = settings.profiles.get(&af.original_profile) else {
            return Err(format!(
                "original profile {:?} no longer exists",
                af.original_profile
            ));
        };
        af.awaiting_user_approval = false;
        let effective_prof = af.apply_to_profile(profile);
        let summary = format!(
            "Approved failover team for `{}`: {}",
            af.original_profile,
            af.effective_team.summary()
        );
        self.apply_temporary_failover_team(
            &effective_prof,
            af,
            st_snap.provider_availability,
            session,
            advisor,
            sync_runtime,
        )?;
        self.sync_live_snapshot(session, advisor, ralph);
        Ok(summary)
    }

    /// Safely restores the original configured team when reset/hold/boundary conditions allow.
    pub fn restore_failover_team(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
        explicit_manual_restore: bool,
        at_milestone: bool,
    ) -> crate::failover::RestorationDecision {
        let settings = self.settings();
        let st_snap = lock(&self.state).clone();
        let safe_boundary = !session.agent().state().is_streaming
            && st_snap.in_flight_tx.is_none()
            && st_snap.pending_transition.is_none();
        let mut tracker = st_snap.provider_availability;
        let decision = crate::failover::evaluate_restoration(
            &self.catalog,
            &settings.failover,
            &mut tracker,
            st_snap.active_failover.as_ref(),
            safe_boundary,
            at_milestone,
            explicit_manual_restore,
            now_millis(),
        );
        if let crate::failover::RestorationDecision::RestoreOriginalTeam {
            ref original_profile,
            ..
        } = decision
            && let Some(orig_prof) = settings.profiles.get(original_profile)
        {
            match self.validate_profile_for_switch(orig_prof) {
                Ok((model, thinking, warnings)) => {
                    for w in warnings {
                        self.notices.push(NOTICE_KIND, w);
                    }
                    if let Some(bridge) = agents::bridge() {
                        bridge.close_live_coding_sessions();
                    }
                    session.agent().set_model(model);
                    session.agent().set_thinking_level(thinking);
                    let _ = advisor.apply_profile_override(orig_prof);
                    {
                        let mut st = lock(&self.state);
                        st.active_failover = None;
                        st.provider_availability = tracker;
                        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                    }
                    self.notices.push(
                        NOTICE_KIND,
                        format!(
                            "Restored original configured team for profile `{original_profile}`."
                        ),
                    );
                    self.sync_session_label(session);
                    sync_runtime();
                    self.sync_live_snapshot(session, advisor, ralph);
                    return decision;
                }
                Err(err) => {
                    let mut st = lock(&self.state);
                    st.provider_availability = tracker;
                    let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                    return crate::failover::RestorationDecision::OriginalStillUnavailable {
                        reason: err,
                    };
                }
            }
        }
        {
            let mut st = lock(&self.state);
            st.provider_availability = tracker;
            if let Some(af) = st.active_failover.as_mut()
                && matches!(
                    decision,
                    crate::failover::RestorationDecision::WaitForSafeBoundary
                        | crate::failover::RestorationDecision::WaitForMilestone
                )
            {
                af.restoration_pending = true;
            }
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        decision
    }

    /// Saves a validated configuration update atomically with a recoverable backup.
    ///
    /// - If the runtime is idle at a safe boundary, applies immediately without
    ///   resetting Ralph, audit records, advisor approvals, budgets, usage,
    ///   background jobs, or pending Git state.
    /// - If an active turn or transaction is in flight, saves cleanly to disk and
    ///   stages [`crate::presets::PendingConfigActivation`] for the next safe checkpoint!
    #[allow(clippy::too_many_arguments)]
    pub fn stage_or_apply_config_update(
        &self,
        scope: Scope,
        new_settings: &AutoSettings,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_runtime: &dyn Fn(),
        diff: &crate::presets::ConfigDiff,
    ) -> Result<(bool, Option<PathBuf>, String), String> {
        let issues = crate::auto_config::validate_settings(new_settings, &self.catalog);
        let errors: Vec<String> = issues
            .iter()
            .filter(|i| i.severity == crate::auto_config::ValidationSeverity::Error)
            .map(ToString::to_string)
            .collect();
        if !errors.is_empty() {
            return Err(format!(
                "configuration validation failed:\n  {}",
                errors.join("\n  ")
            ));
        }

        let backup = {
            let store = lock(&self.store);
            crate::presets::create_config_backup(&store, &self.agent_dir, scope, "setup")?
        };
        self.edit_store(|store| store.save_settings(scope, new_settings))?;

        let safe_now = !session.agent().state().is_streaming
            && lock(&self.state).in_flight_tx.is_none()
            && lock(&self.state)
                .git_state
                .pending_publication
                .as_ref()
                .is_none_or(|p| p.stage != crate::git_auto::PendingPublicationStage::Pushing);

        if safe_now {
            {
                let mut st = lock(&self.state);
                st.pending_config_activation = None;
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            }
            if !lock(&self.state).active_profile.is_empty() {
                let _ = self.apply_active_profile(session, advisor, sync_runtime);
            } else {
                sync_runtime();
            }
            self.sync_live_snapshot(session, advisor, ralph);
            Ok((
                true,
                backup,
                format!(
                    "Saved and activated configuration ({} change(s)); existing mission, Ralph, audit, and budget state preserved.",
                    diff.entries.len()
                ),
            ))
        } else {
            let pending = crate::presets::PendingConfigActivation::new(
                scope,
                "active turn or transaction in flight",
                diff,
            );
            let msg = format!(
                "Configuration saved atomically; {} (pending next safe checkpoint — active operation uninterrupted).",
                pending.summary
            );
            {
                let mut st = lock(&self.state);
                st.pending_config_activation = Some(pending);
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            }
            self.sync_live_snapshot(session, advisor, ralph);
            Ok((false, backup, msg))
        }
    }

    /// Activates any previously staged configuration changes once at a safe boundary.
    pub fn apply_pending_config_if_safe(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        sync_runtime: &dyn Fn(),
    ) -> Option<String> {
        let pending = lock(&self.state).pending_config_activation.clone()?;
        if session.agent().state().is_streaming || lock(&self.state).in_flight_tx.is_some() {
            return None;
        }
        let trusted = lock(&self.store).project_trusted();
        let fresh_store = AutoStore::load(&self.agent_dir, Some(&self.workspace_root), trusted);
        let fresh_settings = fresh_store.settings();
        *lock(&self.store) = fresh_store;
        if self.cli_mode_override.is_none() {
            self.mode_atomic
                .store(encode_mode(fresh_settings.mode), Ordering::Release);
        }
        *lock(&self.engine) = None;
        {
            let mut st = lock(&self.state);
            st.pending_config_activation = None;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        if !lock(&self.state).active_profile.is_empty() {
            let _ = self.apply_active_profile(session, advisor, sync_runtime);
        } else {
            sync_runtime();
        }
        Some(format!(
            "Activated pending configuration update ({} change(s)) at safe checkpoint.",
            pending.changed_keys_count
        ))
    }

    // -----------------------------------------------------------------------
    // Decision Engine Construction & Live Connectivity Test

    fn get_or_build_engine(&self, settings: &AutoSettings) -> Result<Arc<DecisionEngine>, String> {
        if let Some(mock) = lock(&self.backend_override).clone() {
            let key = format!(
                "override:{}:{}",
                mock.provider_label(),
                settings.decision.cache_enabled
            );
            let mut slot = lock(&self.engine);
            if let Some((cached_key, engine)) = slot.as_ref()
                && cached_key == &key
            {
                return Ok(Arc::clone(engine));
            }
            let engine = Arc::new(DecisionEngine::new(mock, settings.decision.cache_enabled));
            *slot = Some((key, Arc::clone(&engine)));
            return Ok(engine);
        }

        let http_cfg = settings.decision.to_http_config();
        let key = format!(
            "{:?}:{:?}:{}:{:?}:{:?}:{}:{}:{}:{}",
            http_cfg.provider,
            http_cfg.surface,
            http_cfg.model,
            http_cfg.endpoint,
            http_cfg.required_auth,
            http_cfg.long_context,
            http_cfg.timeout.as_secs(),
            http_cfg.max_retries,
            settings.decision.cache_enabled
        );
        let mut slot = lock(&self.engine);
        if let Some((cached_key, engine)) = slot.as_ref()
            && cached_key == &key
        {
            return Ok(Arc::clone(engine));
        }
        let backend =
            HttpJevBackend::new(http_cfg, self.catalog.clone()).map_err(|e| e.to_string())?;
        let engine = Arc::new(DecisionEngine::new(
            Arc::new(backend),
            settings.decision.cache_enabled,
        ));
        *slot = Some((key, Arc::clone(&engine)));
        Ok(engine)
    }

    /// Tests live connectivity to the Jev decision engine and (when configured)
    /// the independent context summarizer.
    pub fn test_connections(&self) -> ConnectionTestReport {
        let settings = self.settings();
        let validation_issues = validate_settings(&settings, &self.catalog);
        let (cancel, _cancel_guard) = self.arm_cancellation();

        let (decision_ok, decision_summary) = match self.get_or_build_engine(&settings) {
            Err(e) => (false, format!("configuration error: {e}")),
            Ok(engine) => {
                let mut qs = BTreeMap::new();
                qs.insert(
                    "smoke_check".to_owned(),
                    Question::noul(
                        "Is this a software engineering task to fix a typo in README.md?",
                        Some(NoulCriteria::text(
                            "Mentions editing a documentation typo",
                            "Unrelated topic",
                        )),
                    ),
                );
                let req = DecisionRequest::new(json!("Fix a typo in README.md"), qs);
                match engine.evaluate(&req, &cancel) {
                    Ok(resp) => {
                        let p = resp
                            .answers
                            .get("smoke_check")
                            .and_then(Answer::as_noul)
                            .unwrap_or(0.0);
                        (
                            true,
                            format!(
                                "OK — model={}, noul={p:.2}, {}ms, {} input tokens (cost ${:.6})",
                                resp.model,
                                resp.duration_ms,
                                resp.usage.input_tokens,
                                resp.usage.effective_cost_usd()
                            ),
                        )
                    }
                    Err(err) => (false, format!("failed ({}): {err}", err.code())),
                }
            }
        };

        let (summarizer_checked, summarizer_ok, summarizer_summary) =
            if settings.summarizer.enabled || settings.summarizer.is_configured() {
                let svc = SummarizerService::new(self.catalog.clone(), Arc::clone(&self.responder));
                match svc.resolve_model(&settings.summarizer) {
                    Ok(model) => {
                        let auth = AuthoritativeState {
                            original_user_objective: "Connectivity smoke test".to_owned(),
                            current_phase: "implementation".to_owned(),
                            active_profile: "test".to_owned(),
                            ..AuthoritativeState::default()
                        };
                        let msgs = vec![llm::Message::User(llm::UserMessage::text(
                            "Ping connectivity test for summarizer.",
                            now_millis(),
                        ))];
                        match svc.generate_handover(
                            &settings.summarizer,
                            "smoke-test",
                            &msgs,
                            &auth,
                            "Brief connectivity test",
                            &cancel,
                        ) {
                            Ok(out) => (
                                true,
                                true,
                                format!(
                                    "OK — {}/{}, {}ms, {} in / {} out tokens",
                                    model.provider,
                                    model.id,
                                    out.duration_ms,
                                    out.input_tokens,
                                    out.output_tokens
                                ),
                            ),
                            Err(err) => (true, false, format!("failed: {err}")),
                        }
                    }
                    Err(err) => (true, false, format!("invalid target: {err}")),
                }
            } else {
                (false, true, "not configured (disabled)".to_owned())
            };

        ConnectionTestReport {
            decision_ok,
            decision_summary,
            summarizer_checked,
            summarizer_ok,
            summarizer_summary,
            validation_issues,
        }
    }

    // -----------------------------------------------------------------------
    // Dry-Run & Shadow Evaluation (Section 25)

    /// Builds a classification input snapshot on the calling thread so dry-run
    /// or shadow evaluation can execute off the UI thread.
    pub fn build_input_snapshot(
        &self,
        prompt: &str,
        trigger: DecisionTrigger,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
    ) -> ClassificationInput {
        let st = lock(&self.state).clone();
        self.build_classification_input(prompt, trigger, &st, session, advisor, ralph, None)
    }

    /// Evaluates a pre-captured dry-run [`ClassificationInput`] off-thread.
    pub fn evaluate_dry_run_input(
        &self,
        input: &ClassificationInput,
    ) -> Result<OrchestrationPlan, String> {
        let settings = self.settings();
        let engine = self.get_or_build_engine(&settings)?;
        let st = lock(&self.state).clone();
        let (cancel, _cancel_guard) = self.arm_cancellation();
        classify_and_plan_initial(
            &engine,
            &settings,
            &self.catalog,
            &st,
            input,
            DecisionTrigger::DryRunEvaluation,
            &cancel,
        )
        .map_err(|e| e.to_string())
    }

    /// Collects eligible historical user prompts from a session transcript for
    /// off-thread shadow evaluation without mutating anything.
    pub fn collect_shadow_inputs(
        &self,
        messages: &[llm::Message],
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        max_prompts: usize,
    ) -> Vec<(usize, String, ClassificationInput)> {
        let st = lock(&self.state).clone();
        let limit = max_prompts.clamp(1, 50);
        // Capture git dirty-file count once for the entire shadow batch instead of
        // spawning git subprocesses per historical message.
        let (_, _, dirty) = read_git_snapshot(&self.workspace_root);
        let cached_changed_files = Some(dirty.len());
        let mut items = Vec::new();
        for (idx, msg) in messages.iter().enumerate() {
            if items.len() >= limit {
                break;
            }
            let llm::Message::User(user) = msg else {
                continue;
            };
            let text = match &user.content {
                llm::UserContent::Text(t) => t.clone(),
                llm::UserContent::Blocks(b) => b
                    .iter()
                    .filter_map(llm::ContentBlock::plain_text)
                    .collect::<Vec<_>>()
                    .join(" "),
            };
            let trimmed = text.trim();
            if trimmed.is_empty()
                || compaction::is_summary_message(msg)
                || advisor::gate_message(trimmed).is_some()
                || trimmed.starts_with(crate::summarizer::HANDOVER_OPEN)
            {
                continue;
            }
            let input = self.build_classification_input(
                trimmed,
                DecisionTrigger::ShadowEvaluation,
                &st,
                session,
                advisor,
                ralph,
                cached_changed_files,
            );
            items.push((idx + 1, trimmed.chars().take(80).collect(), input));
        }
        items
    }

    /// Evaluates pre-collected shadow items off-thread, still enforcing the
    /// external data-sharing policy (`decision.allowShadowExternal`).
    pub fn evaluate_shadow_inputs(
        &self,
        items: &[(usize, String, ClassificationInput)],
    ) -> Result<Vec<ShadowEvalItem>, String> {
        let settings = self.settings();
        let is_local_or_mock = lock(&self.backend_override).is_some()
            || settings
                .decision
                .endpoint
                .as_deref()
                .is_some_and(is_loopback_http_url);
        if !is_local_or_mock && !settings.decision.allow_shadow_external {
            return Err(
                "Shadow evaluation of historical sessions against an external provider requires explicit opt-in: enable `decision.allowShadowExternal` in /auto settings first."
                    .to_owned(),
            );
        }
        let engine = self.get_or_build_engine(&settings)?;
        let st = lock(&self.state).clone();
        let (cancel, _cancel_guard) = self.arm_cancellation();
        let mut results = Vec::new();
        for (index, prompt_preview, input) in items {
            if cancel.is_cancelled() {
                break;
            }
            let plan = classify_and_plan_initial(
                &engine,
                &settings,
                &self.catalog,
                &st,
                input,
                DecisionTrigger::ShadowEvaluation,
                &cancel,
            )
            .map_err(|e| e.to_string())?;
            results.push(ShadowEvalItem {
                index: *index,
                prompt_preview: prompt_preview.clone(),
                plan,
            });
        }
        Ok(results)
    }

    /// Evaluates a representative task prompt without mutating session, model,
    /// files, Ralph, or persisted Auto Mode state.
    pub fn evaluate_dry_run(
        &self,
        prompt: &str,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
    ) -> Result<OrchestrationPlan, String> {
        let input = self.build_input_snapshot(
            prompt,
            DecisionTrigger::DryRunEvaluation,
            session,
            advisor,
            ralph,
        );
        self.evaluate_dry_run_input(&input)
    }

    /// Runs non-executing shadow evaluation over historical user messages.
    ///
    /// Section 25 safeguard: refuses to send historical transcripts to external
    /// endpoints unless `decision.allowShadowExternal == true` (or a local
    /// loopback / mock backend is used).
    pub fn evaluate_shadow(
        &self,
        messages: &[llm::Message],
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        max_prompts: usize,
    ) -> Result<Vec<ShadowEvalItem>, String> {
        let items = self.collect_shadow_inputs(messages, session, advisor, ralph, max_prompts);
        self.evaluate_shadow_inputs(&items)
    }

    // -----------------------------------------------------------------------
    // Live Lifecycle Hooks: Pre-Prompt & Checkpoint Post-Turn

    /// Evaluates a user prompt before submission to the executor.
    ///
    /// Fast-returns immediately in Manual mode with zero overhead.
    pub fn before_user_prompt(
        &self,
        prompt: &str,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> PromptHookResult {
        if !self.is_active() {
            return PromptHookResult::Proceed {
                applied_plan: None,
                notices: Vec::new(),
            };
        }
        self.sync_advisor_usage(advisor, &session.agent().session_id());
        let settings = self.settings();
        let st_snapshot = lock(&self.state).clone();
        if st_snapshot.paused || st_snapshot.phase == LifecyclePhase::Paused {
            return PromptHookResult::Paused {
                reason: st_snapshot.pause_reason.unwrap_or_else(|| {
                    "Auto Mode is paused; run /auto resume to continue.".to_owned()
                }),
                plan: None,
            };
        }
        if st_snapshot.phase == LifecyclePhase::Blocked {
            return PromptHookResult::Paused {
                reason: st_snapshot.pause_reason.unwrap_or_else(|| {
                    "Auto Mode task is blocked; run /auto resume or /auto reset before continuing."
                        .to_owned()
                }),
                plan: None,
            };
        }
        if st_snapshot.phase == LifecyclePhase::Cancelled {
            return PromptHookResult::Paused {
                reason: st_snapshot.pause_reason.unwrap_or_else(|| {
                    "Auto Mode task was cancelled; run /auto resume or /auto reset to start a new task."
                        .to_owned()
                }),
                plan: None,
            };
        }
        // Safe-boundary profile/phase/override reconciliation BEFORE consulting
        // Jev or dispatching the user prompt so an incompatible profile or
        // pending override is ALWAYS applied atomically first.
        let mut pre_prompt_notices: Vec<String> = Vec::new();
        match self.reconcile_profile_phase_and_override(session, advisor, ralph, sync_advisor) {
            Ok((_, mut rec_notices)) => {
                pre_prompt_notices.append(&mut rec_notices);
            }
            Err(err) => {
                let reason = format!(
                    "Profile/phase reconciliation failed prior to turn dispatch ({err}); paused without dispatching an incompatible team."
                );
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                self.sync_live_snapshot(session, advisor, ralph);
                return PromptHookResult::Paused { reason, plan: None };
            }
        }
        for n in pre_prompt_notices {
            self.notices.push(NOTICE_KIND, n);
        }
        let st_snapshot = lock(&self.state).clone();

        // Deterministic lifecycle invariant (Section 6 & 7): if a completed
        // Stage 1 or Stage 2 audit result is already persisted, reconcile it
        // deterministically BEFORE consulting Jev so Jev's discretionary
        // `task-continuation` retention NEVER pins or repeats a completed stage!
        let has_completed_audit_stage = (st_snapshot.phase
            == LifecyclePhase::IndependentAuditStage1
            && st_snapshot
                .active_audit
                .as_ref()
                .is_some_and(AuditResultRecord::is_completed_stage1))
            || (st_snapshot.phase == LifecyclePhase::IndependentAuditStage2
                && st_snapshot
                    .active_audit
                    .as_ref()
                    .is_some_and(AuditResultRecord::is_completed_stage2));
        if has_completed_audit_stage {
            let (cancel, _cancel_guard) = self.arm_cancellation();
            let rec = self.reconcile_lifecycle(
                ReconcileSource::StartupRecovery,
                "",
                true,
                session,
                advisor,
                ralph,
                sync_advisor,
                &cancel,
            );
            if rec.paused {
                let reason = lock(&self.state)
                    .pause_reason
                    .clone()
                    .or_else(|| rec.notices.last().cloned())
                    .unwrap_or_else(|| "Auto Mode paused during audit reconciliation.".to_owned());
                return PromptHookResult::Paused { reason, plan: None };
            }
            if rec.awaiting_user_approval
                && let Some(pending) = lock(&self.state).pending_transition.clone()
            {
                let summary = format_plan_approval_summary(&pending.plan);
                return PromptHookResult::AwaitingApproval {
                    plan: pending.plan,
                    summary,
                };
            }
            return PromptHookResult::Proceed {
                applied_plan: None,
                notices: rec.notices,
            };
        }
        let in_protected_phase = st_snapshot.phase.is_audit()
            || st_snapshot.phase == LifecyclePhase::Hardening
            || st_snapshot.active_audit.is_some();
        let has_active_mission = in_protected_phase
            || (!matches!(
                st_snapshot.phase,
                LifecyclePhase::Idle | LifecyclePhase::Completed | LifecyclePhase::Cancelled
            ) && (!st_snapshot.original_objective.is_empty()
                || !st_snapshot.active_profile.is_empty()
                || st_snapshot.task_id > 0));
        let trigger = if !has_active_mission {
            DecisionTrigger::InitialTask
        } else {
            DecisionTrigger::FollowUpMessage
        };
        if let Err(gate_msg) = check_decision_gate(trigger, &settings, &st_snapshot, now_millis()) {
            return PromptHookResult::Proceed {
                applied_plan: None,
                notices: vec![format!(
                    "Auto Mode decision skipped ({gate_msg}); retaining current setup."
                )],
            };
        }
        let engine = match self.get_or_build_engine(&settings) {
            Ok(e) => e,
            Err(err) => {
                return self.handle_decision_error(
                    &settings,
                    &err,
                    session,
                    advisor,
                    ralph,
                    sync_advisor,
                );
            }
        };

        let input = self.build_classification_input(
            prompt,
            trigger,
            &st_snapshot,
            session,
            advisor,
            ralph,
            None,
        );
        let jev_label = short_model_display(&settings.decision.model);
        let plan = {
            self.activity.set_role(
                RoleId::DecisionEngine,
                ActivityState::WaitingForJev,
                jev_label.clone(),
                format!("Classifying {}", trigger.as_str()),
                Some("Waiting for Jev decision engine".to_owned()),
                Some(settings.decision.timeout_seconds),
            );
            let (cancel, _cancel_guard) = self.arm_cancellation();
            match classify_and_plan_initial(
                &engine,
                &settings,
                &self.catalog,
                &st_snapshot,
                &input,
                trigger,
                &cancel,
            ) {
                Ok(p) => {
                    self.activity.clear_role(
                        RoleId::DecisionEngine,
                        ActivityState::Idle,
                        format_jev_activity_detail(&p),
                    );
                    p
                }
                Err(err) => {
                    let was_cancelled = cancel.is_cancelled() || err.code() == "cancelled";
                    drop(_cancel_guard);
                    if was_cancelled {
                        self.activity.clear_role(
                            RoleId::DecisionEngine,
                            ActivityState::Idle,
                            "Cancelled by user",
                        );
                        return PromptHookResult::Paused {
                            reason: "Request cancelled by user.".to_owned(),
                            plan: None,
                        };
                    }
                    self.activity.clear_role(
                        RoleId::DecisionEngine,
                        ActivityState::Failed,
                        format!("Unavailable: {}", err.code()),
                    );
                    return self.handle_decision_error(
                        &settings,
                        &err.to_string(),
                        session,
                        advisor,
                        ralph,
                        sync_advisor,
                    );
                }
            }
        };

        // Update decision counters, Ralph mission eligibility, & budgets.
        {
            let mut st = lock(&self.state);
            let in_protected_now = st.phase.is_audit()
                || st.phase == LifecyclePhase::Hardening
                || st.active_audit.is_some();
            if !plan.is_continuation && trigger == DecisionTrigger::InitialTask && !in_protected_now
            {
                st.task_id = st.task_id.saturating_add(1);
                st.original_objective = prompt.trim().chars().take(4_000).collect();
                st.task_started_at_ms = now_millis();
                st.decisions_in_task = 0;
                st.summarizations_in_task = 0;
                st.audits_in_task = 0;
                st.hardening_cycles_in_task = 0;
                st.hardening_continuation_turns = 0;
                st.consecutive_no_progress_continuations = 0;
                st.hardening_resolution_submitted = false;
                st.hardening_advisor_reviewed = false;
                st.hardening_advisor_consultation_id = None;
                st.escalations_in_task = 0;
                st.rotations_in_task = 0;
                st.consecutive_failures = 0;
                st.unproductive_turns = 0;
                st.active_audit = None;
                st.suspended_ralph_loop = None;
                st.inconsistent_audit_notice = None;
                let return_has_ralph = settings
                    .resolved_return_profile()
                    .and_then(|n| settings.profiles.get(n))
                    .is_some_and(|p| p.ralph_enabled);
                st.ralph_mission_authorized = plan.activate_ralph
                    || (plan.category.is_substantive_engineering()
                        && plan.complexity >= 3
                        && !matches!(
                            plan.category,
                            crate::auto_config::TaskCategory::GeneralQuestion
                                | crate::auto_config::TaskCategory::SimpleModification
                        )
                        && return_has_ralph);
            }
            if !plan.jev_cached {
                st.decisions_in_task = st.decisions_in_task.saturating_add(1);
                st.decisions_in_session = st.decisions_in_session.saturating_add(1);
                st.budgets.decision_engine.calls =
                    st.budgets.decision_engine.calls.saturating_add(1);
                st.budgets.decision_engine.input_tokens = st
                    .budgets
                    .decision_engine
                    .input_tokens
                    .saturating_add(plan.jev_input_tokens);
                if plan.jev_cost_usd.is_finite() && plan.jev_cost_usd > 0.0 {
                    st.budgets.decision_engine.metered_cost_usd += plan.jev_cost_usd;
                }
                let jev_model = if !plan.jev_model.trim().is_empty() {
                    plan.jev_model.trim()
                } else {
                    settings.decision.model.trim()
                };
                let jev_unknown = u32::from(plan.jev_cost_usd <= 0.0 && plan.jev_input_tokens > 0);
                st.budgets.record_model_usage(
                    settings.decision.provider.as_str(),
                    jev_model,
                    "Decision engine",
                    1,
                    plan.jev_input_tokens,
                    0,
                    plan.jev_cost_usd,
                    jev_unknown,
                );
            }
            st.last_decision_at_ms = now_millis();
            st.current_category = Some(plan.category);
            st.current_complexity = Some(plan.complexity);
            st.current_risk = Some(plan.risk);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }

        if plan.pause_required {
            let reason = if !plan.rejections.is_empty() {
                plan.rejections.join("; ")
            } else {
                plan.rationale.clone()
            };
            let prior_phase = lock(&self.state).phase;
            self.record_history_with_phases(
                &plan,
                prior_phase,
                LifecyclePhase::Paused,
                false,
                plan.canonical_policy_outcome(),
            );
            self.pause(Some(reason.clone()));
            self.sync_session_label(session);
            self.sync_live_snapshot(session, advisor, ralph);
            return PromptHookResult::Paused {
                reason,
                plan: Some(plan),
            };
        }

        if plan.requires_user_approval {
            let summary = format_plan_approval_summary(&plan);
            let mut st = lock(&self.state);
            st.pending_transition = Some(PendingTransition {
                created_at_ms: now_millis(),
                plan: plan.clone(),
                prompt_summary: prompt.chars().take(120).collect(),
            });
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            drop(st);
            self.record_history(&plan, false, "awaiting-approval");
            self.activity.set_role(
                RoleId::Lifecycle,
                ActivityState::WaitingForUserApproval,
                "Auto Mode",
                "Awaiting transition approval",
                Some("Run /auto approve or /auto reject".to_owned()),
                None,
            );
            self.sync_live_snapshot(session, advisor, ralph);
            return PromptHookResult::AwaitingApproval { plan, summary };
        }

        match self.execute_plan(&plan, session, advisor, ralph, sync_advisor) {
            Ok(notices) => {
                self.sync_live_snapshot(session, advisor, ralph);
                PromptHookResult::Proceed {
                    applied_plan: Some(plan),
                    notices,
                }
            }
            Err(err) => {
                self.notices.push(
                    NOTICE_KIND,
                    format!("Transition failed (source state preserved): {err}"),
                );
                self.sync_live_snapshot(session, advisor, ralph);
                PromptHookResult::Paused {
                    reason: err,
                    plan: Some(plan),
                }
            }
        }
    }

    /// Approves and executes a staged Assisted Auto [`PendingTransition`].
    pub fn approve_pending(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> Result<Vec<String>, String> {
        let (notices, _, _) =
            self.approve_pending_with_dispatch(session, advisor, ralph, sync_advisor)?;
        Ok(notices)
    }

    /// Approves a staged Assisted Auto [`PendingTransition`] and returns
    /// `(notices, optional_follow_up_prompt, optional_dispatch_id)` so the
    /// frontend dispatches the next lifecycle stage immediately without idling.
    #[allow(clippy::type_complexity)]
    pub fn approve_pending_with_dispatch(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> Result<(Vec<String>, Option<String>, Option<String>), String> {
        let pending = lock(&self.state)
            .pending_transition
            .clone()
            .ok_or_else(|| "No pending Auto Mode transition awaits approval.".to_owned())?;
        let mut plan = pending.plan.clone();
        plan.requires_user_approval = false;
        let prev_phase = lock(&self.state).phase;
        let settings = self.settings();

        // Re-validate pending transition compatibility before mutating state!
        if let Some(ref target_prof_name) = plan.effective_profile
            && !target_prof_name.is_empty()
        {
            let prof = settings.profiles.get(target_prof_name).ok_or_else(|| {
                format!(
                    "pending transition target profile {target_prof_name:?} is no longer defined"
                )
            })?;
            validate_profile_phase_compatibility(plan.target_phase, prof, &settings)?;
        }

        // Special deterministic Stage 1 -> Stage 2 progression path preserving
        // Stage 1 evidence and building the authoritative Stage 2 prompt.
        if prev_phase == LifecyclePhase::IndependentAuditStage1
            && plan.target_phase == LifecyclePhase::IndependentAuditStage2
        {
            let st_now = lock(&self.state).clone();
            let narrative = st_now
                .audit_stage1_report
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    st_now.active_audit.as_ref().map(|r| {
                        if !r.raw_narrative_excerpt.trim().is_empty() {
                            r.raw_narrative_excerpt.clone()
                        } else {
                            r.synthesized_stage1_summary()
                        }
                    })
                })
                .unwrap_or_default();
            let (prompt, dispatch_id) = self.complete_audit_stage1_with_dispatch(
                narrative,
                Some(session),
                advisor.consultation_count(),
            )?;
            self.clear_pending_approval_activity("Independent Audit Stage 2");
            sync_advisor();
            self.sync_live_snapshot(session, advisor, ralph);
            return Ok((
                vec![
                    "Approved Assisted Auto transition: advancing from Independent Audit Stage 1 to Stage 2 reconciliation."
                        .to_owned(),
                ],
                Some(prompt),
                Some(dispatch_id),
            ));
        }

        let result = self.execute_plan(&plan, session, advisor, ralph, sync_advisor);
        match result {
            Ok(notices) => {
                let st_after = lock(&self.state).clone();
                self.clear_pending_approval_activity(st_after.phase.title());
                let next_prompt = if st_after.phase == LifecyclePhase::IndependentAuditStage1
                    && prev_phase != LifecyclePhase::IndependentAuditStage1
                {
                    Some((
                        format!(
                            "{} Begin Independent Audit Stage 1 now. Follow the isolated Stage 1 audit brief above and report your independent engineering assessment grounded in direct inspection of the repository.",
                            crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                        ),
                        "approved transition into Independent Audit Stage 1".to_owned(),
                    ))
                } else if st_after.phase == LifecyclePhase::Hardening
                    && prev_phase != LifecyclePhase::Hardening
                {
                    Some((
                        self.build_hardening_kickoff_for_active_audit()
                            .unwrap_or_else(|| {
                                format!(
                                    "{} Enter feature-freeze hardening now: resolve the confirmed audit findings without adding unrelated scope, and run fresh verification checks.",
                                    crate::auto_lifecycle::AUTO_INTERNAL_PROMPT_PREFIX
                                )
                            }),
                        "approved transition into targeted hardening".to_owned(),
                    ))
                } else if st_after.phase == LifecyclePhase::Implementation
                    && (prev_phase.is_audit() || prev_phase == LifecyclePhase::Hardening)
                {
                    self.build_ralph_continuation_prompt(session, ralph)
                        .map(|p| (p, "approved return to sustained development".to_owned()))
                } else {
                    None
                };
                let (follow_up, dispatch_id) = match next_prompt {
                    Some((prompt, reason)) => {
                        let tx_id = st_after
                            .history
                            .back()
                            .map(|h| format!("h-{}", h.id))
                            .unwrap_or_else(|| format!("approve-{}", now_millis()));
                        let did = self.stage_pending_dispatch(
                            tx_id,
                            st_after.phase,
                            st_after.active_profile.clone(),
                            prompt.clone(),
                            reason,
                        );
                        (Some(prompt), Some(did))
                    }
                    None => (None, None),
                };
                self.sync_live_snapshot(session, advisor, ralph);
                Ok((notices, follow_up, dispatch_id))
            }
            Err(err) => {
                // Preserve pending_transition on rollback so the user sees the
                // exact failure and can retry or reject cleanly.
                self.sync_live_snapshot(session, advisor, ralph);
                Err(err)
            }
        }
    }

    /// Rejects a staged Assisted Auto [`PendingTransition`], retaining current profile.
    pub fn reject_pending(&self) -> Result<String, String> {
        let mut st = lock(&self.state);
        let Some(pending) = st.pending_transition.take() else {
            return Err("No pending Auto Mode transition awaits approval.".to_owned());
        };
        let entry = DecisionHistoryEntry {
            id: 0,
            timestamp_ms: now_millis(),
            trigger: pending.plan.trigger.as_str().to_owned(),
            category: pending.plan.category.as_str().to_owned(),
            complexity: pending.plan.complexity,
            risk: pending.plan.risk.as_str().to_owned(),
            selected_profile: pending.plan.effective_profile.clone().unwrap_or_default(),
            confidence: pending.plan.overall_confidence,
            jev_confidence: pending.plan.effective_jev_confidence(),
            jev_recommendation: pending.plan.jev_recommendation.clone(),
            confidence_kind: pending.plan.confidence_kind.clone(),
            applied_threshold: pending.plan.applied_threshold,
            decision_authority: DecisionAuthority::UserOverride,
            jev_recommendation_status: "rejected-by-user".to_owned(),
            policy_outcome: "rejected-by-user".to_owned(),
            from_phase: st.phase.as_str().to_owned(),
            to_phase: st.phase.as_str().to_owned(),
            from_profile: st.active_profile.clone(),
            to_profile: st.active_profile.clone(),
            context_strategy: "continue".to_owned(),
            succeeded: false,
            rationale: "User rejected Assisted Auto recommendation; retained current profile."
                .to_owned(),
            budget_note: String::new(),
        };
        st.push_history(entry);
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.activity.clear_role(
            RoleId::Lifecycle,
            ActivityState::Idle,
            "Retained current profile",
        );
        Ok(
            "Rejected pending Auto Mode recommendation; continuing with current profile."
                .to_owned(),
        )
    }

    /// Evaluates meaningful post-turn lifecycle checkpoints (periodic audits,
    /// repeated failures, context pressure, audit/hardening transitions).
    ///
    /// Never invokes Jev on every token or minor edit — checks deterministic
    /// gates first and only queries Jev at meaningful checkpoints. Validated
    /// hardening completions are governed deterministically even when Jev
    /// returns low confidence, malformed output, timeout, or is unavailable.
    #[allow(clippy::too_many_arguments)]
    pub fn on_checkpoint(
        &self,
        trigger: DecisionTrigger,
        active_context_percent: Option<u8>,
        verified_changed_files: usize,
        milestone_completed: bool,
        release_readiness: bool,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> Result<Option<OrchestrationPlan>, String> {
        if !self.is_active() {
            return Ok(None);
        }
        self.sync_advisor_usage(advisor, &session.agent().session_id());
        let settings = self.settings();
        let mut st_snap = {
            let mut st = lock(&self.state);
            if st.paused || st.phase.is_terminal_or_halted() {
                return Ok(None);
            }
            st.turn_counter = st.turn_counter.saturating_add(1);
            st.last_effective_mode = Some(self.mode());
            st.clone()
        };

        // Check deterministic periodic audit trigger using substantive code changes
        // since the last completed audit/hardening checkpoint (never counting docs-only
        // edits or stale pre-hardening changes!).
        let ralph_iter = ralph
            .and_then(|r| r.current().ok().flatten())
            .map_or(0, |l| l.iteration);
        let (git_code_changes, cur_git_commit, unchanged_since_audit) =
            substantive_changed_code_files_since(
                &self.workspace_root,
                st_snap.last_audit_git_commit.as_deref(),
            );
        let effective_code_changes = if cur_git_commit.is_some() {
            git_code_changes
        } else {
            verified_changed_files
        };
        let audit_due = is_periodic_audit_due_with_context(
            &settings,
            &st_snap,
            &AuditEvaluationContext {
                ralph_iteration: ralph_iter,
                verified_changed_code_files: effective_code_changes,
                milestone_completed,
                milestone_key: cur_git_commit.as_deref(),
                release_readiness,
                current_git_commit: cur_git_commit.as_deref(),
                unchanged_since_last_audit: unchanged_since_audit,
                has_critical_finding: st_snap
                    .audit_findings
                    .iter()
                    .any(|f| !f.resolved && f.severity.eq_ignore_ascii_case("critical")),
                now_ms: now_millis(),
            },
        );
        let effective_trigger = if audit_due.is_some() {
            DecisionTrigger::AuditTriggered
        } else {
            trigger
        };

        let checkpoint_summary = if let Some(ref due) = audit_due {
            due.clone()
        } else if effective_trigger == DecisionTrigger::AuditComplete {
            if let Some(ref rec) = st_snap.active_audit {
                format!("Audit completion checkpoint: {}", rec.compact_summary())
            } else if st_snap.open_blocking_findings_count() > 0 {
                format!(
                    "Audit completion checkpoint: {} open blocking audit finding(s) recorded",
                    st_snap.open_blocking_findings_count()
                )
            } else {
                "Audit completion checkpoint: NO validated structured audit result submitted"
                    .to_owned()
            }
        } else if effective_trigger == DecisionTrigger::HardeningComplete
            || st_snap.phase == LifecyclePhase::Hardening
        {
            format!(
                "Hardening checkpoint: openBlockingFindings={}, freshPassingChecks={}, activeBgJobs={}",
                st_snap.open_blocking_findings_count(),
                advisor.has_fresh_passing_checks(),
                self.background.active_jobs().len()
            )
        } else {
            format!(
                "Evaluate checkpoint engineering state (phase={}, profile={})",
                st_snap.phase.as_str(),
                st_snap.active_profile
            )
        };
        let mut input = self.build_classification_input(
            &checkpoint_summary,
            effective_trigger,
            &st_snap,
            session,
            advisor,
            ralph,
            Some(effective_code_changes),
        );
        input.active_context_percent = active_context_percent;
        input.changed_files_count = effective_code_changes;
        input.current_git_commit = cur_git_commit;
        input.unchanged_since_last_audit = unchanged_since_audit;
        input.development_turns_since_last_audit = st_snap.development_turns_since_last_audit;

        // Evaluate deterministic hardening acceptance criteria whenever in Hardening.
        let hardening_acceptance = if effective_trigger == DecisionTrigger::HardeningComplete
            || (st_snap.phase == LifecyclePhase::Hardening
                && effective_trigger != DecisionTrigger::AuditTriggered)
        {
            Some(evaluate_hardening_acceptance(
                &st_snap,
                &settings,
                &self.catalog,
                &input,
                false,
            ))
        } else {
            None
        };
        let eval_trigger = if hardening_acceptance
            .as_ref()
            .is_some_and(|acc| acc.satisfied)
        {
            DecisionTrigger::HardeningComplete
        } else {
            effective_trigger
        };

        let audit_blocking_mandatory = eval_trigger == DecisionTrigger::AuditComplete
            && st_snap.phase.is_audit()
            && st_snap.active_audit.as_ref().is_some_and(|a| {
                a.status.is_valid_submitted_outcome()
                    && (a.has_blocking_findings() || a.requires_hardening)
            })
            && !(settings.audit.two_stage_independent
                && st_snap.phase == LifecyclePhase::IndependentAuditStage1);

        let decision_gate_ok =
            check_decision_gate(eval_trigger, &settings, &st_snap, now_millis()).is_ok();
        if !decision_gate_ok {
            if let Some(ref acc) = hardening_acceptance
                && acc.satisfied
            {
                let plan = build_deterministic_hardening_complete_plan(
                    &st_snap,
                    &settings,
                    &input,
                    acc,
                    None,
                    Some("skipped due to Jev decision cooldown/budget gate"),
                    settings.decision.model.clone(),
                    0,
                    0,
                    0.0,
                );
                if plan.requires_user_approval {
                    let summary = self.stage_assisted_plan(
                        &plan,
                        eval_trigger.as_str(),
                        session,
                        advisor,
                        ralph,
                    );
                    self.notices.push(NOTICE_KIND, summary);
                    return Ok(Some(plan));
                }
                let notices = self.execute_plan(&plan, session, advisor, ralph, sync_advisor)?;
                for n in notices {
                    self.notices.push(NOTICE_KIND, n);
                }
                self.sync_live_snapshot(session, advisor, ralph);
                return Ok(Some(plan));
            }
            if audit_blocking_mandatory {
                let plan = build_deterministic_audit_hardening_plan(
                    &st_snap,
                    &settings,
                    &self.catalog,
                    &input,
                    Some("skipped due to Jev decision cooldown/budget gate"),
                );
                if plan.pause_required {
                    let reason = if !plan.rejections.is_empty() {
                        plan.rejections.join("; ")
                    } else {
                        plan.rationale.clone()
                    };
                    self.record_history_with_phases(
                        &plan,
                        st_snap.phase,
                        LifecyclePhase::Paused,
                        false,
                        plan.canonical_policy_outcome(),
                    );
                    self.pause(Some(reason));
                    self.sync_session_label(session);
                    self.sync_live_snapshot(session, advisor, ralph);
                    return Ok(Some(plan));
                }
                if plan.requires_user_approval {
                    let summary = self.stage_assisted_plan(
                        &plan,
                        eval_trigger.as_str(),
                        session,
                        advisor,
                        ralph,
                    );
                    self.notices.push(NOTICE_KIND, summary);
                    return Ok(Some(plan));
                }
                let notices = self.execute_plan(&plan, session, advisor, ralph, sync_advisor)?;
                for n in notices {
                    self.notices.push(NOTICE_KIND, n);
                }
                self.sync_live_snapshot(session, advisor, ralph);
                return Ok(Some(plan));
            }
            return Ok(None);
        }

        let jev_label = short_model_display(&settings.decision.model);
        let plan_result: Result<OrchestrationPlan, String> =
            match self.get_or_build_engine(&settings) {
                Ok(engine) => {
                    self.activity.set_role(
                        RoleId::DecisionEngine,
                        ActivityState::WaitingForJev,
                        jev_label.clone(),
                        format!("Checkpoint ({})", eval_trigger.as_str()),
                        Some("Waiting for Jev decision engine".to_owned()),
                        Some(settings.decision.timeout_seconds),
                    );
                    let (cancel, _cancel_guard) = self.arm_cancellation();
                    let res = classify_and_plan_checkpoint(
                        &engine,
                        &settings,
                        &self.catalog,
                        &st_snap,
                        &input,
                        eval_trigger,
                        &cancel,
                    );
                    match res {
                        Ok(p) => {
                            self.activity.clear_role(
                                RoleId::DecisionEngine,
                                ActivityState::Idle,
                                format_jev_activity_detail(&p),
                            );
                            Ok(p)
                        }
                        Err(err) => {
                            self.activity.clear_role(
                                RoleId::DecisionEngine,
                                ActivityState::Failed,
                                format!("Unavailable: {}", err.code()),
                            );
                            Err(err.to_string())
                        }
                    }
                }
                Err(err) => {
                    self.activity.clear_role(
                        RoleId::DecisionEngine,
                        ActivityState::Failed,
                        "Engine config error",
                    );
                    Err(err)
                }
            };

        let plan = match plan_result {
            Ok(p) => p,
            Err(msg) => {
                // Deterministic hardening completion is NEVER vetoed by Jev failure,
                // timeout, malformed output, or unavailability!
                if let Some(ref acc) = hardening_acceptance {
                    if acc.satisfied {
                        build_deterministic_hardening_complete_plan(
                            &st_snap,
                            &settings,
                            &input,
                            acc,
                            None,
                            Some(&format!("unavailable ({msg})")),
                            settings.decision.model.clone(),
                            0,
                            0,
                            0.0,
                        )
                    } else if acc.pause_required {
                        let reason = format!(
                            "Hardening cannot exit automatically (Jev unavailable: {msg}): {}",
                            acc.missing_requirements.join("; ")
                        );
                        OrchestrationPlan {
                            trigger: eval_trigger,
                            is_continuation: true,
                            is_substantive: true,
                            category: st_snap
                                .current_category
                                .unwrap_or(crate::auto_config::TaskCategory::ProjectContinuation),
                            complexity: st_snap.current_complexity.unwrap_or(3),
                            risk: st_snap
                                .current_risk
                                .unwrap_or(crate::auto_config::RiskLevel::High),
                            overall_confidence: 0.0,
                            jev_confidence: None,
                            jev_recommendation: "unavailable".to_owned(),
                            decision_authority: DecisionAuthority::DeterministicPolicy,
                            jev_recommendation_status: "jev-unavailable".to_owned(),
                            confidence_kind: "deterministic-policy".to_owned(),
                            applied_threshold: None,
                            effective_profile: Some(st_snap.active_profile.clone()),
                            recommended_profile: Some(st_snap.active_profile.clone()),
                            target_phase: st_snap.phase,
                            context_strategy: ContextStrategy::Continue,
                            pause_required: true,
                            accepted_by_policy: false,
                            rejections: acc.missing_requirements.clone(),
                            rationale: reason,
                            ..OrchestrationPlan::default()
                        }
                    } else {
                        // Missing hardening requirements: retain Hardening deterministically
                        // naming the exact unsatisfied criteria (never falsely complete!).
                        OrchestrationPlan {
                            trigger: eval_trigger,
                            is_continuation: true,
                            is_substantive: true,
                            category: st_snap
                                .current_category
                                .unwrap_or(crate::auto_config::TaskCategory::ProjectContinuation),
                            complexity: st_snap.current_complexity.unwrap_or(3),
                            risk: st_snap
                                .current_risk
                                .unwrap_or(crate::auto_config::RiskLevel::High),
                            overall_confidence: 0.0,
                            jev_confidence: None,
                            jev_recommendation: "unavailable".to_owned(),
                            decision_authority: DecisionAuthority::DeterministicPolicy,
                            jev_recommendation_status: "jev-unavailable".to_owned(),
                            confidence_kind: "deterministic-policy".to_owned(),
                            applied_threshold: None,
                            effective_profile: Some(st_snap.active_profile.clone()),
                            recommended_profile: Some(st_snap.active_profile.clone()),
                            target_phase: LifecyclePhase::Hardening,
                            context_strategy: ContextStrategy::Continue,
                            pause_required: false,
                            accepted_by_policy: true,
                            warnings: vec![format!(
                                "Jev unavailable ({msg}); deterministic hardening gate applied"
                            )],
                            rationale: format!(
                                "deterministic policy: retaining hardening — missing requirement(s): {}",
                                acc.missing_requirements.join("; ")
                            ),
                            ..OrchestrationPlan::default()
                        }
                    }
                } else if audit_blocking_mandatory {
                    // Validated blocking audit findings MUST enter Hardening (or pause
                    // explicitly if no hardening profile / max cycles) even when Jev
                    // times out, returns 429/503, or produces malformed output!
                    build_deterministic_audit_hardening_plan(
                        &st_snap,
                        &settings,
                        &self.catalog,
                        &input,
                        Some(&format!("unavailable ({msg})")),
                    )
                } else {
                    if settings.decision.on_failure
                        == crate::auto_config::DecisionFailurePolicy::Pause
                    {
                        self.pause(Some(format!(
                            "Checkpoint decision engine failure ({msg}); paused per policy."
                        )));
                        self.sync_session_label(session);
                        self.sync_live_snapshot(session, advisor, ralph);
                    }
                    return Err(msg);
                }
            }
        };

        // Update decision counters & budgets.
        {
            let mut st = lock(&self.state);
            if !plan.jev_cached
                && plan.jev_recommendation_status != "jev-unavailable"
                && plan.jev_recommendation_status
                    != "deterministic-hardening-complete-jev-unavailable"
                && plan.jev_recommendation_status != "deterministic-audit-hardening-jev-unavailable"
            {
                st.decisions_in_task = st.decisions_in_task.saturating_add(1);
                st.decisions_in_session = st.decisions_in_session.saturating_add(1);
                st.budgets.decision_engine.calls =
                    st.budgets.decision_engine.calls.saturating_add(1);
                st.budgets.decision_engine.input_tokens = st
                    .budgets
                    .decision_engine
                    .input_tokens
                    .saturating_add(plan.jev_input_tokens);
                if plan.jev_cost_usd.is_finite() && plan.jev_cost_usd > 0.0 {
                    st.budgets.decision_engine.metered_cost_usd += plan.jev_cost_usd;
                }
                let jev_model = if !plan.jev_model.trim().is_empty() {
                    plan.jev_model.trim()
                } else {
                    settings.decision.model.trim()
                };
                let jev_unknown = u32::from(plan.jev_cost_usd <= 0.0 && plan.jev_input_tokens > 0);
                st.budgets.record_model_usage(
                    settings.decision.provider.as_str(),
                    jev_model,
                    "Decision engine",
                    1,
                    plan.jev_input_tokens,
                    0,
                    plan.jev_cost_usd,
                    jev_unknown,
                );
            }
            st.last_decision_at_ms = now_millis();
            st_snap = st.clone();
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }

        if plan.pause_required {
            let reason = if !plan.rejections.is_empty() {
                plan.rejections.join("; ")
            } else {
                plan.rationale.clone()
            };
            // Record history BEFORE self.pause() so from_phase is the actual
            // pre-pause phase (e.g. `hardening -> paused`), never `paused -> hardening`!
            self.record_history_with_phases(
                &plan,
                st_snap.phase,
                LifecyclePhase::Paused,
                false,
                plan.canonical_policy_outcome(),
            );
            self.pause(Some(reason.clone()));
            self.sync_session_label(session);
            self.sync_live_snapshot(session, advisor, ralph);
            self.notices
                .push(NOTICE_KIND, format!("Auto Mode paused: {reason}"));
            return Ok(Some(plan));
        }

        if !plan.rejections.is_empty() {
            self.record_history(&plan, false, "rejected");
            self.notices.push(
                NOTICE_KIND,
                format!(
                    "Checkpoint rejected by policy: {}",
                    plan.rejections.join("; ")
                ),
            );
            self.sync_live_snapshot(session, advisor, ralph);
            return Ok(Some(plan));
        }

        let no_change = plan.target_phase == st_snap.phase
            && plan
                .effective_profile
                .as_deref()
                .is_none_or(|p| p == st_snap.active_profile)
            && plan.context_strategy == ContextStrategy::Continue;
        if no_change {
            let outcome = if plan.decision_authority == DecisionAuthority::DeterministicFallback {
                plan.canonical_policy_outcome()
            } else {
                "retained"
            };
            self.record_history(
                &plan,
                plan.decision_authority != DecisionAuthority::DeterministicFallback,
                outcome,
            );
            self.sync_live_snapshot(session, advisor, ralph);
            return Ok(Some(plan));
        }

        if plan.requires_user_approval {
            let summary =
                self.stage_assisted_plan(&plan, eval_trigger.as_str(), session, advisor, ralph);
            self.notices.push(NOTICE_KIND, summary);
            return Ok(Some(plan));
        }

        let notices = self.execute_plan(&plan, session, advisor, ralph, sync_advisor)?;
        for n in notices {
            self.notices.push(NOTICE_KIND, n);
        }
        self.sync_live_snapshot(session, advisor, ralph);
        Ok(Some(plan))
    }

    /// Synchronizes newly incurred advisor and arbitrator usage (calls, tokens,
    /// and metered USD cost) from [`AdvisorRuntime`] into `PersistedAutoState.budgets`,
    /// attributing each new record to its actual `(provider, model)` and persisting
    /// watermarks so restarts and role switches never double-count.
    pub fn sync_advisor_usage(&self, advisor: &AdvisorRuntime, session_id: &str) {
        if !self.is_active() {
            return;
        }
        let ov = advisor.overview();
        let mut wm = lock(&self.advisor_sync_watermark);
        if wm.session_id != session_id {
            wm.session_id = session_id.to_owned();
            wm.advisor_calls = 0;
            wm.advisor_in = 0;
            wm.advisor_out = 0;
            wm.advisor_cost_usd = 0.0;
            wm.arbitrator_calls = 0;
            wm.arbitrator_in = 0;
            wm.arbitrator_out = 0;
            wm.arbitrator_cost_usd = 0.0;
        }
        let prev_adv_calls = wm.advisor_calls as usize;
        let prev_arb_calls = wm.arbitrator_calls as usize;
        let d_adv_calls = ov.totals.consultations.saturating_sub(wm.advisor_calls);
        let d_adv_in = ov.totals.input_tokens.saturating_sub(wm.advisor_in);
        let d_adv_out = ov.totals.output_tokens.saturating_sub(wm.advisor_out);
        let d_adv_cost = (ov.totals.metered_cost_usd - wm.advisor_cost_usd).max(0.0);
        let d_arb_calls = ov
            .arbitration_totals
            .arbitrations
            .saturating_sub(wm.arbitrator_calls);
        let d_arb_in = ov
            .arbitration_totals
            .input_tokens
            .saturating_sub(wm.arbitrator_in);
        let d_arb_out = ov
            .arbitration_totals
            .output_tokens
            .saturating_sub(wm.arbitrator_out);
        let d_arb_cost = (ov.arbitration_totals.metered_cost_usd - wm.arbitrator_cost_usd).max(0.0);

        if d_adv_calls == 0
            && d_adv_in == 0
            && d_adv_out == 0
            && d_adv_cost == 0.0
            && d_arb_calls == 0
            && d_arb_in == 0
            && d_arb_out == 0
            && d_arb_cost == 0.0
        {
            return;
        }
        wm.advisor_calls = ov.totals.consultations;
        wm.advisor_in = ov.totals.input_tokens;
        wm.advisor_out = ov.totals.output_tokens;
        wm.advisor_cost_usd = ov.totals.metered_cost_usd;
        wm.arbitrator_calls = ov.arbitration_totals.arbitrations;
        wm.arbitrator_in = ov.arbitration_totals.input_tokens;
        wm.arbitrator_out = ov.arbitration_totals.output_tokens;
        wm.arbitrator_cost_usd = ov.arbitration_totals.metered_cost_usd;
        let wm_snap = wm.clone();
        drop(wm);

        let adv_sub = ov.target.as_ref().is_some_and(|t| {
            t.billing
                .as_ref()
                .is_some_and(|b| b.kind == advisor::BillingKind::Subscription)
                || agents::is_agent_provider(&ov.settings.provider)
        });
        let arb_sub = ov.arbitrator_target.as_ref().is_some_and(|t| {
            t.billing
                .as_ref()
                .is_some_and(|b| b.kind == advisor::BillingKind::Subscription)
                || agents::is_agent_provider(&ov.settings.arbitrator.provider)
        });

        let new_adv_records: Vec<crate::advisor_runtime::Record> = if d_adv_calls > 0 {
            advisor.history().into_iter().skip(prev_adv_calls).collect()
        } else {
            Vec::new()
        };
        let new_arb_records: Vec<crate::advisor_runtime::ArbitrationRecord> = if d_arb_calls > 0 {
            advisor
                .arbitrations()
                .into_iter()
                .skip(prev_arb_calls)
                .collect()
        } else {
            Vec::new()
        };

        let mut st = lock(&self.state);
        if d_adv_calls > 0 || d_adv_in > 0 || d_adv_out > 0 || d_adv_cost > 0.0 {
            st.budgets.advisor.calls = st.budgets.advisor.calls.saturating_add(d_adv_calls);
            st.budgets.advisor.input_tokens =
                st.budgets.advisor.input_tokens.saturating_add(d_adv_in);
            st.budgets.advisor.output_tokens =
                st.budgets.advisor.output_tokens.saturating_add(d_adv_out);
            st.budgets.advisor.is_subscription_or_agent = adv_sub;
            let mut attributed = 0usize;
            let mut metered_records_cost = 0.0_f64;
            for rec in &new_adv_records {
                if let Some((prov, model_id)) = rec.target.split_once('/') {
                    let is_sub = agents::is_agent_provider(prov)
                        || rec.billing.to_ascii_lowercase().contains("subscription")
                        || rec.billing.to_ascii_lowercase().contains("agent sign-in");
                    if !is_sub {
                        if rec.metered_cost_usd.is_finite() && rec.metered_cost_usd > 0.0 {
                            metered_records_cost += rec.metered_cost_usd;
                        }
                        let tok = rec
                            .input_tokens
                            .saturating_add(rec.output_tokens)
                            .saturating_add(rec.cache_read_tokens);
                        let unknown = u32::from(rec.metered_cost_usd <= 0.0 && tok > 0);
                        st.budgets.record_model_usage(
                            prov,
                            model_id,
                            "Advisor",
                            1,
                            rec.input_tokens.saturating_add(rec.cache_read_tokens),
                            rec.output_tokens,
                            rec.metered_cost_usd,
                            unknown,
                        );
                    }
                    attributed += 1;
                }
            }
            // Record actual metered cost incurred by either a metered primary advisor
            // OR an authorized metered substitute/fallback advisor without ever
            // double-counting or attributing subscription-backed calls as metered.
            if attributed > 0 {
                if metered_records_cost > 0.0 {
                    st.budgets.advisor.metered_cost_usd += metered_records_cost;
                }
            } else if !adv_sub && d_adv_cost.is_finite() && d_adv_cost > 0.0 {
                st.budgets.advisor.metered_cost_usd += d_adv_cost;
            }
            if attributed == 0 && !adv_sub && !ov.settings.provider.is_empty() {
                let unknown =
                    u32::from(d_adv_cost <= 0.0 && d_adv_in.saturating_add(d_adv_out) > 0);
                st.budgets.record_model_usage(
                    &ov.settings.provider,
                    &ov.settings.model,
                    "Advisor",
                    d_adv_calls.max(1),
                    d_adv_in,
                    d_adv_out,
                    d_adv_cost,
                    unknown,
                );
            }
        }
        if d_arb_calls > 0 || d_arb_in > 0 || d_arb_out > 0 || d_arb_cost > 0.0 {
            st.budgets.arbitrator.calls = st.budgets.arbitrator.calls.saturating_add(d_arb_calls);
            st.budgets.arbitrator.input_tokens =
                st.budgets.arbitrator.input_tokens.saturating_add(d_arb_in);
            st.budgets.arbitrator.output_tokens = st
                .budgets
                .arbitrator
                .output_tokens
                .saturating_add(d_arb_out);
            st.budgets.arbitrator.is_subscription_or_agent = arb_sub;
            if !arb_sub && d_arb_cost.is_finite() && d_arb_cost > 0.0 {
                st.budgets.arbitrator.metered_cost_usd += d_arb_cost;
            }
            let mut attributed = 0usize;
            for arb in &new_arb_records {
                if let Some((prov, model_id)) = arb.target.split_once('/') {
                    let is_sub = agents::is_agent_provider(prov)
                        || arb.billing.to_ascii_lowercase().contains("subscription")
                        || arb.billing.to_ascii_lowercase().contains("agent sign-in");
                    if !is_sub {
                        let tok = arb
                            .input_tokens
                            .saturating_add(arb.output_tokens)
                            .saturating_add(arb.cache_read_tokens);
                        let unknown = u32::from(arb.metered_cost_usd <= 0.0 && tok > 0);
                        st.budgets.record_model_usage(
                            prov,
                            model_id,
                            "Arbitrator",
                            1,
                            arb.input_tokens.saturating_add(arb.cache_read_tokens),
                            arb.output_tokens,
                            arb.metered_cost_usd,
                            unknown,
                        );
                    }
                    attributed += 1;
                }
            }
            if attributed == 0 && !arb_sub && !ov.settings.arbitrator.provider.is_empty() {
                let unknown =
                    u32::from(d_arb_cost <= 0.0 && d_arb_in.saturating_add(d_arb_out) > 0);
                st.budgets.record_model_usage(
                    &ov.settings.arbitrator.provider,
                    &ov.settings.arbitrator.model,
                    "Arbitrator",
                    d_arb_calls.max(1),
                    d_arb_in,
                    d_arb_out,
                    d_arb_cost,
                    unknown,
                );
            }
        }
        st.advisor_sync_watermark_session = Some(wm_snap.session_id);
        st.advisor_sync_watermark_consultations = wm_snap.advisor_calls;
        st.advisor_sync_watermark_in_tokens = wm_snap.advisor_in;
        st.advisor_sync_watermark_out_tokens = wm_snap.advisor_out;
        st.advisor_sync_watermark_cost_usd = wm_snap.advisor_cost_usd;
        st.advisor_sync_watermark_arbitrations = wm_snap.arbitrator_calls;
        st.arbitrator_sync_watermark_in_tokens = wm_snap.arbitrator_in;
        st.arbitrator_sync_watermark_out_tokens = wm_snap.arbitrator_out;
        st.arbitrator_sync_watermark_cost_usd = wm_snap.arbitrator_cost_usd;
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    fn is_provider_subscription(&self, provider: &str, api: &str) -> bool {
        agents::is_agent_api(api)
            || agents::is_agent_provider(provider)
            || self
                .catalog
                .auth_overview(provider)
                .active
                .is_some_and(|m| {
                    let ov = self.catalog.auth_overview(provider);
                    advisor::billing(provider, m, &ov.environment).kind
                        == advisor::BillingKind::Subscription
                })
    }

    /// Flushes any unwatermarked assistant messages from `session` into
    /// `PersistedAutoState.budgets` without altering failure/progress counters.
    /// Called before in-place compaction or fresh-session rotation so no metered
    /// expenditure is dropped or double-counted across context transitions.
    pub fn flush_executor_usage(&self, session: &SessionRuntime) {
        if !self.is_active() {
            return;
        }
        let session_id = session.agent().session_id();
        let start_idx = {
            let st = lock(&self.state);
            if st.executor_msg_watermark_session.as_deref() == Some(session_id.as_str()) {
                st.executor_msg_watermark_count
            } else {
                0
            }
        };
        let (deltas, new_count) = session.agent().assistant_model_usage_since(start_idx);
        if deltas.is_empty() {
            let mut st = lock(&self.state);
            if st.executor_msg_watermark_session.as_deref() != Some(session_id.as_str())
                || st.executor_msg_watermark_count != new_count
            {
                st.executor_msg_watermark_session = Some(session_id);
                st.executor_msg_watermark_count = new_count;
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            }
            return;
        }
        let settings = self.settings();
        let mut st = lock(&self.state);
        let active_role = settings.profiles.get(&st.active_profile).map(|p| p.role);
        let role_label = if st.phase.is_audit() || active_role == Some(ProfileRole::Audit) {
            "Audit"
        } else if active_role == Some(ProfileRole::Specialist) {
            "Specialist"
        } else {
            "Executor"
        };
        for d in deltas {
            let is_sub = self.is_provider_subscription(&d.provider, &d.api);
            let counter = if st.phase.is_audit() || active_role == Some(ProfileRole::Audit) {
                &mut st.budgets.audits
            } else if active_role == Some(ProfileRole::Specialist) {
                &mut st.budgets.specialist
            } else {
                &mut st.budgets.executor
            };
            counter.calls = counter.calls.saturating_add(d.calls);
            counter.input_tokens = counter.input_tokens.saturating_add(d.input_tokens);
            counter.output_tokens = counter.output_tokens.saturating_add(d.output_tokens);
            counter.is_subscription_or_agent = is_sub;
            if !is_sub && d.cost_usd.is_finite() && d.cost_usd > 0.0 {
                counter.metered_cost_usd += d.cost_usd;
            }
            if !is_sub {
                st.budgets.record_model_usage(
                    &d.provider,
                    &d.model,
                    role_label,
                    d.calls,
                    d.input_tokens,
                    d.output_tokens,
                    d.cost_usd,
                    d.unknown_cost_calls,
                );
            }
        }
        st.executor_msg_watermark_session = Some(session_id);
        st.executor_msg_watermark_count = new_count;
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    /// Sums EVERY assistant message produced during the latest multi-tool turn
    /// (including cache tokens and intermediate tool-round costs) using a
    /// persisted per-session watermark so costs are never dropped or double-counted.
    /// Returns `(failed, last_assistant_text)`.
    pub fn observe_turn_usage_from_agent(
        &self,
        session: &SessionRuntime,
        made_file_or_test_progress: bool,
    ) -> (bool, String) {
        let session_id = session.agent().session_id();
        let start_idx = {
            let st = lock(&self.state);
            if st.executor_msg_watermark_session.as_deref() == Some(session_id.as_str()) {
                st.executor_msg_watermark_count
            } else {
                0
            }
        };
        let (in_tokens, out_tokens, cost_usd, failed, last_text, new_count, model) =
            session.agent().assistant_usage_since(start_idx);
        let (model_deltas, _) = session.agent().assistant_model_usage_since(start_idx);
        let is_agent_or_sub = self.is_provider_subscription(&model.provider, &model.api);
        if self.is_active() {
            let settings = self.settings();
            {
                let mut st = lock(&self.state);
                st.executor_msg_watermark_session = Some(session_id);
                st.executor_msg_watermark_count = new_count;
                let active_role = settings.profiles.get(&st.active_profile).map(|p| p.role);
                let role_label = if st.phase.is_audit() || active_role == Some(ProfileRole::Audit) {
                    "Audit"
                } else if active_role == Some(ProfileRole::Specialist) {
                    "Specialist"
                } else {
                    "Executor"
                };
                for d in &model_deltas {
                    if !self.is_provider_subscription(&d.provider, &d.api) {
                        st.budgets.record_model_usage(
                            &d.provider,
                            &d.model,
                            role_label,
                            d.calls,
                            d.input_tokens,
                            d.output_tokens,
                            d.cost_usd,
                            d.unknown_cost_calls,
                        );
                    }
                }
            }
            self.observe_turn_outcome(
                failed,
                made_file_or_test_progress,
                in_tokens,
                out_tokens,
                cost_usd,
                is_agent_or_sub,
            );
        }
        (failed, last_text)
    }

    /// Records failure / productivity progress and routes token/cost usage into
    /// the appropriate role budget (`audits`, `specialist`, or `executor`).
    pub fn observe_turn_outcome(
        &self,
        failed: bool,
        made_file_or_test_progress: bool,
        executor_input_tokens: u64,
        executor_output_tokens: u64,
        executor_cost_usd: f64,
        is_agent_or_sub: bool,
    ) {
        if !self.is_active() {
            return;
        }
        let settings = self.settings();
        let mut st = lock(&self.state);
        st.last_effective_mode = Some(self.mode());
        if failed {
            st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        } else if made_file_or_test_progress {
            st.consecutive_failures = 0;
            if st.phase == LifecyclePhase::Implementation {
                st.development_turns_since_last_audit =
                    st.development_turns_since_last_audit.saturating_add(1);
            }
        }
        if made_file_or_test_progress {
            st.unproductive_turns = 0;
        } else {
            st.unproductive_turns = st.unproductive_turns.saturating_add(1);
        }
        let active_role = settings.profiles.get(&st.active_profile).map(|p| p.role);
        let counter = if st.phase.is_audit() || active_role == Some(ProfileRole::Audit) {
            &mut st.budgets.audits
        } else if active_role == Some(ProfileRole::Specialist) {
            &mut st.budgets.specialist
        } else {
            &mut st.budgets.executor
        };
        counter.calls = counter.calls.saturating_add(1);
        counter.input_tokens = counter.input_tokens.saturating_add(executor_input_tokens);
        counter.output_tokens = counter.output_tokens.saturating_add(executor_output_tokens);
        counter.is_subscription_or_agent = is_agent_or_sub;
        if !is_agent_or_sub && executor_cost_usd.is_finite() && executor_cost_usd > 0.0 {
            counter.metered_cost_usd += executor_cost_usd;
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    // -----------------------------------------------------------------------
    // Authoritative Structured Audit & Hardening Tools + Ingestion (Sections 5, 6, 15)

    /// Returns whether Auto Mode currently needs structured audit/hardening tools
    /// registered for native models and external coding-agent MCP relays.
    pub fn wants_auto_tools(&self) -> bool {
        if !self.is_active() {
            return false;
        }
        let st = lock(&self.state);
        st.phase.is_audit() || st.phase == LifecyclePhase::Hardening
    }

    /// Native GoshCoder agent tools for structured audit submission and hardening
    /// finding resolution, registered only when Auto Mode is in Audit or Hardening.
    pub fn tools(&self) -> Vec<crate::agent::Tool> {
        if !self.is_active() {
            return Vec::new();
        }
        let phase = lock(&self.state).phase;
        let mut out = Vec::new();
        if phase.is_audit() {
            let rt = self.clone();
            out.push(crate::agent::Tool::new(
                AUDIT_RESULT_TOOL_NAME,
                "Submit Structured Audit Result",
                "Submit the authoritative structured result of an independent engineering audit (required before an audit can conclude).",
                audit_result_tool_parameters(),
                move |_cancel, _id, args, _update| {
                    let val = serde_json::Value::Object(args.into_iter().collect());
                    match rt.submit_audit_result_from_value(&val, "native-tool") {
                        Ok(rec) => Ok(crate::agent::ToolResult::text(format!(
                            "Recorded authoritative audit result: {}",
                            rec.compact_summary()
                        ))),
                        Err(err) => Err(err),
                    }
                },
            ));
        }
        if phase == LifecyclePhase::Hardening {
            let rt = self.clone();
            out.push(crate::agent::Tool::new(
                HARDENING_RESOLUTION_TOOL_NAME,
                "Resolve Audit Findings",
                "Mark confirmed audit findings resolved after targeted fixes and fresh passing verification checks.",
                hardening_resolution_tool_parameters(),
                move |_cancel, _id, args, _update| {
                    let val = serde_json::Value::Object(args.into_iter().collect());
                    match rt.resolve_audit_findings_from_value(&val) {
                        Ok(summary) => Ok(crate::agent::ToolResult::text(summary)),
                        Err(err) => Err(err),
                    }
                },
            ));
        }
        out
    }

    /// Handler installed on [`crate::agents_relay`] so external coding agents
    /// (Muse Code, Claude Code, Codex, ACP) can call `submit_audit_result` and
    /// `resolve_audit_findings` through the `goshcoder` MCP relay.
    pub fn agent_auto_tool(&self) -> crate::agents_relay::AutoTool {
        let rt = self.clone();
        Arc::new(move |tool_name, request| match tool_name {
            AUDIT_RESULT_TOOL_NAME => match rt.submit_audit_result_from_value(request, "mcp-relay")
            {
                Ok(rec) => crate::agents_relay::Advice {
                    text: format!(
                        "Recorded authoritative audit result: {}",
                        rec.compact_summary()
                    ),
                    failed: false,
                },
                Err(err) => crate::agents_relay::Advice {
                    text: err,
                    failed: true,
                },
            },
            HARDENING_RESOLUTION_TOOL_NAME => match rt.resolve_audit_findings_from_value(request) {
                Ok(summary) => crate::agents_relay::Advice {
                    text: summary,
                    failed: false,
                },
                Err(err) => crate::agents_relay::Advice {
                    text: err,
                    failed: true,
                },
            },
            other => crate::agents_relay::Advice {
                text: format!("Unknown Auto Mode tool {other:?}"),
                failed: true,
            },
        })
    }

    /// Validates and records a structured [`AuditResultSubmission`] payload into
    /// authoritative [`PersistedAutoState`].
    pub fn submit_audit_result_from_value(
        &self,
        args: &serde_json::Value,
        via: &str,
    ) -> Result<AuditResultRecord, String> {
        let (_, git_commit, _) = read_git_snapshot(&self.workspace_root);
        let submission: AuditResultSubmission = match serde_json::from_value(args.clone()) {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("malformed audit result JSON: {err}");
                let mut st = lock(&self.state);
                let stage = if st.phase == LifecyclePhase::IndependentAuditStage2 {
                    2
                } else {
                    1
                };
                let default_id =
                    format!("audit-{}-{}", st.task_id.max(1), st.audits_in_task.max(1));
                let rec = st.active_audit.get_or_insert_with(|| {
                    AuditResultRecord::new_in_progress(default_id, stage, git_commit.clone())
                });
                rec.status = AuditCompletionStatus::ResultMalformed;
                rec.validation_errors = vec![msg.clone()];
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                return Err(msg);
            }
        };

        let mut st = lock(&self.state);
        if !st.phase.is_audit()
            && !matches!(via, "cli-recovery" | "slash-recovery")
            && st.inconsistent_audit_notice.is_none()
        {
            return Err(format!(
                "submit_audit_result is only valid during an independent audit phase or 2.3.1 recovery (current phase: {})",
                st.phase.as_str()
            ));
        }
        let default_stage = if st.phase == LifecyclePhase::IndependentAuditStage2 {
            2
        } else {
            1
        };
        let default_audit_id = st
            .active_audit
            .as_ref()
            .map(|a| a.audit_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("audit-{}-{}", st.task_id.max(1), st.audits_in_task.max(1)));
        match validate_audit_result_submission(
            &submission,
            &default_audit_id,
            default_stage,
            &git_commit,
            via,
            st.active_audit.as_ref(),
        ) {
            Ok(record) => {
                let is_duplicate = st.active_audit.as_ref().is_some_and(|prior| {
                    prior.audit_id == record.audit_id
                        && prior.stage == record.stage
                        && prior.revision_number == record.revision_number
                        && !prior.submitted_via.is_empty()
                        && prior.effective_content_hash() == record.effective_content_hash()
                });
                let event_key = format!(
                    "audit-submit:{}:{}:{}:{}",
                    record.audit_id,
                    record.stage,
                    record.revision_number,
                    record.effective_content_hash()
                );
                if is_duplicate {
                    let _ = st.record_processed_event(&event_key);
                    let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                    drop(st);
                    return Ok(record);
                }
                let _ = st.record_processed_event(&event_key);
                st.sync_audit_findings_from_result(&record);
                st.active_audit = Some(record.clone());
                st.last_audit_result = Some(record.clone());
                st.inconsistent_audit_notice = None;
                st.stage_state = if record.has_valid_advisor_approval() {
                    StageLifecycleState::AdvisorReviewApproved
                } else {
                    StageLifecycleState::ResultValidated
                };
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                drop(st);
                self.invalidate_cache();
                self.record_session_event(
                    "audit_result_submitted",
                    json!({
                        "auditId": record.audit_id,
                        "stage": record.stage,
                        "revision": record.revision_number,
                        "contentHash": record.content_hash,
                        "status": record.status.as_str(),
                        "confirmedFindings": record.confirmed_findings.len(),
                        "blockingFindings": record.open_blocking_count(),
                        "suspectedFindings": record.suspected_findings.len(),
                        "roadmapRecommendations": record.roadmap_recommendations.len(),
                        "requiresHardening": record.requires_hardening,
                        "via": via,
                    }),
                );
                Ok(record)
            }
            Err(errs) => {
                let rec = st.active_audit.get_or_insert_with(|| {
                    AuditResultRecord::new_in_progress(default_audit_id, default_stage, git_commit)
                });
                rec.status = AuditCompletionStatus::ResultMalformed;
                rec.validation_errors = errs.clone();
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                Err(format!(
                    "Audit result validation failed: {}",
                    errs.join("; ")
                ))
            }
        }
    }

    /// Parses and submits a structured audit result from raw JSON text or a path
    /// to a JSON file (used by `/auto audit submit` and `goshcoder auto audit submit`).
    pub fn submit_audit_result_json(
        &self,
        json_or_path: &str,
        via: &str,
    ) -> Result<AuditResultRecord, String> {
        let trimmed = json_or_path.trim();
        let raw = if !trimmed.starts_with('{') && Path::new(trimmed).is_file() {
            std::fs::read_to_string(trimmed)
                .map_err(|e| format!("failed reading audit result file {trimmed:?}: {e}"))?
        } else {
            trimmed.to_owned()
        };
        let val: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("invalid JSON payload: {e}"))?;
        let record = self.submit_audit_result_from_value(&val, via)?;
        // If submitted to recover a 2.3.1 session that jumped straight to implementation,
        // move phase to Hardening (when a hardening profile exists) or pause safely.
        let mut st = lock(&self.state);
        if matches!(via, "cli-recovery" | "slash-recovery") {
            st.inconsistent_audit_notice = None;
            if !st.phase.is_audit() && record.has_blocking_findings() {
                if let Some(hp) = self.settings().resolved_hardening_profile() {
                    st.phase = LifecyclePhase::Hardening;
                    st.active_profile = hp.to_owned();
                    st.paused = false;
                    st.pause_reason = None;
                    st.pre_pause_phase = None;
                } else {
                    st.paused = true;
                    st.pre_pause_phase = Some(LifecyclePhase::Hardening);
                    st.phase = LifecyclePhase::Paused;
                    st.pause_reason = Some(
                        "Blocking audit findings registered, but no hardening profile is configured; configure a hardening profile before resuming."
                            .to_owned(),
                    );
                }
            }
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        Ok(record)
    }

    /// Validates and records verified resolutions of open audit findings during
    /// feature-freeze hardening.
    pub fn resolve_audit_findings_from_value(
        &self,
        args: &serde_json::Value,
    ) -> Result<String, String> {
        let sub: HardeningResolutionSubmission = serde_json::from_value(args.clone())
            .map_err(|e| format!("malformed hardening resolution payload: {e}"))?;
        if sub.resolution_evidence.trim().is_empty() {
            return Err(
                "`resolutionEvidence` must describe the fixes and verification evidence".to_owned(),
            );
        }
        if !sub.resolve_all && sub.resolved_finding_ids.is_empty() {
            return Err(
                "specify `resolvedFindingIds` or set `resolveAll: true` to record finding resolutions"
                    .to_owned(),
            );
        }
        let target_ids: std::collections::BTreeSet<String> = sub
            .resolved_finding_ids
            .iter()
            .map(|id| id.trim().to_ascii_lowercase())
            .filter(|id| !id.is_empty())
            .collect();
        let evidence = if sub.verification_summary.trim().is_empty() {
            sub.resolution_evidence.trim().to_owned()
        } else {
            format!(
                "{} | verification: {}",
                sub.resolution_evidence.trim(),
                sub.verification_summary.trim()
            )
        };

        let mut st = lock(&self.state);
        let mut resolved_now = 0usize;
        for f in &mut st.audit_findings {
            if !f.resolved
                && (sub.resolve_all || target_ids.contains(&f.finding_id.to_ascii_lowercase()))
            {
                f.resolved = true;
                if !evidence.is_empty() {
                    f.evidence = format!("{} [resolved: {}]", f.evidence, evidence);
                }
                resolved_now += 1;
            }
        }
        if let Some(ref mut audit) = st.active_audit {
            for f in &mut audit.confirmed_findings {
                if !f.resolved
                    && (sub.resolve_all || target_ids.contains(&f.finding_id.to_ascii_lowercase()))
                {
                    f.resolved = true;
                    f.resolution_evidence = evidence.clone();
                }
            }
            st.last_audit_result = Some(audit.clone());
        }
        let remaining = st.open_blocking_findings_count();
        if resolved_now > 0 {
            // New corrective resolutions supersede any pre-resolution advisor check;
            // require a fresh independent hardening review of the resolved state.
            st.hardening_advisor_reviewed = false;
            st.hardening_advisor_consultation_id = None;
            st.hardening_advisor_approval = None;
        }
        if resolved_now > 0 || remaining == 0 {
            st.hardening_resolution_submitted = true;
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        drop(st);
        self.invalidate_cache();
        Ok(format!(
            "Resolved {resolved_now} audit finding(s); {remaining} open blocking finding(s) remain."
        ))
    }

    /// Inspects the executor's latest audit turn output, ingests any fenced JSON
    /// fallback block if `submit_audit_result` was not called, preserves the
    /// redacted narrative excerpt, and either returns a validated result, requests
    /// bounded structured clarification, or pauses safely (NEVER declaring clean).
    pub fn ingest_audit_turn_output(
        &self,
        turn_text: &str,
        was_interrupted: bool,
    ) -> AuditIngestionOutcome {
        let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
        let excerpt: String = redactor
            .redact(turn_text.trim())
            .chars()
            .take(4_000)
            .collect();
        let (_, git_commit, _) = read_git_snapshot(&self.workspace_root);

        let (stage, audit_id, already_valid) = {
            let mut st = lock(&self.state);
            let stage = if st.phase == LifecyclePhase::IndependentAuditStage2 {
                2
            } else {
                1
            };
            let default_id = format!("audit-{}-{}", st.task_id.max(1), st.audits_in_task.max(1));
            let rec = st.active_audit.get_or_insert_with(|| {
                AuditResultRecord::new_in_progress(default_id, stage, git_commit.clone())
            });
            // Refresh the narrative excerpt on each substantive audit turn so
            // mandatory advisor re-reviews receive the latest revision rather
            // than stale Turn-1 prose.
            if !excerpt.is_empty() {
                rec.raw_narrative_excerpt = excerpt.clone();
            }
            let valid = rec.stage == stage
                && !rec.submitted_via.is_empty()
                && matches!(
                    rec.status,
                    AuditCompletionStatus::CompletedClean
                        | AuditCompletionStatus::CompletedWithConfirmedFindings
                        | AuditCompletionStatus::CompletedWithSuspectedFindings
                        | AuditCompletionStatus::AwaitingReview
                );
            let out = (stage, rec.audit_id.clone(), valid.then(|| rec.clone()));
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            out
        };

        if let Some(rec) = already_valid {
            return AuditIngestionOutcome::Validated(Box::new(rec));
        }

        if was_interrupted {
            let mut st = lock(&self.state);
            if let Some(ref mut rec) = st.active_audit {
                rec.status = AuditCompletionStatus::Interrupted;
                if rec.raw_narrative_excerpt.is_empty() {
                    rec.raw_narrative_excerpt = excerpt;
                }
            }
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            return AuditIngestionOutcome::PauseUnavailable {
                status: AuditCompletionStatus::Interrupted,
                reason: "Independent audit was interrupted before a validated structured result was submitted; narrative preserved and audit NOT declared clean."
                    .to_owned(),
            };
        }

        // Check whether the model emitted a fenced JSON fallback block.
        let mut validation_errors = Vec::new();
        let mut saw_malformed = false;
        if let Some(fenced) = extract_fenced_audit_result(turn_text) {
            match serde_json::from_str::<serde_json::Value>(fenced) {
                Ok(val) => match self.submit_audit_result_from_value(&val, "fenced-json") {
                    Ok(rec) => {
                        if rec.status == AuditCompletionStatus::Incomplete {
                            return AuditIngestionOutcome::PauseUnavailable {
                                status: AuditCompletionStatus::Incomplete,
                                reason: "Auditor explicitly reported `completionStatus: \"incomplete\"`; pausing with findings/narrative preserved."
                                    .to_owned(),
                            };
                        }
                        return AuditIngestionOutcome::Validated(Box::new(rec));
                    }
                    Err(err) => {
                        saw_malformed = true;
                        validation_errors.push(err);
                    }
                },
                Err(err) => {
                    saw_malformed = true;
                    validation_errors.push(format!(
                        "invalid JSON in `{}` block: {err}",
                        crate::auto_lifecycle::AUDIT_RESULT_FENCE
                    ));
                }
            }
        } else {
            let existing_errs = lock(&self.state)
                .active_audit
                .as_ref()
                .map(|a| a.validation_errors.clone())
                .unwrap_or_default();
            if !existing_errs.is_empty() {
                saw_malformed = true;
                validation_errors = existing_errs;
            }
        }

        // Model produced only prose or an invalid structured payload: NEVER treat as clean!
        // Preserve the narrative and issue bounded clarification up to MAX_AUDIT_CLARIFICATION_ATTEMPTS.
        let (attempt, status) = {
            let mut st = lock(&self.state);
            let rec = st.active_audit.get_or_insert_with(|| {
                AuditResultRecord::new_in_progress(audit_id.clone(), stage, git_commit.clone())
            });
            if !excerpt.is_empty() && rec.raw_narrative_excerpt.is_empty() {
                rec.raw_narrative_excerpt = excerpt;
            }
            rec.clarification_attempts = rec.clarification_attempts.saturating_add(1);
            rec.status = if saw_malformed {
                AuditCompletionStatus::ResultMalformed
            } else {
                AuditCompletionStatus::ResultUnavailable
            };
            if !validation_errors.is_empty() {
                rec.validation_errors = validation_errors.clone();
            }
            let out = (rec.clarification_attempts, rec.status);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            out
        };

        if attempt <= MAX_AUDIT_CLARIFICATION_ATTEMPTS {
            let prompt = build_audit_clarification_prompt(
                &audit_id,
                stage,
                &git_commit,
                attempt,
                MAX_AUDIT_CLARIFICATION_ATTEMPTS,
                &validation_errors,
                &redactor,
            );
            AuditIngestionOutcome::NeedsClarification {
                prompt,
                attempt,
                errors: validation_errors,
            }
        } else {
            let reason = if validation_errors.is_empty() {
                format!(
                    "Independent audit `{audit_id}` did not produce a validated structured audit result after {MAX_AUDIT_CLARIFICATION_ATTEMPTS} clarification attempt(s). Original narrative preserved; refusing to declare audit clean. Submit structured result via `/auto audit submit <file.json>` or resume."
                )
            } else {
                format!(
                    "Independent audit `{audit_id}` failed structured validation after {MAX_AUDIT_CLARIFICATION_ATTEMPTS} attempt(s): {}. Original narrative preserved; refusing to declare audit clean.",
                    validation_errors.join("; ")
                )
            };
            AuditIngestionOutcome::PauseUnavailable { status, reason }
        }
    }

    /// Checks whether a hardening turn emitted a fenced resolution block and
    /// applies it if present.
    pub fn ingest_hardening_turn_output(&self, turn_text: &str) -> Option<Result<String, String>> {
        let fenced = extract_fenced_hardening_resolution(turn_text)?;
        match serde_json::from_str::<serde_json::Value>(fenced) {
            Ok(val) => Some(self.resolve_audit_findings_from_value(&val)),
            Err(err) => Some(Err(format!(
                "invalid JSON in `{}` block: {err}",
                crate::auto_lifecycle::HARDENING_RESOLUTION_FENCE
            ))),
        }
    }

    pub fn active_audit_record(&self) -> Option<AuditResultRecord> {
        lock(&self.state).active_audit.clone()
    }

    pub fn audit_start_advisor_consultations(&self) -> u32 {
        lock(&self.state).audit_start_advisor_consultations
    }

    pub fn mark_audit_awaiting_review(&self) {
        let mut st = lock(&self.state);
        if let Some(ref mut rec) = st.active_audit {
            rec.status = AuditCompletionStatus::AwaitingReview;
            st.stage_state = StageLifecycleState::AdvisorReviewPending;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
    }

    /// Associates a structured, verified [`AdvisorAuditApproval`] with the active
    /// audit record (binding exact `audit_id`, `stage`, `result_revision`, and
    /// `content_hash`). Idempotent on duplicate completion events.
    pub fn mark_audit_advisor_approved(&self, approval: AdvisorAuditApproval) {
        let mut st = lock(&self.state);
        let event_key = format!(
            "advisor-approval:{}:{}:{}:{}",
            approval.audit_id, approval.stage, approval.result_revision, approval.consultation_id
        );
        let _ = st.record_processed_event(&event_key);
        let updated = if let Some(ref mut rec) = st.active_audit
            && rec.audit_id == approval.audit_id
            && rec.stage == approval.stage
            && rec.revision_number == approval.result_revision
        {
            rec.advisor_review_completed = true;
            rec.advisor_review_consultation_id = Some(approval.consultation_id);
            rec.advisor_approval = Some(approval);
            rec.outstanding_review_requirements.clear();
            if rec.status == AuditCompletionStatus::AwaitingReview {
                rec.status = if !rec.confirmed_findings.is_empty() {
                    AuditCompletionStatus::CompletedWithConfirmedFindings
                } else if !rec.suspected_findings.is_empty() {
                    AuditCompletionStatus::CompletedWithSuspectedFindings
                } else {
                    AuditCompletionStatus::CompletedClean
                };
            }
            Some(rec.clone())
        } else {
            None
        };
        if let Some(rec) = updated {
            st.stage_state = StageLifecycleState::AdvisorReviewApproved;
            st.last_audit_result = Some(rec);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.invalidate_cache();
    }

    pub fn mark_audit_advisor_reviewed(&self, consultation_id: Option<u64>) {
        let mut st = lock(&self.state);
        let updated = if let Some(ref mut rec) = st.active_audit {
            rec.advisor_review_completed = true;
            rec.advisor_review_consultation_id = consultation_id;
            if let Some(cid) = consultation_id {
                let hash = rec.effective_content_hash();
                rec.advisor_approval
                    .get_or_insert_with(|| AdvisorAuditApproval {
                        audit_id: rec.audit_id.clone(),
                        stage: rec.stage,
                        result_revision: rec.revision_number,
                        content_hash: hash,
                        advisor_identity: "configured-advisor".to_owned(),
                        consultation_id: cid,
                        review_purpose: if rec.stage == 1 {
                            "audit-stage-1-review".to_owned()
                        } else {
                            "audit-stage-2-review".to_owned()
                        },
                        verdict: "proceed".to_owned(),
                        timestamp_ms: now_millis(),
                        outstanding_objections: Vec::new(),
                    });
            }
            rec.outstanding_review_requirements.clear();
            if rec.status == AuditCompletionStatus::AwaitingReview {
                rec.status = if !rec.confirmed_findings.is_empty() {
                    AuditCompletionStatus::CompletedWithConfirmedFindings
                } else if !rec.suspected_findings.is_empty() {
                    AuditCompletionStatus::CompletedWithSuspectedFindings
                } else {
                    AuditCompletionStatus::CompletedClean
                };
            }
            Some(rec.clone())
        } else {
            None
        };
        if let Some(rec) = updated {
            st.stage_state = StageLifecycleState::AdvisorReviewApproved;
            st.last_audit_result = Some(rec);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.invalidate_cache();
    }

    /// Records that the mandatory audit-phase advisor returned `revise`, so the
    /// auditor must submit an updated structured audit result AND undergo fresh
    /// advisor re-review before exiting the audit phase (Section 9).
    pub fn record_audit_advisor_revision(
        &self,
        consultation_id: u64,
        consultations_now: u32,
        summary: &str,
    ) {
        let mut st = lock(&self.state);
        st.audit_start_advisor_consultations = consultations_now;
        st.stage_state = StageLifecycleState::AdvisorRevisionRequired;
        if let Some(ref mut rec) = st.active_audit {
            rec.advisor_review_completed = false;
            rec.advisor_review_consultation_id = Some(consultation_id);
            rec.advisor_approval = None;
            rec.submitted_via.clear();
            rec.status = AuditCompletionStatus::InProgress;
            let trimmed = summary.trim();
            if !trimmed.is_empty() {
                rec.outstanding_review_requirements =
                    vec![format!("Advisor revision (#{consultation_id}): {trimmed}")];
            }
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.invalidate_cache();
    }

    /// Builds a structured hardening kickoff prompt from the currently active
    /// authoritative [`AuditResultRecord`] (if it contains open findings).
    pub fn build_hardening_kickoff_for_active_audit(&self) -> Option<String> {
        let audit = lock(&self.state).active_audit.clone()?;
        if audit.open_confirmed_count() == 0 {
            return None;
        }
        let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
        Some(build_hardening_kickoff_prompt(&audit, &redactor))
    }

    /// Safely recovers an existing 2.3.1 session that transitioned out of
    /// Independent Audit without a validated audit result (Section 15).
    /// Preserves budgets, transcripts, archived sessions, mission objective,
    /// and advisor state without inventing findings.
    pub fn recover_231_audit_state(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        sync_runtime: &dyn Fn(),
    ) -> Result<String, String> {
        let settings = self.settings();
        let (_, git_commit, _) = read_git_snapshot(&self.workspace_root);
        let audit_profile_name = settings
            .resolved_audit_profile()
            .map(str::to_owned)
            .or_else(|| lock(&self.state).previous_profile.clone())
            .ok_or_else(|| {
                "No audit engineering profile is configured; configure an audit profile or submit findings via `/auto audit submit <file.json>`."
                    .to_owned()
            })?;

        let (audit_id, notice) = {
            let mut st = lock(&self.state);
            let detected = st
                .inconsistent_audit_notice
                .clone()
                .or_else(|| st.detect_inconsistent_231_audit());
            let audit_id = format!(
                "audit-recovered-{}-{}",
                st.task_id.max(1),
                st.audits_in_task.max(1)
            );
            let mut rec = st.active_audit.clone().unwrap_or_else(|| {
                AuditResultRecord::new_in_progress(audit_id.clone(), 2, git_commit)
            });
            rec.stage = 2;
            if !rec.status.is_valid_submitted_outcome() {
                rec.status = AuditCompletionStatus::ResultUnavailable;
            }
            if let Some(ref msg) = detected {
                rec.validation_errors = vec![msg.clone()];
            }
            let from_phase = st.phase;
            let from_profile = st.active_profile.clone();
            st.active_audit = Some(rec);
            st.phase = LifecyclePhase::IndependentAuditStage2;
            st.active_profile = audit_profile_name.clone();
            st.paused = true;
            st.pre_pause_phase = Some(LifecyclePhase::IndependentAuditStage2);
            st.pause_reason = Some(
                "Recovered 2.3.1 unvalidated audit transition: submit the structured audit result via `/auto audit submit <file.json>` or `/auto resume` to resubmit from preserved transcripts (no findings were invented)."
                    .to_owned(),
            );
            st.audit_start_advisor_consultations = advisor.overview().totals.consultations;
            st.inconsistent_audit_notice = None;
            let recovery_entry = DecisionHistoryEntry {
                id: 0,
                timestamp_ms: now_millis(),
                trigger: "audit-recovery".to_owned(),
                category: st
                    .current_category
                    .map_or("independent_audit", |c| c.as_str())
                    .to_owned(),
                complexity: st.current_complexity.unwrap_or(5),
                risk: st.current_risk.map_or("high", |r| r.as_str()).to_owned(),
                selected_profile: audit_profile_name.clone(),
                confidence: 0.0,
                jev_confidence: None,
                jev_recommendation: String::new(),
                confidence_kind: "deterministic-recovery".to_owned(),
                applied_threshold: None,
                decision_authority: DecisionAuthority::DeterministicPolicy,
                jev_recommendation_status: "recovered-231-session".to_owned(),
                policy_outcome: "deterministic-policy".to_owned(),
                from_phase: from_phase.as_str().to_owned(),
                to_phase: LifecyclePhase::IndependentAuditStage2.as_str().to_owned(),
                from_profile,
                to_profile: audit_profile_name.clone(),
                context_strategy: "continue".to_owned(),
                succeeded: true,
                rationale: "Recovered 2.3.1 unvalidated audit transition back to Independent Audit Stage 2 without discarding transcripts, budgets, or mission progress."
                    .to_owned(),
                budget_note: format!(
                    "decisions={}/{}, metered=${:.4}",
                    st.decisions_in_task,
                    settings.decision.max_decisions_per_task,
                    st.budgets.total_metered_cost_usd()
                ),
            };
            st.push_history(recovery_entry);
            save_workspace_state(&self.agent_dir, &self.workspace_root, &st)?;
            (audit_id, detected)
        };

        if let Some(prof) = settings.profiles.get(&audit_profile_name) {
            if let Ok((model, thinking)) = self.resolve_executor_model(&prof.executor) {
                session.agent().set_model(model);
                session.agent().set_thinking_level(thinking);
            }
            let _ = advisor.apply_profile_override(prof);
        }
        self.sync_session_label(session);
        sync_runtime();
        self.invalidate_cache();

        Ok(format!(
            "Recovered Auto Mode state to Independent Audit Stage 2 (profile `{audit_profile_name}`, audit `{audit_id}`, paused). {}\nAll transcripts, budgets, archived sessions, and advisor state were preserved; no findings were invented.\nNext step: run `/auto audit submit <path/to/audit_result.json>` (or `goshcoder auto audit submit <file.json>`) to register the validated findings and enter hardening, or `/auto resume` to have the audit executor resubmit structured findings.",
            notice.unwrap_or_default()
        ))
    }

    /// Records Stage-1 independent audit output and advances to Stage-2 comparison
    /// (Section 13/15 two-stage audit), restoring the pre-audit handover that was
    /// withheld during Stage 1 isolation and preserving any structured Stage 1
    /// evidence.
    pub fn complete_audit_stage1(&self, stage1_assessment: String) -> Result<String, String> {
        let (prompt, _) = self.complete_audit_stage1_with_dispatch(stage1_assessment, None, 0)?;
        Ok(prompt)
    }

    /// Live runtime variant of [`Self::complete_audit_stage1`] that also updates
    /// the active session label and captures the advisor consultation baseline.
    pub fn complete_audit_stage1_with_session(
        &self,
        stage1_assessment: String,
        session: &SessionRuntime,
        advisor_consultations_now: u32,
    ) -> Result<String, String> {
        let (prompt, _) = self.complete_audit_stage1_with_dispatch(
            stage1_assessment,
            Some(session),
            advisor_consultations_now,
        )?;
        Ok(prompt)
    }

    /// Deterministic Stage 1 -> Stage 2 progression returning `(stage2_prompt, dispatch_id)`.
    ///
    /// Preserves structured Stage 1 findings and advisor approval in
    /// `audit_stage1_result`, passes the real `audit_id` (never `"audit-current"`)
    /// into the Stage 2 contract, persists a durable [`PendingStageDispatch`] for
    /// crash recovery, and never double-increments `audits_in_task`.
    pub fn complete_audit_stage1_with_dispatch(
        &self,
        stage1_assessment: String,
        session: Option<&SessionRuntime>,
        advisor_consultations_now: u32,
    ) -> Result<(String, String), String> {
        let _tx_guard = lock(&self.transition_lock);
        let settings = self.settings();
        let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
        let (_, git_commit, _) = read_git_snapshot(&self.workspace_root);
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let (prompt, dispatch_id, st_snap) = {
            let mut st = lock(&self.state);
            if st.phase != LifecyclePhase::IndependentAuditStage1 {
                return Err(format!(
                    "cannot advance audit stage 1 from phase {}",
                    st.phase.as_str()
                ));
            }
            if !st.active_profile.is_empty()
                && let Some(prof) = settings.profiles.get(&st.active_profile)
            {
                validate_profile_phase_compatibility(
                    LifecyclePhase::IndependentAuditStage2,
                    prof,
                    &settings,
                )?;
            }
            let stage1_record = st.active_audit.clone().filter(|a| a.stage == 1);
            let audit_id = stage1_record
                .as_ref()
                .map(|a| a.audit_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| {
                    format!("audit-{}-{}", st.task_id.max(1), st.audits_in_task.max(1))
                });
            let effective_assessment = if !stage1_assessment.trim().is_empty() {
                stage1_assessment
            } else if let Some(ref s1) = stage1_record {
                s1.synthesized_stage1_summary()
            } else {
                "Stage 1 independent assessment completed.".to_owned()
            };
            let prior_unresolved_defects: Vec<String> = st
                .audit_findings
                .iter()
                .filter(|f| !f.resolved)
                .map(|f| {
                    let blk = if f.blocking {
                        "blocking"
                    } else {
                        "non-blocking"
                    };
                    format!("[{}] ({}, {blk}) {}", f.finding_id, f.severity, f.summary)
                })
                .collect();
            st.audit_stage1_report = Some(effective_assessment.clone());
            if let Some(ref s1) = stage1_record
                && s1.is_completed_stage1()
            {
                st.audit_stage1_result = Some(s1.clone());
            }
            st.phase = LifecyclePhase::IndependentAuditStage2;
            st.audit_start_advisor_consultations = advisor_consultations_now;
            st.active_audit = Some(AuditResultRecord::new_in_progress(
                audit_id.clone(),
                2,
                git_commit,
            ));
            let handover = st
                .audit_prior_handover
                .take()
                .or_else(|| st.last_handover.clone())
                .unwrap_or_else(|| {
                    HandoverV1::new(
                        "audit-prev",
                        "authoritative-only",
                        AuthoritativeState {
                            original_user_objective: st.original_objective.clone(),
                            ..AuthoritativeState::default()
                        },
                        None,
                        Vec::new(),
                    )
                });
            let profile_name = st.active_profile.clone();
            let prompt = build_audit_stage2_prompt_with_evidence(
                &audit_id,
                &effective_assessment,
                st.audit_stage1_result.as_ref(),
                &prior_unresolved_defects,
                &handover,
                &redactor,
            );
            let transition_id = format!("tx-stage1-to-2-{}-{seq}", now_millis());
            let dispatch_id = format!("disp-{}-{seq}-stage2", now_millis());
            st.pending_stage_dispatch = Some(PendingStageDispatch {
                dispatch_id: dispatch_id.clone(),
                transition_id,
                target_phase: LifecyclePhase::IndependentAuditStage2,
                target_profile: profile_name.clone(),
                prompt: prompt.clone(),
                reason: format!("Stage 1 `{audit_id}` completed; reconciling in Stage 2"),
                created_at_ms: now_millis(),
                dispatched: false,
                dispatched_at_ms: None,
                dispatch_attempts: 0,
            });
            st.stage_state = StageLifecycleState::TransitionCommitted;
            let stage_entry = DecisionHistoryEntry {
                id: 0,
                timestamp_ms: now_millis(),
                trigger: DecisionTrigger::AuditStage1Complete.as_str().to_owned(),
                category: st
                    .current_category
                    .map_or("independent_audit", |c| c.as_str())
                    .to_owned(),
                complexity: st.current_complexity.unwrap_or(4),
                risk: st.current_risk.map_or("high", |r| r.as_str()).to_owned(),
                selected_profile: profile_name.clone(),
                confidence: 0.0,
                jev_confidence: None,
                jev_recommendation: String::new(),
                confidence_kind: "deterministic-stage-progression".to_owned(),
                applied_threshold: None,
                decision_authority: DecisionAuthority::DeterministicPolicy,
                jev_recommendation_status: "deterministic-stage-progression".to_owned(),
                policy_outcome: "deterministic-policy".to_owned(),
                from_phase: LifecyclePhase::IndependentAuditStage1.as_str().to_owned(),
                to_phase: LifecyclePhase::IndependentAuditStage2.as_str().to_owned(),
                from_profile: profile_name.clone(),
                to_profile: profile_name,
                context_strategy: "continue".to_owned(),
                succeeded: true,
                rationale: format!(
                    "Stage 1 independent audit `{audit_id}` recorded and approved; deterministically advancing to Stage 2 reconciliation (Stage 1 evidence preserved; unique audit cycle count unchanged at {}).",
                    st.audits_in_task
                ),
                budget_note: String::new(),
            };
            st.pending_transition = None;
            st.push_history(stage_entry);
            save_workspace_state(&self.agent_dir, &self.workspace_root, &st)?;
            (prompt, dispatch_id, st.clone())
        };
        self.clear_pending_approval_activity("Independent Audit Stage 2");
        if let Some(sess) = session {
            self.sync_session_label_for_state(sess, &st_snap);
        }
        Ok((prompt, dispatch_id))
    }

    /// Records a confirmed audit finding to drive feature-freeze hardening.
    pub fn record_audit_finding(&self, severity: String, summary: String, evidence: String) {
        let mut st = lock(&self.state);
        st.push_audit_finding(severity, summary, evidence);
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    /// Marks all open audit findings resolved after hardening verification passes.
    pub fn resolve_all_audit_findings(&self) {
        let mut st = lock(&self.state);
        for finding in &mut st.audit_findings {
            finding.resolved = true;
        }
        if let Some(ref mut audit) = st.active_audit {
            for f in &mut audit.confirmed_findings {
                f.resolved = true;
            }
            st.last_audit_result = Some(audit.clone());
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    // -----------------------------------------------------------------------
    // 13-Stage Transactional Profile & Session Switching (Section 17)

    /// Executes a validated [`OrchestrationPlan`] transactionally with
    /// write-ahead journaling, rollback on failure, and non-destructive archival.
    pub fn execute_plan(
        &self,
        plan: &OrchestrationPlan,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> Result<Vec<String>, String> {
        // Exclusive lock prevents simultaneous overlapping transitions (Section 17 & 29).
        let _guard = self.transition_lock.try_lock().map_err(|_| {
            "Another Auto Mode transition is already in progress; refusing simultaneous execution."
                .to_owned()
        })?;

        // Stage 1: Confirm safe transition point (agent idle, active tools settled).
        if session.agent().state().is_streaming {
            return Err("Agent is currently streaming; wait for safe transition point.".to_owned());
        }

        let settings = self.settings();
        let (cancel, _cancel_guard) = self.arm_cancellation();
        let source_session_id = session.agent().session_id();
        let source_session_path = session.path().map(|p| p.to_string_lossy().into_owned());
        let was_recording = session.recording();
        let agent_snapshot = session.agent().state();
        let current_model = agent_snapshot.model;
        let current_thinking = agent_snapshot.thinking_level;
        let source_messages = agent_snapshot.messages;
        let source_compactions = agent_snapshot.compactions;
        let advisor_snapshot = advisor.snapshot_override_config();
        let active_ralph = ralph.and_then(|r| r.current().ok().flatten());

        let (from_phase, from_profile) = {
            let st = lock(&self.state);
            (st.phase, st.active_profile.clone())
        };
        let to_profile_name = plan
            .effective_profile
            .clone()
            .unwrap_or_else(|| from_profile.clone());
        let to_phase = plan.target_phase;
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let tx_id = format!("tx-{}-{seq}-{}", now_millis(), from_phase.as_str());

        // Write-ahead journal Stage 1: Prepared.
        let mut tx = TransitionTransaction {
            tx_id: tx_id.clone(),
            started_at_ms: now_millis(),
            stage: TransitionStage::Prepared,
            from_phase,
            to_phase,
            from_profile: from_profile.clone(),
            to_profile: to_profile_name.clone(),
            context_strategy: plan.context_strategy,
            source_session_id: source_session_id.clone(),
            source_session_path: source_session_path.clone(),
            destination_session_id: None,
            handover: None,
            ralph_loop_name: active_ralph.as_ref().map(|r| r.name.clone()),
            ralph_iteration: active_ralph.as_ref().map(|r| r.iteration),
            failure_reason: None,
        };
        self.persist_tx(&tx)?;

        // Mutation tracking flags for complete transactional rollback.
        let mut rotated_session = false;
        let mut compacted_in_place = false;
        let mut transferred_ralph_loop: Option<String> = None;
        let mut suspended_ralph_loop: Option<String> = None;
        let mut resumed_ralph_loop: Option<String> = None;
        let mut created_ralph_loop: Option<String> = None;

        let run_result = (|| -> Result<Vec<String>, String> {
            self.check_tx_failure_injection(TransitionStage::Prepared)?;
            let mut notices = Vec::new();
            if cancel.is_cancelled() {
                return Err("Transition cancelled before state capture.".to_owned());
            }

            // Stage 2: Capture authoritative engineering state directly from runtime.
            let authoritative = self.capture_authoritative_state(
                session,
                advisor,
                ralph,
                to_phase,
                &to_profile_name,
            );
            tx.stage = TransitionStage::StateCaptured;
            self.persist_tx(&tx)?;
            self.check_tx_failure_injection(TransitionStage::StateCaptured)?;

            // Stage 3: Produce & validate handover when rotating or compacting.
            let mut handover_opt: Option<HandoverV1> = None;
            let mut audit_stage1_prompt: Option<String> = None;
            let mut preserved_prior_for_audit_stage2: Option<HandoverV1> = None;
            if plan.context_strategy != ContextStrategy::Continue {
                if to_phase == LifecyclePhase::IndependentAuditStage1 {
                    let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
                    let diff_excerpt = git_diff_stat(&self.workspace_root);
                    let mut prompt = build_audit_stage1_prompt(
                        &authoritative,
                        &[],
                        "",
                        "",
                        &diff_excerpt,
                        &redactor,
                    );
                    if !settings.audit.two_stage_independent {
                        let st_ro = lock(&self.state);
                        let next_audit_id = format!(
                            "audit-{}-{}",
                            st_ro.task_id.max(1),
                            st_ro.audits_in_task.saturating_add(1)
                        );
                        drop(st_ro);
                        prompt.push('\n');
                        prompt.push_str(&audit_result_contract_instructions(
                            &next_audit_id,
                            1,
                            authoritative.git_commit.trim(),
                        ));
                    }
                    audit_stage1_prompt = Some(prompt);

                    // Section 13: Capture/preserve prior handover narrative out-of-band
                    // for Stage 2 comparison WITHOUT exposing it to Stage 1's session!
                    let existing_prior = lock(&self.state).last_handover.clone();
                    let prior_handover = if existing_prior
                        .as_ref()
                        .is_some_and(|h| h.narrative.is_some())
                    {
                        existing_prior.expect("checked")
                    } else if settings.summarizer.enabled
                        && !source_messages.is_empty()
                        && self.check_summarizer_budgets(&settings).is_ok()
                    {
                        let sum_label = short_model_display(&settings.summarizer.model);
                        self.activity.set_role(
                            RoleId::Summarizer,
                            ActivityState::SummarizingContext,
                            sum_label,
                            "Generating pre-audit handover",
                            Some("Summarizing context for Stage 2 audit".to_owned()),
                            Some(settings.summarizer.timeout_seconds),
                        );
                        let svc = SummarizerService::new(
                            self.catalog.clone(),
                            Arc::clone(&self.responder),
                        );
                        match svc.generate_handover(
                            &settings.summarizer,
                            &format!("ho-preaudit-{tx_id}"),
                            &source_messages,
                            &authoritative,
                            "Pre-audit engineering handover preserved for Stage 2 comparison",
                            &cancel,
                        ) {
                            Ok(out) => {
                                self.record_summarizer_usage(&out);
                                self.activity.clear_role(
                                    RoleId::Summarizer,
                                    ActivityState::Idle,
                                    format!("Last summary: {}ms", out.duration_ms),
                                );
                                out.handover
                            }
                            Err(_) => {
                                self.activity.clear_role(
                                    RoleId::Summarizer,
                                    ActivityState::Idle,
                                    "Fallback authoritative-only",
                                );
                                existing_prior.unwrap_or_else(|| {
                                    HandoverV1::new(
                                        format!("ho-preaudit-{tx_id}"),
                                        "authoritative-only",
                                        authoritative.clone(),
                                        None,
                                        Vec::new(),
                                    )
                                })
                            }
                        }
                    } else {
                        existing_prior.unwrap_or_else(|| {
                            HandoverV1::new(
                                format!("ho-preaudit-{tx_id}"),
                                "authoritative-only",
                                authoritative.clone(),
                                None,
                                Vec::new(),
                            )
                        })
                    };
                    preserved_prior_for_audit_stage2 = Some(prior_handover);

                    handover_opt = Some(HandoverV1::new(
                        format!("ho-{tx_id}"),
                        "audit-stage1-isolated",
                        authoritative.clone(),
                        None,
                        vec!["Stage 1 audit isolation: prior narrative withheld.".to_owned()],
                    ));
                } else if !settings.summarizer.enabled {
                    handover_opt = Some(HandoverV1::new(
                        format!("ho-{tx_id}"),
                        "authoritative-only",
                        authoritative.clone(),
                        None,
                        vec![
                            "Independent summarizer is disabled; handover contains authoritative state only."
                                .to_owned(),
                        ],
                    ));
                } else {
                    // Enforce all 5 summarizer budget gates before invoking summarizer.
                    match self.check_summarizer_budgets(&settings) {
                        Ok(()) => {
                            let sum_label = short_model_display(&settings.summarizer.model);
                            self.activity.set_role(
                                RoleId::Summarizer,
                                ActivityState::SummarizingContext,
                                sum_label,
                                format!("Summarizing for {}", to_phase.title()),
                                Some("Generating structured handover summary".to_owned()),
                                Some(settings.summarizer.timeout_seconds),
                            );
                            let svc = SummarizerService::new(
                                self.catalog.clone(),
                                Arc::clone(&self.responder),
                            );
                            match svc.generate_handover(
                                &settings.summarizer,
                                &format!("ho-{tx_id}"),
                                &source_messages,
                                &authoritative,
                                &plan.rationale,
                                &cancel,
                            ) {
                                Ok(out) => {
                                    self.record_summarizer_usage(&out);
                                    self.activity.clear_role(
                                        RoleId::Summarizer,
                                        ActivityState::Idle,
                                        format!("Last summary: {}ms", out.duration_ms),
                                    );
                                    handover_opt = Some(out.handover);
                                }
                                Err(err) => {
                                    self.activity.clear_role(
                                        RoleId::Summarizer,
                                        ActivityState::Failed,
                                        "Summarization failed",
                                    );
                                    if settings.summarizer.on_failure
                                        == crate::auto_config::SummarizerFailurePolicy::Pause
                                    {
                                        self.pause(Some(format!(
                                            "Context summarization failed ({err}); paused per policy."
                                        )));
                                    }
                                    return Err(format!("Handover summarization failed: {err}"));
                                }
                            }
                        }
                        Err(budget_err) => {
                            // Never invoke the summarizer over budget.
                            if settings.budgets.on_exhausted
                                == crate::auto_config::BudgetExhaustedAction::ApplyAuthorizedFallback
                                && settings.summarizer.on_failure
                                    == crate::auto_config::SummarizerFailurePolicy::AuthoritativeStateOnly
                            {
                                notices.push(format!(
                                    "Summarizer budget exhausted ({budget_err}); continuing with authoritative state only per policy."
                                ));
                                handover_opt = Some(HandoverV1::new(
                                    format!("ho-{tx_id}"),
                                    "authoritative-only",
                                    authoritative.clone(),
                                    None,
                                    vec![format!(
                                        "Summarizer budget exhausted ({budget_err}); handover contains authoritative state only."
                                    )],
                                ));
                            } else {
                                if settings.budgets.on_exhausted
                                    == crate::auto_config::BudgetExhaustedAction::Pause
                                    || settings.summarizer.on_failure
                                        == crate::auto_config::SummarizerFailurePolicy::Pause
                                {
                                    self.pause(Some(format!(
                                        "Summarizer budget exhausted ({budget_err}); paused per policy."
                                    )));
                                }
                                return Err(budget_err);
                            }
                        }
                    }
                }
                tx.handover = handover_opt.clone();
                tx.stage = TransitionStage::HandoverValidated;
                self.persist_tx(&tx)?;
                self.check_tx_failure_injection(TransitionStage::HandoverValidated)?;
            }

            // Stage 4: Resolve & validate destination engineering profile, phase
            // compatibility, executor/advisor/arbitrator assignments, provider
            // availability, auth pins, and reasoning capabilities BEFORE any mutation!
            let target_profile = if to_profile_name.is_empty() {
                None
            } else {
                let prof = settings.profiles.get(&to_profile_name).cloned().ok_or_else(|| {
                    format!(
                        "destination engineering profile {to_profile_name:?} is not defined in Auto Mode configuration; refusing to commit phase {} on the previous team",
                        to_phase.title()
                    )
                })?;
                validate_profile_phase_compatibility(to_phase, &prof, &settings)?;
                Some(prof)
            };
            let dest_ralph_enabled = target_profile.as_ref().is_some_and(|p| p.ralph_enabled);
            let resolved_executor: Option<(llm::Model, String)> =
                if let Some(ref prof) = target_profile {
                    let (model, thinking, val_warnings) = self.validate_profile_for_switch(prof)?;
                    for w in val_warnings {
                        notices.push(w);
                    }
                    Some((model, thinking))
                } else {
                    None
                };
            tx.stage = TransitionStage::DestinationValidated;
            self.persist_tx(&tx)?;
            self.check_tx_failure_injection(TransitionStage::DestinationValidated)?;

            if cancel.is_cancelled() {
                return Err("Transition cancelled prior to session mutation.".to_owned());
            }

            // Section 14: Suspend active Ralph mission cleanly before entering a
            // non-Ralph audit or hardening phase so iterations are never lost or
            // consumed during audit/hardening turns (including loops owned by a
            // previous session).
            let entering_non_ralph_gate = !dest_ralph_enabled
                && (to_phase.is_audit() || to_phase == LifecyclePhase::Hardening);
            if entering_non_ralph_gate && let Some(ralph_rt) = ralph {
                let candidate_loop = active_ralph
                    .clone()
                    .filter(|l| l.status == LoopStatus::Active)
                    .or_else(|| {
                        ralph_rt.store().list(false).ok().and_then(|loops| {
                            loops.into_iter().find(|l| l.status == LoopStatus::Active)
                        })
                    });
                if let Some(active_loop) = candidate_loop {
                    ralph_rt
                        .store()
                        .suspend_for_phase(&active_loop.name)
                        .map_err(|e| {
                            format!("failed suspending Ralph loop {:?}: {e}", active_loop.name)
                        })?;
                    ralph_rt.sync_agent_reporting();
                    suspended_ralph_loop = Some(active_loop.name.clone());
                    notices.push(format!(
                        "Suspended Ralph loop {:?} at iteration {}/{} during {} (progress preserved).",
                        active_loop.name,
                        active_loop.iteration,
                        active_loop.max_iterations,
                        to_phase.title()
                    ));
                } else if lock(&self.state).suspended_ralph_loop.is_none()
                    && let Ok(loops) = ralph_rt.store().list(false)
                    && let Some(paused_loop) =
                        loops.into_iter().find(|l| l.status == LoopStatus::Paused)
                {
                    suspended_ralph_loop = Some(paused_loop.name);
                }
            }

            // If crossing a permission boundary (Audit <-> non-Audit) or switching
            // profiles, close any live coding-agent sessions so the destination
            // phase never reuses an external agent session with stale permissions
            // or prior-profile context ownership.
            if (from_phase.is_audit() != to_phase.is_audit() || from_profile != to_profile_name)
                && let Some(bridge) = agents::bridge()
            {
                bridge.close_live_coding_sessions();
            }

            // Stage 5 & 6: Apply context strategy & switch session/models atomically.
            let mut pending_archive_record: Option<ArchivedSessionRecord> = None;
            if plan.context_strategy != ContextStrategy::Continue {
                self.activity.set_role(
                    RoleId::Lifecycle,
                    ActivityState::RotatingContext,
                    "Auto Mode",
                    format!("{} -> {}", from_phase.title(), to_phase.title()),
                    Some("Rotating context with structured handover".to_owned()),
                    None,
                );
            }
            match plan.context_strategy {
                ContextStrategy::Continue => {
                    if let Some((model, thinking)) = resolved_executor.clone() {
                        session.agent().set_model(model);
                        session.agent().set_thinking_level(thinking);
                    }
                }
                ContextStrategy::Compact => {
                    let is_agent = agents::is_agent_api(&current_model.api);
                    if is_agent {
                        let bridge_res = agents::bridge().map(|b| {
                            b.compact(
                                &current_model.provider,
                                &source_session_id,
                                &plan.rationale,
                                &|| cancel.is_cancelled(),
                            )
                        });
                        match bridge_res {
                            Some(Ok(msg)) => {
                                notices.push(format!("External agent compacted context: {msg}"));
                                if let Some((model, thinking)) = resolved_executor.clone() {
                                    session.agent().set_model(model);
                                    session.agent().set_thinking_level(thinking);
                                }
                            }
                            _ => {
                                notices.push(
                                    "External bridge could not compact in-place; rotating to fresh session with structured handover."
                                        .to_owned(),
                                );
                                let rec = self.archive_and_rotate(
                                    &mut tx,
                                    session,
                                    handover_opt.as_ref(),
                                    audit_stage1_prompt.as_deref(),
                                    resolved_executor.clone(),
                                    to_phase,
                                    &to_profile_name,
                                    ralph,
                                    &mut rotated_session,
                                    &mut transferred_ralph_loop,
                                )?;
                                pending_archive_record = Some(rec);
                            }
                        }
                    } else if let Some(ref ho) = handover_opt {
                        self.flush_executor_usage(session);
                        let summaries = session.agent().state().compactions;
                        match compaction::compact_with_precomputed_summary(
                            session.agent(),
                            ho.render_for_session(),
                            &summaries,
                        ) {
                            Ok(_) => {
                                compacted_in_place = true;
                                {
                                    let sid = session.agent().session_id();
                                    let count = session.agent().message_count();
                                    let mut st = lock(&self.state);
                                    st.executor_msg_watermark_session = Some(sid);
                                    st.executor_msg_watermark_count = count;
                                }
                                notices.push(
                                    "Compacted context using independent summarizer.".to_owned(),
                                );
                            }
                            Err(compaction::CompactionError::InsufficientHistory) => {
                                notices.push(
                                    "Skipped compaction: conversation history too short."
                                        .to_owned(),
                                );
                            }
                            Err(err) => return Err(format!("Compaction failed: {err}")),
                        }
                        if let Some((model, thinking)) = resolved_executor.clone() {
                            session.agent().set_model(model);
                            session.agent().set_thinking_level(thinking);
                        }
                    }
                }
                ContextStrategy::FreshSession => {
                    let rec = self.archive_and_rotate(
                        &mut tx,
                        session,
                        handover_opt.as_ref(),
                        audit_stage1_prompt.as_deref(),
                        resolved_executor.clone(),
                        to_phase,
                        &to_profile_name,
                        ralph,
                        &mut rotated_session,
                        &mut transferred_ralph_loop,
                    )?;
                    pending_archive_record = Some(rec);
                    notices.push(format!(
                        "Archived session {} and opened fresh session with structured handover.",
                        crate::sessionlog::short_id(&source_session_id)
                    ));
                }
            }
            // Always clear `RoleId::Lifecycle` out of `WaitingForUserApproval`
            // or `RotatingContext` on transition completion (including `Continue`).
            self.activity
                .clear_role(RoleId::Lifecycle, ActivityState::Idle, to_phase.title());

            // Apply Advisor & Arbitrator overrides cleanly for destination profile!
            // When transitioning across lifecycle phases or rotating to a fresh
            // session, clear prior-phase satisfied gates so the new phase's advisor
            // and arbitrator (e.g. Audit Opus -> Hardening Astra) bind atomically.
            if let Some(ref prof) = target_profile {
                let phase_or_session_changed = to_phase != from_phase || rotated_session;
                let applied =
                    advisor.apply_profile_override_for_transition(prof, phase_or_session_changed);
                if !applied {
                    notices.push(
                        "Retained active advisor oversight because a mandatory review or objection remains unresolved."
                            .to_owned(),
                    );
                }
            }

            // Automatic Ralph activation / continuation WITHOUT duplicating loops or resetting iteration count!
            let (has_suspended_ralph, mission_authorized) = {
                let st = lock(&self.state);
                (
                    st.suspended_ralph_loop.is_some(),
                    st.ralph_mission_authorized,
                )
            };
            let has_paused_ralph = ralph
                .and_then(|r| r.store().list(false).ok())
                .is_some_and(|loops| loops.iter().any(|l| l.status == LoopStatus::Paused));
            let returning_from_audit_or_hardening = to_phase == LifecyclePhase::Implementation
                && (from_phase.is_audit() || from_phase == LifecyclePhase::Hardening);
            let allow_resume_only_existing_ralph = returning_from_audit_or_hardening
                && (has_suspended_ralph || has_paused_ralph)
                && (dest_ralph_enabled
                    || target_profile
                        .as_ref()
                        .is_some_and(|p| p.role == crate::auto_config::ProfileRole::Sustained));
            let should_ensure_ralph = !to_phase.is_audit()
                && ((dest_ralph_enabled
                    && (plan.activate_ralph
                        || returning_from_audit_or_hardening
                        || (to_phase == LifecyclePhase::Implementation
                            && (has_suspended_ralph || mission_authorized || has_paused_ralph))))
                    || allow_resume_only_existing_ralph);
            if should_ensure_ralph
                && let Some(ralph_rt) = ralph
                && let Some(ref prof) = target_profile
            {
                let (created, resumed) = self.ensure_ralph_loop(
                    ralph_rt,
                    prof,
                    &session.agent().session_id(),
                    &authoritative.original_user_objective,
                    &mut notices,
                )?;
                created_ralph_loop = created;
                resumed_ralph_loop = resumed;
            }

            // Test fault injection immediately prior to Stage 7 commit.
            self.check_tx_failure_injection(TransitionStage::Committed)?;

            // Stage 7: Commit transaction & persist authoritative lifecycle state.
            tx.stage = TransitionStage::Committed;
            let post_rotation_occ = if plan.context_strategy != ContextStrategy::Continue {
                self.compute_active_context_percent(session)
            } else {
                None
            };
            let ralph_iter_post_transition = ralph
                .and_then(|r| r.current().ok().flatten())
                .map(|l| l.iteration)
                .or_else(|| active_ralph.as_ref().map(|r| r.iteration))
                .or_else(|| {
                    ralph
                        .and_then(|r| r.store().list(false).ok())
                        .and_then(|loops| {
                            loops
                                .into_iter()
                                .filter(|l| {
                                    matches!(l.status, LoopStatus::Active | LoopStatus::Paused)
                                })
                                .map(|l| l.iteration)
                                .max()
                        })
                });
            let ralph_confirmed_active = ralph
                .and_then(|r| r.current().ok().flatten())
                .is_some_and(|l| l.status == LoopStatus::Active);
            let st_committed = {
                let mut st = lock(&self.state);
                if self.is_active() {
                    st.last_effective_mode = Some(self.mode());
                }
                if (to_phase.is_audit()
                    || plan.escalate_specialist
                    || to_phase == LifecyclePhase::Hardening)
                    && !from_profile.is_empty()
                    && !from_phase.is_audit()
                    && from_phase != LifecyclePhase::Hardening
                    && st.return_profile.is_none()
                {
                    st.return_profile = Some(from_profile.clone());
                }
                if to_phase == LifecyclePhase::Implementation
                    && (from_phase.is_audit() || from_phase == LifecyclePhase::Hardening)
                {
                    st.return_profile = None;
                    st.hardening_continuation_turns = 0;
                    st.consecutive_no_progress_continuations = 0;
                    if let Some(rec) = st.active_audit.take() {
                        st.last_audit_result = Some(rec);
                    }
                    st.audit_stage1_result = None;
                    st.audit_stage1_report = None;
                    // Reset periodic audit timers, Ralph iteration checkpoints,
                    // development turn counter, and baseline Git commit so hardening
                    // or clean audit completion NEVER triggers an immediate follow-up audit!
                    let checkpoint_iter = ralph_iter_post_transition
                        .unwrap_or_else(|| st.effective_audit_ralph_checkpoint());
                    st.reset_audit_schedule_checkpoints(
                        now_millis(),
                        checkpoint_iter,
                        Some(authoritative.git_commit.clone()),
                        from_phase == LifecyclePhase::Hardening,
                    );
                }
                if to_phase == LifecyclePhase::IndependentAuditStage1
                    && (from_phase != LifecyclePhase::IndependentAuditStage1
                        || plan.context_strategy != ContextStrategy::Continue
                        || st.active_audit.is_none())
                {
                    let lazy_init_same_stage = from_phase == LifecyclePhase::IndependentAuditStage1
                        && plan.context_strategy == ContextStrategy::Continue
                        && st.active_audit.is_none()
                        && st.audits_in_task > 0;
                    let is_restart = !lazy_init_same_stage
                        && (from_phase.is_audit()
                            || (from_phase == LifecyclePhase::Paused
                                && st
                                    .active_audit
                                    .as_ref()
                                    .is_some_and(|a| !a.status.is_valid_submitted_outcome())));
                    if lazy_init_same_stage {
                        // Already inside an active Stage 1 audit cycle; initialize
                        // `active_audit` without counting a second audit or restart.
                    } else if is_restart {
                        if st.audits_in_task == 0 {
                            st.audits_in_task = 1;
                        }
                        st.audit_attempts_in_task = st.audit_attempts_in_task.saturating_add(1);
                        st.audit_restarts_in_task = st.audit_restarts_in_task.saturating_add(1);
                    } else {
                        st.audits_in_task = st.audits_in_task.saturating_add(1);
                        st.audit_attempts_in_task = st
                            .audit_attempts_in_task
                            .max(st.audits_in_task.saturating_sub(1))
                            .saturating_add(1);
                    }
                    st.last_audit_at_ms = now_millis();
                    if let Some(iter_now) = ralph_iter_post_transition {
                        st.last_audit_ralph_iteration = iter_now;
                    }
                    st.last_audit_trigger_reason = Some(if plan.rationale.trim().is_empty() {
                        format!("trigger: {}", plan.trigger.as_str())
                    } else {
                        plan.rationale.clone()
                    });
                    let commit_tag = authoritative.git_commit.trim();
                    if !commit_tag.is_empty() && commit_tag != "unknown" {
                        let rat_low = plan.rationale.to_ascii_lowercase();
                        if rat_low.contains("milestone") {
                            st.triggered_milestone_keys.insert(commit_tag.to_owned());
                        }
                        if rat_low.contains("release readiness") {
                            st.triggered_release_readiness_commits
                                .insert(commit_tag.to_owned());
                        }
                    }
                    if let Some(prior) = preserved_prior_for_audit_stage2 {
                        st.audit_prior_handover = Some(prior);
                    }
                    let audit_id = format!("audit-{}-{}", st.task_id.max(1), st.audits_in_task);
                    st.audit_stage1_result = None;
                    st.audit_stage1_report = None;
                    st.active_audit = Some(AuditResultRecord::new_in_progress(
                        audit_id,
                        1,
                        authoritative.git_commit.clone(),
                    ));
                    st.audit_start_advisor_consultations = advisor.overview().totals.consultations;
                }
                if to_phase == LifecyclePhase::Hardening && from_phase != LifecyclePhase::Hardening
                {
                    st.hardening_cycles_in_task = st.hardening_cycles_in_task.saturating_add(1);
                    st.hardening_continuation_turns = 0;
                    st.consecutive_no_progress_continuations = 0;
                    st.hardening_resolution_submitted = false;
                    st.hardening_advisor_reviewed = false;
                    st.hardening_advisor_consultation_id = None;
                    st.hardening_advisor_approval = None;
                }
                if let Some(ref loop_name) = suspended_ralph_loop {
                    st.suspended_ralph_loop = Some(loop_name.clone());
                } else if resumed_ralph_loop.is_some()
                    || created_ralph_loop.is_some()
                    || (ralph_confirmed_active && to_phase == LifecyclePhase::Implementation)
                {
                    st.suspended_ralph_loop = None;
                }
                if to_phase == LifecyclePhase::Completed {
                    st.ralph_mission_authorized = false;
                    st.suspended_ralph_loop = None;
                }
                if plan.escalate_specialist {
                    st.escalations_in_task = st.escalations_in_task.saturating_add(1);
                    st.last_escalation_turn = st.turn_counter;
                }
                if plan.context_strategy != ContextStrategy::Continue {
                    st.rotations_in_task = st.rotations_in_task.saturating_add(1);
                    st.last_rotation_turn = st.turn_counter;
                    st.last_rotation_at_ms = now_millis();
                    st.last_rotation_occupancy_pct = post_rotation_occ;
                }
                if rotated_session {
                    // Reset ONLY per-session call counters on a brand-new session;
                    // task counters and all 8 budget snapshots remain strictly monotonic!
                    st.decisions_in_session = 0;
                    st.summarizations_in_session = 0;
                }
                if let Some(rec) = pending_archive_record {
                    st.push_archived_session(rec);
                }
                st.previous_profile = (!from_profile.is_empty()).then_some(from_profile.clone());
                st.active_profile = to_profile_name.clone();
                st.active_context_profile = Some(to_profile_name.clone());
                st.phase = to_phase;
                // Automatically supersede any phase-scoped or now-incompatible
                // user override on a mandatory phase transition (e.g., temporary
                // `hardening` override MUST NOT stick after exiting Hardening to
                // Sustained development, nor `audit` after entering Hardening!).
                if to_phase != from_phase {
                    let should_supersede = st
                        .effective_override_state()
                        .and_then(|o| o.scope_phase)
                        .is_some_and(|sp| sp != to_phase)
                        || st
                            .user_override_profile
                            .as_deref()
                            .is_some_and(|p| p != to_profile_name);
                    if should_supersede && st.user_override_profile.is_some() {
                        let prev_req = st.user_override_profile.take();
                        let prev_ph = st.user_override_phase.take();
                        st.override_state = Some(UserProfileOverrideState {
                            requested_profile: prev_req,
                            requested_phase: prev_ph,
                            status: OverrideStatus::Superseded,
                            scope_phase: None,
                            requested_at_ms: now_millis(),
                            applied_at_ms: None,
                            reason: Some(format!(
                                "superseded by committed transition {} -> {}",
                                from_phase.as_str(),
                                to_phase.as_str()
                            )),
                        });
                    }
                }
                st.pending_transition = None;
                st.pending_stage_dispatch = None;
                st.stage_state = StageLifecycleState::TransitionCommitted;
                st.in_flight_tx = None;
                // Never clobber an existing narrative handover with an Audit Stage 1 isolated placeholder.
                if let Some(ho) = handover_opt
                    && to_phase != LifecyclePhase::IndependentAuditStage1
                {
                    st.last_handover = Some(ho);
                }
                let entry = DecisionHistoryEntry {
                    id: 0,
                    timestamp_ms: now_millis(),
                    trigger: plan.trigger.as_str().to_owned(),
                    category: plan.category.as_str().to_owned(),
                    complexity: plan.complexity,
                    risk: plan.risk.as_str().to_owned(),
                    selected_profile: to_profile_name.clone(),
                    confidence: plan.overall_confidence,
                    jev_confidence: plan.effective_jev_confidence(),
                    jev_recommendation: plan.jev_recommendation.clone(),
                    confidence_kind: plan.confidence_kind.clone(),
                    applied_threshold: plan.applied_threshold,
                    decision_authority: plan.decision_authority,
                    jev_recommendation_status: plan.jev_recommendation_status.clone(),
                    policy_outcome: plan.canonical_policy_outcome().to_owned(),
                    from_phase: from_phase.as_str().to_owned(),
                    to_phase: to_phase.as_str().to_owned(),
                    from_profile: from_profile.clone(),
                    to_profile: to_profile_name.clone(),
                    context_strategy: plan.context_strategy.as_str().to_owned(),
                    succeeded: true,
                    rationale: plan.rationale.clone(),
                    budget_note: format!(
                        "decisions={}/{}, metered=${:.4}",
                        st.decisions_in_task,
                        settings.decision.max_decisions_per_task,
                        st.budgets.total_metered_cost_usd()
                    ),
                };
                st.push_history(entry);
                save_workspace_state(&self.agent_dir, &self.workspace_root, &st)?;
                st.clone()
            };

            // Keep live session title, advisor tools, and Auto Mode audit/hardening tools
            // strictly synchronized with the committed phase and profile!
            self.sync_session_label_for_state(session, &st_committed);
            self.invalidate_ralph_cache();
            sync_advisor();

            self.record_session_event(
                "transition",
                json!({
                    "txId": tx_id,
                    "fromPhase": from_phase.as_str(),
                    "toPhase": to_phase.as_str(),
                    "fromProfile": from_profile,
                    "toProfile": to_profile_name,
                    "contextStrategy": plan.context_strategy.as_str(),
                    "confidence": plan.overall_confidence,
                    "jevConfidence": plan.effective_jev_confidence(),
                    "decisionAuthority": plan.decision_authority.as_str(),
                    "policyOutcome": plan.canonical_policy_outcome(),
                    "rationale": plan.rationale
                }),
            );

            let conf_str = match plan.effective_jev_confidence() {
                Some(c) => format!("{:.0}%", c * 100.0),
                None => "deterministic".to_owned(),
            };
            notices.push(format!(
                "Auto Mode: {} -> {} | profile {} | context {} | {} ({conf_str})",
                from_phase.title(),
                to_phase.title(),
                if to_profile_name.is_empty() {
                    "active"
                } else {
                    &to_profile_name
                },
                plan.context_strategy.title(),
                plan.canonical_policy_outcome(),
            ));
            Ok(notices)
        })();

        if let Err(ref err) = run_result {
            self.activity.clear_role(
                RoleId::Lifecycle,
                ActivityState::Failed,
                "Transition rolled back",
            );
            // Complete deterministic rollback across session, context, model, advisor, and Ralph!
            if rotated_session {
                if was_recording {
                    let _ = session.switch_to(&source_session_id);
                } else {
                    session
                        .agent()
                        .set_context(source_messages, source_compactions);
                    session.agent().set_session_id(source_session_id.clone());
                }
            } else if compacted_in_place {
                session
                    .agent()
                    .set_context(source_messages, source_compactions);
            }
            session.agent().set_model(current_model);
            session.agent().set_thinking_level(current_thinking);
            advisor.restore_override_config(advisor_snapshot.0, advisor_snapshot.1);
            if let Some(ralph_rt) = ralph {
                if let Some(loop_name) = suspended_ralph_loop {
                    let _ = ralph_rt
                        .store()
                        .resume_preserving_iteration(&loop_name, &source_session_id);
                    ralph_rt.sync_agent_reporting();
                }
                if let Some(loop_name) = resumed_ralph_loop {
                    let _ = ralph_rt.store().suspend_for_phase(&loop_name);
                    ralph_rt.sync_agent_reporting();
                }
                if let Some(loop_name) = transferred_ralph_loop {
                    let _ = ralph_rt
                        .store()
                        .transfer_ownership(&loop_name, &source_session_id);
                    ralph_rt.sync_agent_reporting();
                }
                if let Some(loop_name) = created_ralph_loop {
                    let _ = ralph_rt.execute(ralph::RalphCommand::Delete { name: loop_name });
                }
            }

            let st_rolled = {
                let mut st = lock(&self.state);
                tx.stage = TransitionStage::RolledBack;
                tx.failure_reason = Some(err.clone());
                st.in_flight_tx = None;
                if !st.paused {
                    st.phase = from_phase;
                }
                st.active_profile = from_profile;
                let entry = DecisionHistoryEntry {
                    id: 0,
                    timestamp_ms: now_millis(),
                    trigger: plan.trigger.as_str().to_owned(),
                    category: plan.category.as_str().to_owned(),
                    complexity: plan.complexity,
                    risk: plan.risk.as_str().to_owned(),
                    selected_profile: plan.effective_profile.clone().unwrap_or_default(),
                    confidence: plan.overall_confidence,
                    jev_confidence: plan.effective_jev_confidence(),
                    jev_recommendation: plan.jev_recommendation.clone(),
                    confidence_kind: plan.confidence_kind.clone(),
                    applied_threshold: plan.applied_threshold,
                    decision_authority: plan.decision_authority,
                    jev_recommendation_status: plan.jev_recommendation_status.clone(),
                    policy_outcome: "rolled-back".to_owned(),
                    from_phase: from_phase.as_str().to_owned(),
                    to_phase: st.phase.as_str().to_owned(),
                    from_profile: st.active_profile.clone(),
                    to_profile: st.active_profile.clone(),
                    context_strategy: plan.context_strategy.as_str().to_owned(),
                    succeeded: false,
                    rationale: format!("Transition rolled back: {err}"),
                    budget_note: String::new(),
                };
                st.push_history(entry);
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                st.clone()
            };
            self.sync_session_label_for_state(session, &st_rolled);
            self.invalidate_ralph_cache();
            sync_advisor();
        }
        run_result
    }

    fn check_summarizer_budgets(&self, settings: &AutoSettings) -> Result<(), String> {
        let st_snap = lock(&self.state).clone();
        if st_snap.summarizations_in_task >= settings.summarizer.max_calls_per_task {
            return Err(format!(
                "summarizer task call budget exhausted ({}/{})",
                st_snap.summarizations_in_task, settings.summarizer.max_calls_per_task
            ));
        }
        if st_snap.summarizations_in_session >= settings.summarizer.max_calls_per_session {
            return Err(format!(
                "summarizer session call budget exhausted ({}/{})",
                st_snap.summarizations_in_session, settings.summarizer.max_calls_per_session
            ));
        }
        if let Some(max_spend) = settings.summarizer.max_spend_usd
            && st_snap.budgets.summarizer.metered_cost_usd >= max_spend
        {
            return Err(format!(
                "summarizer spend budget exhausted (${:.4}/${max_spend:.4})",
                st_snap.budgets.summarizer.metered_cost_usd
            ));
        }
        if let Some(err) = check_budget(
            "summarizer",
            &st_snap.budgets.summarizer,
            &settings.budgets.summarizer,
        ) {
            return Err(err);
        }
        if let Some(err) = check_total_budget(&st_snap.budgets, &settings.budgets.total_task) {
            return Err(err);
        }
        Ok(())
    }

    fn record_summarizer_usage(&self, out: &crate::summarizer::SummarizationOutcome) {
        let sum_cfg = self.settings().summarizer;
        let is_sub = self.is_provider_subscription(&sum_cfg.provider, "");
        let mut st = lock(&self.state);
        st.summarizations_in_task = st.summarizations_in_task.saturating_add(1);
        st.summarizations_in_session = st.summarizations_in_session.saturating_add(1);
        st.budgets.summarizer.calls = st.budgets.summarizer.calls.saturating_add(1);
        st.budgets.summarizer.input_tokens = st
            .budgets
            .summarizer
            .input_tokens
            .saturating_add(out.input_tokens);
        st.budgets.summarizer.output_tokens = st
            .budgets
            .summarizer
            .output_tokens
            .saturating_add(out.output_tokens);
        st.budgets.summarizer.is_subscription_or_agent = is_sub;
        if !is_sub && out.metered_cost_usd.is_finite() && out.metered_cost_usd > 0.0 {
            st.budgets.summarizer.metered_cost_usd += out.metered_cost_usd;
        }
        if !is_sub && sum_cfg.is_configured() {
            let unknown = u32::from(
                out.metered_cost_usd <= 0.0
                    && out.input_tokens.saturating_add(out.output_tokens) > 0,
            );
            st.budgets.record_model_usage(
                &sum_cfg.provider,
                &sum_cfg.model,
                "Summarizer",
                1,
                out.input_tokens,
                out.output_tokens,
                out.metered_cost_usd,
                unknown,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn archive_and_rotate(
        &self,
        tx: &mut TransitionTransaction,
        session: &SessionRuntime,
        handover: Option<&HandoverV1>,
        audit_stage1_prompt: Option<&str>,
        target_model: Option<(llm::Model, String)>,
        to_phase: LifecyclePhase,
        to_profile_name: &str,
        ralph: Option<&RalphRuntime>,
        rotated_session: &mut bool,
        transferred_ralph_loop: &mut Option<String>,
    ) -> Result<ArchivedSessionRecord, String> {
        // Flush any unwatermarked metered expenditure from the outgoing session
        // before rotating so accumulated task spend is never lost or double-counted.
        self.flush_executor_usage(session);
        let source_id = tx.source_session_id.clone();
        let source_path = tx.source_session_path.clone().unwrap_or_default();
        let handover_id = handover.map_or_else(|| tx.tx_id.clone(), |h| h.handover_id.clone());

        tx.stage = TransitionStage::SourceArchived;
        self.persist_tx(tx)?;
        self.check_tx_failure_injection(TransitionStage::SourceArchived)?;

        let seed_text = if let Some(stage1) = audit_stage1_prompt {
            stage1.to_owned()
        } else if let Some(ho) = handover {
            ho.render_for_session()
        } else {
            String::new()
        };
        let seed_msg = (!seed_text.is_empty())
            .then(|| llm::Message::User(llm::UserMessage::text(seed_text, now_millis())));
        let session_label = format!(
            "Auto: {} ({})",
            to_phase.title(),
            if to_profile_name.is_empty() {
                "active"
            } else {
                to_profile_name
            }
        );

        let handle = session
            .rotate_to_fresh_session(seed_msg, target_model, Some(session_label))
            .map_err(|e| format!("failed initializing fresh session: {e}"))?;
        // Record session rotation immediately so any subsequent error (journal write,
        // Ralph transfer, etc.) triggers full rollback back to source_session_id!
        *rotated_session = true;
        let new_session_id = handle
            .as_ref()
            .map(|h| h.id.clone())
            .unwrap_or_else(|| session.agent().session_id());

        tx.destination_session_id = Some(new_session_id.clone());
        tx.stage = TransitionStage::DestinationInitialized;
        self.persist_tx(tx)?;
        self.check_tx_failure_injection(TransitionStage::DestinationInitialized)?;

        // Transfer active Ralph loop ownership cleanly to the new session ID so
        // iterations and budgets continue without duplication!
        if let (Some(ralph_rt), Some(loop_name)) = (ralph, tx.ralph_loop_name.as_deref()) {
            ralph_rt
                .store()
                .transfer_ownership(loop_name, &new_session_id)
                .map_err(|e| format!("failed transferring Ralph loop {loop_name:?}: {e}"))?;
            *transferred_ralph_loop = Some(loop_name.to_owned());
            ralph_rt.sync_agent_reporting();
        }

        // Return archive record so it is pushed strictly at Stage 7 commit (never on rollback).
        let archive_record = ArchivedSessionRecord {
            session_id: source_id,
            session_path: source_path,
            archived_at_ms: now_millis(),
            reason: format!("{} -> {}", tx.from_phase.as_str(), to_phase.as_str()),
            phase_at_archive: tx.from_phase.as_str().to_owned(),
            profile_at_archive: tx.from_profile.clone(),
            handover_id,
            successor_session_id: Some(new_session_id),
        };
        Ok(archive_record)
    }

    fn resolve_executor_model(&self, target: &RoleTarget) -> Result<(llm::Model, String), String> {
        if !target.is_configured() {
            return Err("profile executor provider/model is empty".to_owned());
        }
        let reference = target.reference();
        let resolved = match target.auth {
            Some(mech) => self
                .catalog
                .resolve_model_requiring(&reference, mech)
                .map_err(|e| format!("executor {reference} auth pin failed: {e}"))?,
            None => self
                .catalog
                .resolve_model(&reference)
                .map_err(|e| format!("executor {reference} unavailable: {e}"))?,
        };
        let requested_thinking = if target.thinking.trim().is_empty() {
            llm::THINKING_MEDIUM
        } else {
            target.thinking.trim()
        };
        let thinking = stream::clamp_thinking_level(&resolved.model, requested_thinking);
        if thinking != requested_thinking {
            let supported = stream::supported_thinking_levels(&resolved.model).join(", ");
            self.notices.push(
                NOTICE_KIND,
                format!(
                    "Executor {reference}: requested thinking effort {requested_thinking:?} is not supported; using effective level {thinking:?} (supported: {supported})."
                ),
            );
        }
        Ok((resolved.model, thinking))
    }

    /// Ensures the single authorized Ralph mission loop is active without creating
    /// duplicates or resetting/incrementing iteration counts when resuming from
    /// an audit or hardening phase.
    ///
    /// Returns `(created_loop_name, resumed_loop_name)` for transactional rollback.
    fn ensure_ralph_loop(
        &self,
        ralph_rt: &RalphRuntime,
        profile: &EngineeringProfile,
        current_session_id: &str,
        objective: &str,
        notices: &mut Vec<String>,
    ) -> Result<(Option<String>, Option<String>), String> {
        // Section 10 & 14: NEVER create duplicate Ralph loops for the same task,
        // and NEVER reset or bump existing iteration progress on profile change!
        if let Ok(Some(existing)) = ralph_rt.current()
            && existing.status == LoopStatus::Active
        {
            return Ok((None, None));
        }
        let (task_id, suspended_name) = {
            let st = lock(&self.state);
            (st.task_id.max(1), st.suspended_ralph_loop.clone())
        };
        let fallback_existing_name = if suspended_name.is_none() {
            ralph_rt.store().list(false).ok().and_then(|mut loops| {
                // Prefer most recently started/updated paused loop over lexical order.
                loops.sort_by(|a, b| b.started_at.cmp(&a.started_at).then(a.name.cmp(&b.name)));
                loops
                    .iter()
                    .find(|l| l.status == LoopStatus::Paused)
                    .or_else(|| loops.iter().find(|l| l.status == LoopStatus::Active))
                    .map(|l| l.name.clone())
            })
        } else {
            None
        };
        let loop_name = suspended_name
            .clone()
            .or(fallback_existing_name)
            .unwrap_or_else(|| format!("auto-task-{task_id}"));
        // If a paused/suspended loop (or prior-session active loop) for this mission exists,
        // restore it preserving its exact iteration count (never call RalphCommand::Resume which adds +1!).
        match ralph_rt.store().named(&loop_name) {
            Ok(existing) => {
                if existing.status == LoopStatus::Paused {
                    let resumed = ralph_rt
                        .store()
                        .resume_preserving_iteration(&loop_name, current_session_id)
                        .map_err(|e| {
                            format!("failed resuming suspended Ralph loop {loop_name:?}: {e}")
                        })?;
                    ralph_rt.sync_agent_reporting();
                    notices.push(format!(
                        "Resumed existing Ralph loop {loop_name:?} at iteration {}/{} (progress preserved).",
                        resumed.iteration, resumed.max_iterations
                    ));
                    return Ok((None, Some(loop_name)));
                }
                if existing.status == LoopStatus::Active {
                    let _ = ralph_rt
                        .store()
                        .transfer_ownership(&loop_name, current_session_id);
                    ralph_rt.sync_agent_reporting();
                    notices.push(format!(
                        "Restored active Ralph loop {loop_name:?} at iteration {}/{} (ownership transferred to resumed session).",
                        existing.iteration, existing.max_iterations
                    ));
                    return Ok((None, None));
                }
                return Ok((None, None));
            }
            Err(_) if suspended_name.is_some() => {
                notices.push(format!(
                    "Warning: previously suspended Ralph loop {loop_name:?} is missing or unreadable in `.ralph/`; will not fabricate historical iteration counts."
                ));
            }
            Err(_) => {}
        }
        if !profile.ralph_enabled {
            return Ok((None, None));
        }
        let task_doc = format!(
            "# Auto Mode Engineering Task\n\n\
             ## Original User Objective\n{}\n\n\
             ## Acceptance Criteria\n- Preserve all user constraints and backward compatibility\n- Verify changes with fresh, rerunnable tests\n\n\
             ## Checklist\n- [ ] Complete architecture / plan\n- [ ] Implement changes\n- [ ] Run verification and resolve all defects\n",
            if objective.trim().is_empty() {
                "Complete the requested engineering task."
            } else {
                objective.trim()
            }
        );
        let cmd = ralph::RalphCommand::Start {
            name: loop_name.clone(),
            task_content: task_doc,
            options: ralph::LoopOptions {
                max_iterations: profile.ralph_max_iterations.max(0),
                items_per_iteration: profile.ralph_items_per_iteration.max(0),
                reflect_every: profile.ralph_reflect_every.max(0),
            },
        };
        let started = ralph_rt
            .execute(cmd)
            .map_err(|e| format!("failed activating Ralph loop: {e}"))?;
        let effective_max = match started {
            ralph::CommandResult::Started(state) => state.max_iterations,
            _ => {
                if profile.ralph_max_iterations <= 0 {
                    ralph::DEFAULT_MAX_ITERATIONS
                } else {
                    profile.ralph_max_iterations
                }
            }
        };
        notices.push(format!(
            "Activated Ralph loop {loop_name:?} (max {effective_max} iterations, reflect every {}).",
            profile.ralph_reflect_every.max(0)
        ));
        Ok((Some(loop_name), None))
    }

    fn capture_authoritative_state(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        target_phase: LifecyclePhase,
        target_profile: &str,
    ) -> AuthoritativeState {
        let st = lock(&self.state).clone();
        let adv_snapshot = advisor.authoritative_snapshot();
        let ralph_auth = ralph
            .and_then(|r| {
                r.current().ok().flatten().or_else(|| {
                    st.suspended_ralph_loop
                        .as_deref()
                        .and_then(|name| r.store().named(name).ok())
                        .or_else(|| {
                            r.store().list(false).ok().and_then(|mut loops| {
                                loops.sort_by(|a, b| {
                                    b.started_at.cmp(&a.started_at).then(a.name.cmp(&b.name))
                                });
                                loops.into_iter().find(|l| {
                                    matches!(l.status, LoopStatus::Paused | LoopStatus::Active)
                                })
                            })
                        })
                })
            })
            .map(|l| AuthoritativeRalph {
                name: l.name,
                status: format!("{:?}", l.status).to_lowercase(),
                iteration: l.iteration,
                max_iterations: l.max_iterations,
                claimed_iteration: l.claimed_iteration,
                task_file: l.task_file,
                reflect_every: l.reflect_every,
            });
        let (git_branch, git_commit, dirty_files) = read_git_snapshot(&self.workspace_root);
        let (_, _, recorded_checks, outstanding_verification) = advisor.verification_signals();

        let mut auth_billing_pins = BTreeMap::new();
        let agent_model = session.agent().state().model;
        if !agent_model.provider.is_empty() {
            let ov = self.catalog.auth_overview(&agent_model.provider);
            if let Some(m) = ov.active {
                let b = advisor::billing(&agent_model.provider, m, &ov.environment);
                auth_billing_pins.insert(
                    "executor".to_owned(),
                    format!(
                        "{} ({}, {})",
                        agent_model.provider,
                        m.as_str(),
                        b.kind.short()
                    ),
                );
            }
        }

        let perms = agents::bridge()
            .map(|b| b.permissions().as_str().to_owned())
            .unwrap_or_else(|| "ask".to_owned());

        AuthoritativeState {
            original_user_objective: st.original_objective.clone(),
            explicit_user_constraints: st.explicit_constraints.clone(),
            current_phase: target_phase.as_str().to_owned(),
            current_milestone: format!("task-{}", st.task_id),
            active_profile: target_profile.to_owned(),
            previous_profile: (!st.active_profile.is_empty()).then_some(st.active_profile),
            source_session_id: session.agent().session_id(),
            source_session_path: session.path().map(|p| p.to_string_lossy().into_owned()),
            repository_root: self.workspace_root.to_string_lossy().into_owned(),
            git_branch,
            git_commit,
            dirty_files,
            ralph: ralph_auth,
            advisor: adv_snapshot,
            recorded_checks,
            active_workloads: advisor.active_background_descriptions(),
            outstanding_verification,
            known_unresolved_defects: st
                .audit_findings
                .iter()
                .filter(|f| !f.resolved)
                .map(|f| format!("[{}] {}: {}", f.severity, f.summary, f.evidence))
                .collect(),
            budgets: st.budgets,
            auth_billing_pins,
            permission_boundaries: format!(
                "agent_permissions={perms}, project_trusted={}",
                lock(&self.store).project_trusted()
            ),
            cancellation_state: "settled".to_owned(),
            captured_at_ms: now_millis(),
        }
    }

    /// Computes active context occupancy percentage (`0..=100`), cleanly distinguishing
    /// provider-managed external coding agents (queried via `agents::bridge()`) from
    /// GoshCoder-managed native contexts.
    pub fn compute_active_context_percent(&self, session: &SessionRuntime) -> Option<u8> {
        let agent_state = session.agent().state();
        if agents::is_agent_api(&agent_state.model.api) {
            let bridge = agents::bridge()?;
            let sid = session.agent().session_id();
            let usage =
                bridge.context_usage(&agent_state.model.provider, &agent_state.model.id, &sid)?;
            let used = match usage.occupancy {
                agents::ContextOccupancy::Measured(t) => t,
                agents::ContextOccupancy::Unreported
                | agents::ContextOccupancy::UnknownAfterCompaction => {
                    return None;
                }
            };
            let window = usage
                .window
                .or_else(|| bridge.window(&agent_state.model.provider, &agent_state.model.id))?;
            if window == 0 {
                return None;
            }
            return Some(
                used.saturating_mul(100)
                    .checked_div(window)
                    .unwrap_or(0)
                    .min(100) as u8,
            );
        }
        if agent_state.model.context_window == 0 || agent_state.messages.is_empty() {
            return None;
        }
        let llm_tools = agent_state
            .tools
            .iter()
            .map(crate::agent::Tool::llm_tool)
            .collect::<Vec<_>>();
        let used = stream::estimate_context_tokens_from(
            &agent_state.system_prompt,
            &agent_state.messages,
            &llm_tools,
        )
        .tokens;
        Some(
            used.saturating_mul(100)
                .checked_div(agent_state.model.context_window)
                .unwrap_or(0)
                .min(100) as u8,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_classification_input(
        &self,
        user_message: &str,
        trigger: DecisionTrigger,
        st: &PersistedAutoState,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        cached_changed_files: Option<usize>,
    ) -> ClassificationInput {
        let ralph_cur = ralph.and_then(|r| r.current().ok().flatten());
        let adv_ov = advisor.overview();
        let (has_failed_checks, bg_pending, _, _) = advisor.verification_signals();
        let has_fresh_passing_checks = advisor.has_fresh_passing_checks();
        let project_type = detect_project_type(&self.workspace_root);
        let changed_files_count = cached_changed_files.unwrap_or_else(|| {
            let (_, _, dirty) = read_git_snapshot(&self.workspace_root);
            dirty.len()
        });
        let elapsed_minutes = if st.task_started_at_ms > 0 {
            now_millis().saturating_sub(st.task_started_at_ms).max(0) as u64 / 60_000
        } else {
            0
        };
        let (model, _, _, _) = session.agent().model_and_streaming_meta();
        let active_ctx_pct = self.compute_active_context_percent(session);
        let active_bg_jobs = self.background.active_jobs().len();
        let bg_busy = bg_pending || active_bg_jobs > 0;
        let audit_rec = st.active_audit.as_ref();
        let open_audit_findings_count = st.open_audit_findings_count();
        let blocking_audit_findings_count = st
            .open_blocking_findings_count()
            .max(audit_rec.map_or(0, AuditResultRecord::open_blocking_count));
        let suspected_audit_findings_count =
            audit_rec.map_or(0, AuditResultRecord::open_suspected_count);
        let audit_status = audit_rec.map(|a| a.status.as_str().to_owned());
        let audit_requires_hardening =
            blocking_audit_findings_count > 0 || audit_rec.is_some_and(|a| a.requires_hardening);
        let audit_advisor_review_completed = audit_rec.is_some_and(|a| a.advisor_review_completed);
        let hardening_advisor_reviewed = st.hardening_advisor_reviewed;
        let audit_summary = audit_rec
            .map(AuditResultRecord::compact_summary)
            .unwrap_or_default();

        ClassificationInput {
            trigger: trigger.as_str().to_owned(),
            user_message: user_message.to_owned(),
            has_active_task: (!st.original_objective.is_empty()
                || st.phase.is_audit()
                || st.phase == LifecyclePhase::Hardening
                || st.active_audit.is_some()
                || (st.task_id > 0 && !st.active_profile.is_empty()))
                && !matches!(
                    st.phase,
                    LifecyclePhase::Idle | LifecyclePhase::Completed | LifecyclePhase::Cancelled
                ),
            active_objective: st.original_objective.clone(),
            current_phase: st.phase.as_str().to_owned(),
            active_profile: st.active_profile.clone(),
            project_type,
            project_summary: format!(
                "workspace={}, model={}/{}",
                self.workspace_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                model.provider,
                model.id
            ),
            changed_files_count,
            ralph_active: ralph_cur
                .as_ref()
                .is_some_and(|r| r.status == LoopStatus::Active),
            ralph_iteration: ralph_cur.as_ref().map_or(0, |r| r.iteration),
            consecutive_failures: st.consecutive_failures,
            unproductive_turns: st.unproductive_turns,
            active_context_percent: active_ctx_pct,
            has_unresolved_objections: adv_ov.snapshot.objection.is_some()
                || adv_ov.snapshot.standoff,
            advisor_review_pending: advisor.has_pending_review(),
            advisor_paused: adv_ov.snapshot.paused.is_some(),
            has_failed_checks,
            has_fresh_passing_checks,
            has_pending_background_checks: bg_busy,
            waiting_on_external_process: bg_busy,
            provider_unavailable: false,
            elapsed_minutes,
            audit_status: audit_status.clone(),
            open_audit_findings_count,
            blocking_audit_findings_count,
            suspected_audit_findings_count,
            audit_requires_hardening,
            audit_advisor_review_completed,
            hardening_advisor_reviewed,
            active_background_jobs_count: active_bg_jobs,
            audit_summary,
            current_git_commit: None,
            unchanged_since_last_audit: false,
            has_critical_finding: st
                .audit_findings
                .iter()
                .any(|f| !f.resolved && f.severity.eq_ignore_ascii_case("critical")),
            development_turns_since_last_audit: st.development_turns_since_last_audit,
            explicit_user_constraints: st.explicit_constraints.clone(),
            state_version: format!(
                "t{}:p{}:r{}:f{}:u{}:a{}:b{}:bg{}:ha{}",
                st.task_id,
                st.phase.as_str(),
                ralph_cur.as_ref().map_or(0, |r| r.iteration),
                st.consecutive_failures,
                st.unproductive_turns,
                audit_status.as_deref().unwrap_or("none"),
                blocking_audit_findings_count,
                active_bg_jobs,
                u8::from(hardening_advisor_reviewed),
            ),
        }
    }

    fn handle_decision_error(
        &self,
        settings: &AutoSettings,
        error: &str,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
        sync_advisor: &dyn Fn(),
    ) -> PromptHookResult {
        match settings.decision.on_failure {
            crate::auto_config::DecisionFailurePolicy::Pause => {
                let reason = format!("Decision engine unavailable ({error}); pausing per policy.");
                self.pause(Some(reason.clone()));
                self.sync_session_label(session);
                PromptHookResult::Paused { reason, plan: None }
            }
            crate::auto_config::DecisionFailurePolicy::ConservativeFallback => {
                let st_snap = lock(&self.state).clone();
                // Never use conservative fallback to escape an active audit or hardening phase.
                if st_snap.phase.is_audit() || st_snap.phase == LifecyclePhase::Hardening {
                    return PromptHookResult::Proceed {
                        applied_plan: None,
                        notices: vec![format!(
                            "Auto Mode decision engine failed ({error}); retaining active {} phase and profile.",
                            st_snap.phase.title()
                        )],
                    };
                }
                let candidate = settings
                    .decision
                    .conservative_fallback_profile
                    .clone()
                    .or_else(|| settings.default_profile.clone());
                if let Some(ref fb_name) = candidate
                    && fb_name != &st_snap.active_profile
                {
                    let mut warnings = Vec::new();
                    let mut rejections = Vec::new();
                    if let Some(resolved) =
                        crate::auto_lifecycle::resolve_authorized_profile_with_fallback(
                            fb_name,
                            settings,
                            &self.catalog,
                            &st_snap,
                            &mut warnings,
                            &mut rejections,
                        )
                    {
                        let safe_phase = if matches!(
                            st_snap.phase,
                            LifecyclePhase::Idle | LifecyclePhase::Completed
                        ) {
                            LifecyclePhase::Implementation
                        } else {
                            st_snap.phase
                        };
                        let fb_plan = OrchestrationPlan {
                            trigger: DecisionTrigger::InitialTask,
                            effective_profile: Some(resolved.clone()),
                            recommended_profile: Some(fb_name.clone()),
                            target_phase: safe_phase,
                            context_strategy: ContextStrategy::Continue,
                            overall_confidence: 0.0,
                            jev_confidence: None,
                            decision_authority: DecisionAuthority::DeterministicFallback,
                            jev_recommendation_status: "decision-engine-error".to_owned(),
                            confidence_kind: "deterministic-fallback".to_owned(),
                            applied_threshold: None,
                            rationale: format!(
                                "Decision engine failed ({error}); applied conservative fallback profile {resolved:?}."
                            ),
                            ..OrchestrationPlan::default()
                        };
                        if let Ok(mut notices) =
                            self.execute_plan(&fb_plan, session, advisor, ralph, sync_advisor)
                        {
                            notices.insert(
                                0,
                                format!(
                                    "Auto Mode decision engine failed ({error}); applied conservative fallback profile {resolved:?}."
                                ),
                            );
                            return PromptHookResult::Proceed {
                                applied_plan: Some(fb_plan),
                                notices,
                            };
                        }
                    }
                }
                PromptHookResult::Proceed {
                    applied_plan: None,
                    notices: vec![format!(
                        "Auto Mode decision engine failed ({error}); conservative fallback unavailable, retaining current safe profile."
                    )],
                }
            }
            crate::auto_config::DecisionFailurePolicy::RetainCurrent => PromptHookResult::Proceed {
                applied_plan: None,
                notices: vec![format!(
                    "Auto Mode decision engine failed ({error}); retaining current safe profile."
                )],
            },
        }
    }

    fn persist_tx(&self, tx: &TransitionTransaction) -> Result<(), String> {
        let mut st = lock(&self.state);
        st.in_flight_tx = Some(tx.clone());
        save_workspace_state(&self.agent_dir, &self.workspace_root, &st)
    }

    fn record_history(&self, plan: &OrchestrationPlan, succeeded: bool, outcome: &str) {
        let from_phase = lock(&self.state).phase;
        self.record_history_with_phases(plan, from_phase, plan.target_phase, succeeded, outcome);
    }

    fn record_history_with_phases(
        &self,
        plan: &OrchestrationPlan,
        from_phase: LifecyclePhase,
        to_phase: LifecyclePhase,
        succeeded: bool,
        outcome: &str,
    ) {
        let mut st = lock(&self.state);
        let entry = DecisionHistoryEntry {
            id: 0,
            timestamp_ms: now_millis(),
            trigger: plan.trigger.as_str().to_owned(),
            category: plan.category.as_str().to_owned(),
            complexity: plan.complexity,
            risk: plan.risk.as_str().to_owned(),
            selected_profile: plan.effective_profile.clone().unwrap_or_default(),
            confidence: plan.overall_confidence,
            jev_confidence: plan.effective_jev_confidence(),
            jev_recommendation: plan.jev_recommendation.clone(),
            confidence_kind: plan.confidence_kind.clone(),
            applied_threshold: plan.applied_threshold,
            decision_authority: plan.decision_authority,
            jev_recommendation_status: plan.jev_recommendation_status.clone(),
            policy_outcome: outcome.to_owned(),
            from_phase: from_phase.as_str().to_owned(),
            to_phase: to_phase.as_str().to_owned(),
            from_profile: st.active_profile.clone(),
            to_profile: plan
                .effective_profile
                .clone()
                .unwrap_or_else(|| st.active_profile.clone()),
            context_strategy: plan.context_strategy.as_str().to_owned(),
            succeeded,
            rationale: plan.rationale.clone(),
            budget_note: String::new(),
        };
        st.push_history(entry);
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
    }

    fn record_session_event(&self, kind: &str, payload: serde_json::Value) {
        if self.recorder.recording() {
            let _ = self.recorder.record(
                CUSTOM_TYPE,
                json!({
                    "kind": kind,
                    "at": now_millis(),
                    "data": payload
                }),
            );
        }
    }

    fn arm_cancellation(&self) -> (CancellationToken, CancelGuard<'_>) {
        let token = CancellationToken::default();
        *lock(&self.active_cancel) = Some(token.clone());
        (
            token,
            CancelGuard {
                slot: &self.active_cancel,
            },
        )
    }
}

/// Formats a compact readable model label for live activity displays (e.g.
/// `typesafe/jev-1.14-20261014` -> `Jev 1.14`).
pub fn short_model_display(raw: &str) -> String {
    let tail = raw.rsplit('/').next().unwrap_or(raw).trim();
    if tail.is_empty() {
        return "Unselected".to_owned();
    }
    let lower = tail.to_ascii_lowercase();
    if lower.starts_with("jev-") {
        let ver: Vec<&str> = tail.split('-').take(2).collect();
        if ver.len() == 2 {
            return format!("Jev {}", ver[1]);
        }
        return "Jev".to_owned();
    }
    tail.to_owned()
}

fn format_jev_activity_detail(plan: &OrchestrationPlan) -> String {
    let outcome = match plan.canonical_policy_outcome() {
        "accepted" => "Accepted",
        "deterministic-policy" => "Policy",
        "paused-low-confidence" => "Paused (low conf)",
        "fallback-low-confidence" => "Fallback",
        "paused" => "Paused",
        "rejected" => "Rejected",
        other => other,
    };
    match (plan.effective_jev_confidence(), plan.applied_threshold) {
        (Some(c), Some(t)) => format!("{outcome} · {:.0}% / {:.0}%", c * 100.0, t * 100.0),
        (Some(c), None) => format!("{outcome} · {:.0}%", c * 100.0),
        (None, _) => format!("{outcome} · deterministic"),
    }
}

/// Strictly validates whether an HTTP endpoint URL targets local loopback (`localhost`,
/// `127.0.0.1`, or `[::1]`) using RFC 3986 host parsing — rejecting spoofed hostnames
/// such as `http://localhost.evil.com`.
fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn format_plan_approval_summary(plan: &OrchestrationPlan) -> String {
    let conf_clause = match plan.effective_jev_confidence() {
        Some(c) => format!("confidence {:.0}%", c * 100.0),
        None => format!("authority {}", plan.decision_authority.as_str()),
    };
    format!(
        "Assisted Auto recommendation:\n\
         - Classification: {} (complexity L{}, risk {}, {conf_clause})\n\
         - Profile: {}\n\
         - Phase: {}\n\
         - Ralph: {} | Context: {}\n\
         - Rationale: {}\n\
         Run `/auto approve` (or `/auto resume`) to apply, or `/auto reject` to keep your current setup.",
        plan.category.title(),
        plan.complexity,
        plan.risk.as_str(),
        plan.effective_profile
            .as_deref()
            .unwrap_or("(retain current)"),
        plan.target_phase.title(),
        if plan.activate_ralph {
            "activate"
        } else {
            "off"
        },
        plan.context_strategy.title(),
        plan.rationale
    )
}

fn detect_project_type(root: &Path) -> String {
    if root.join("Cargo.toml").is_file() {
        "rust".to_owned()
    } else if root.join("package.json").is_file() {
        "javascript".to_owned()
    } else if root.join("pyproject.toml").is_file() || root.join("setup.py").is_file() {
        "python".to_owned()
    } else if root.join("go.mod").is_file() {
        "go".to_owned()
    } else if root.join("CMakeLists.txt").is_file() || root.join("Makefile").is_file() {
        "systems".to_owned()
    } else {
        "general".to_owned()
    }
}

fn read_git_snapshot(root: &Path) -> (String, String, Vec<String>) {
    let output = Command::new("git")
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(output) = output else {
        return (String::new(), String::new(), Vec::new());
    };
    if !output.status.success() {
        return (String::new(), String::new(), Vec::new());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut branch = String::new();
    let mut commit = String::new();
    let mut dirty = Vec::new();
    for line in text.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            let trimmed = head.trim();
            branch = if trimmed == "(detached)" {
                "HEAD".to_owned()
            } else {
                trimmed.to_owned()
            };
        } else if let Some(oid) = line.strip_prefix("# branch.oid ") {
            let trimmed = oid.trim();
            if trimmed != "(initial)" && !trimmed.is_empty() {
                commit = trimmed.chars().take(7).collect();
            }
        } else if dirty.len() < 40 {
            let path = if let Some(rest) = line.strip_prefix("? ") {
                Some(rest.trim())
            } else if line.starts_with("1 ") {
                // `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
                line.splitn(9, ' ').nth(8).map(str::trim)
            } else if line.starts_with("2 ") {
                // `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\t<origPath>`
                line.splitn(10, ' ')
                    .nth(9)
                    .map(|p| p.split('\t').next().unwrap_or(p).trim())
            } else if line.starts_with("u ") {
                // `u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>`
                line.splitn(11, ' ').nth(10).map(str::trim)
            } else {
                None
            };
            if let Some(p) = path
                && !p.is_empty()
            {
                dirty.push(p.to_owned());
            }
        }
    }
    (branch, commit, dirty)
}

fn git_diff_stat(root: &Path) -> String {
    Command::new("git")
        .args(["--no-optional-locks", "diff", "--stat"])
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn encode_mode(mode: OperatingMode) -> u8 {
    match mode {
        OperatingMode::Manual => 0,
        OperatingMode::Assisted => 1,
        OperatingMode::Full => 2,
    }
}

fn decode_mode(code: u8) -> OperatingMode {
    match code {
        1 => OperatingMode::Assisted,
        2 => OperatingMode::Full,
        _ => OperatingMode::Manual,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    use std::fs;

    use super::*;
    use crate::{
        advisor_runtime::{AdvisorUse, Setup},
        auto_config::{EngineeringProfile, ProfileRole, RoleTarget, TaskCategory},
        catalog::AuthMechanism,
        decision::{Answer, DecisionResponse, DecisionUsage, MockDecisionBackend},
        session::{SessionOptions, SessionSelection},
    };

    fn temp_dir(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "goshcoder-auto-rt-{label}-{}-{}",
            std::process::id(),
            now_millis()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn build_fixture(
        label: &str,
    ) -> (
        PathBuf,
        Catalog,
        SessionRuntime,
        AdvisorRuntime,
        AutoRuntime,
    ) {
        let root = temp_dir(label);
        let agent_dir = root.join("agent");
        let work = root.join("work");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::create_dir_all(&work).unwrap();

        let catalog = Catalog::with_environment(
            None,
            Arc::new(|key| match key {
                "OPENAI_API_KEY" => Some("sk-test-openai-key-123456".to_owned()),
                "ANTHROPIC_API_KEY" => Some("sk-ant-test-key-123456".to_owned()),
                _ => None,
            }),
        )
        .expect("catalog");
        let openai_model = catalog
            .provider("openai")
            .unwrap()
            .models()
            .into_iter()
            .next()
            .unwrap();
        let responder: AssistantResponder = Arc::new(|model, _, _| {
            Ok(llm::AssistantMessage {
                content: vec![llm::ContentBlock::text(
                    json!({
                        "projectRequirements": ["Build kernel"],
                        "architecturalDecisions": ["Modular scheduler"],
                        "implementationCompleted": ["Initial module"],
                        "filesAndComponents": ["src/lib.rs"],
                        "confirmedDefects": [],
                        "pendingWork": ["Add tests"],
                        "failedApproaches": [],
                        "testResults": ["Not yet run"],
                        "verificationLimitations": [],
                        "evidenceLocations": ["src/lib.rs"],
                        "recommendedNextAction": "Continue implementation in src/lib.rs",
                        "uncertainties": []
                    })
                    .to_string(),
                )],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id.clone(),
                stop_reason: stream::STOP_STOP.to_owned(),
                ..llm::AssistantMessage::default()
            })
        });

        let session = SessionRuntime::open(SessionOptions {
            cwd: work.clone(),
            sessions_dir: Some(agent_dir.join("sessions")),
            selection: SessionSelection::New,
            model: openai_model.clone(),
            responder: Some(Arc::clone(&responder)),
            ..SessionOptions::default()
        })
        .expect("session");
        let adv_store = advisor::Store::load(&agent_dir, Some(&work), true);
        let mut advisor_rt = AdvisorRuntime::new(Setup {
            catalog: catalog.clone(),
            store: adv_store,
            usage: AdvisorUse::Settings,
            cwd: work.clone(),
            workspace: None,
        });
        advisor_rt.attach(&session);

        let auto_rt = AutoRuntime::new(
            agent_dir,
            work,
            true,
            catalog.clone(),
            responder,
            session.notice_sender(),
            session.custom_recorder(),
            None,
        );
        (root, catalog, session, advisor_rt, auto_rt)
    }

    #[test]
    fn manual_mode_is_zero_overhead_and_assisted_stages_pending_transition() {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("assisted");
        assert!(!auto_rt.is_active());
        let res = auto_rt.before_user_prompt("Build a new OS", &session, &advisor_rt, None, &|| {});
        assert!(matches!(
            res,
            PromptHookResult::Proceed {
                applied_plan: None,
                ..
            }
        ));

        let openai_id = catalog.provider("openai").unwrap().models()[0].id.clone();
        let anth_id = catalog.provider("anthropic").unwrap().models()[0]
            .id
            .clone();
        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "arch".to_owned(),
                        role: ProfileRole::Architecture,
                        categories: vec![TaskCategory::NewApplication],
                        min_complexity: 3,
                        max_complexity: 5,
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.set(Scope::Global, "summarizer.enabled", json!(true))?;
                s.set(Scope::Global, "summarizer.provider", json!("openai"))?;
                s.set(Scope::Global, "summarizer.model", json!(openai_id))?;
                Ok(())
            })
            .unwrap();
        auto_rt
            .set_mode(Scope::Global, OperatingMode::Assisted)
            .unwrap();
        auto_rt.set_decision_backend_override(Some(Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(|_| {
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers: BTreeMap::from([
                        (
                            "is_substantive".to_owned(),
                            Answer::Noul {
                                noul: 0.96,
                                confidence: None,
                            },
                        ),
                        (
                            "task_category".to_owned(),
                            Answer::Choice {
                                choice: "new_application".to_owned(),
                                probabilities: BTreeMap::from([(
                                    "new_application".to_owned(),
                                    0.95,
                                )]),
                                confidence: Some(0.95),
                            },
                        ),
                        (
                            "category_fits".to_owned(),
                            Answer::Noul {
                                noul: 0.96,
                                confidence: None,
                            },
                        ),
                        (
                            "complexity".to_owned(),
                            Answer::Score {
                                score: 3.1,
                                probabilities: BTreeMap::from([
                                    ("3".to_owned(), 0.92),
                                    ("4".to_owned(), 0.08),
                                ]),
                                legend: BTreeMap::new(),
                                confidence: Some(0.92),
                            },
                        ),
                        (
                            "risk".to_owned(),
                            Answer::Score {
                                score: 2.0,
                                probabilities: BTreeMap::from([("2".to_owned(), 0.9)]),
                                legend: BTreeMap::new(),
                                confidence: Some(0.9),
                            },
                        ),
                        (
                            "needs_planning".to_owned(),
                            Answer::Noul {
                                noul: 0.92,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_oversight".to_owned(),
                            Answer::Noul {
                                noul: 0.9,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_ralph".to_owned(),
                            Answer::Noul {
                                noul: 0.9,
                                confidence: None,
                            },
                        ),
                        (
                            "context_strategy".to_owned(),
                            Answer::Choice {
                                choice: "fresh_session".to_owned(),
                                probabilities: BTreeMap::from([("fresh_session".to_owned(), 0.92)]),
                                confidence: Some(0.92),
                            },
                        ),
                    ]),
                    usage: DecisionUsage {
                        input_tokens: 300,
                        output_tokens: 30,
                        cached_tokens: 0,
                        reported_cost_usd: Some(0.000013),
                        estimated_cost_usd: None,
                    },
                    duration_ms: 8,
                    attempts: 1,
                    cached: false,
                })
            }),
        ))));

        let old_session_path = session.path().unwrap();
        let res = auto_rt.before_user_prompt("Build a new OS", &session, &advisor_rt, None, &|| {});
        assert!(matches!(res, PromptHookResult::AwaitingApproval { .. }));
        assert!(auto_rt.state_snapshot().pending_transition.is_some());

        // Approve pending transition -> rotates to fresh session while archiving old file intact!
        let notices = auto_rt
            .approve_pending(&session, &advisor_rt, None, &|| {})
            .expect("approved transition");
        assert!(!notices.is_empty());
        assert_eq!(session.agent().state().model.provider, "anthropic");
        assert!(
            old_session_path.exists(),
            "archived source session file must never be deleted"
        );
        assert_ne!(session.path().unwrap(), old_session_path);
        assert_eq!(auto_rt.archived_sessions().len(), 1);
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Planning);
        assert_eq!(auto_rt.state_snapshot().active_profile, "arch");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dry_run_does_not_mutate_session_or_persisted_state() {
        let (root, _catalog, session, advisor_rt, auto_rt) = build_fixture("dryrun");
        auto_rt.set_decision_backend_override(Some(Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(|_| {
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers: BTreeMap::from([
                        (
                            "is_substantive".to_owned(),
                            Answer::Noul {
                                noul: 0.1,
                                confidence: None,
                            },
                        ),
                        (
                            "task_category".to_owned(),
                            Answer::Choice {
                                choice: "general_question".to_owned(),
                                probabilities: BTreeMap::from([(
                                    "general_question".to_owned(),
                                    0.98,
                                )]),
                                confidence: Some(0.98),
                            },
                        ),
                        (
                            "category_fits".to_owned(),
                            Answer::Noul {
                                noul: 0.99,
                                confidence: None,
                            },
                        ),
                        (
                            "complexity".to_owned(),
                            Answer::Score {
                                score: 0.0,
                                probabilities: BTreeMap::from([("0".to_owned(), 1.0)]),
                                legend: BTreeMap::new(),
                                confidence: Some(1.0),
                            },
                        ),
                        (
                            "risk".to_owned(),
                            Answer::Score {
                                score: 0.0,
                                probabilities: BTreeMap::from([("0".to_owned(), 1.0)]),
                                legend: BTreeMap::new(),
                                confidence: Some(1.0),
                            },
                        ),
                        (
                            "needs_planning".to_owned(),
                            Answer::Noul {
                                noul: 0.01,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_oversight".to_owned(),
                            Answer::Noul {
                                noul: 0.01,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_ralph".to_owned(),
                            Answer::Noul {
                                noul: 0.01,
                                confidence: None,
                            },
                        ),
                        (
                            "context_strategy".to_owned(),
                            Answer::Choice {
                                choice: "continue".to_owned(),
                                probabilities: BTreeMap::from([("continue".to_owned(), 1.0)]),
                                confidence: Some(1.0),
                            },
                        ),
                    ]),
                    usage: DecisionUsage::default(),
                    duration_ms: 4,
                    attempts: 1,
                    cached: false,
                })
            }),
        ))));

        let before = auto_rt.state_snapshot();
        let plan = auto_rt
            .evaluate_dry_run("Explain slices in Rust", &session, &advisor_rt, None)
            .expect("dry run");
        let after = auto_rt.state_snapshot();
        assert_eq!(plan.category, TaskCategory::GeneralQuestion);
        assert_eq!(
            before, after,
            "dry run must not mutate persisted Auto Mode state"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn full_auto_two_stage_audit_hardening_return_ralph_preservation_and_rollback() {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("lifecycle");
        let openai_id = catalog.provider("openai").unwrap().models()[0].id.clone();
        let anth_id = catalog.provider("anthropic").unwrap().models()[0]
            .id
            .clone();

        // Attach a real RalphRuntime in the same temp workspace!
        let ralph_rt = crate::ralph_runtime::RalphRuntime::attach(
            &session,
            ralph::Store::new(auto_rt.workspace_root(), session.id().unwrap_or_default()),
            String::new(),
            Arc::new(|_| {}),
            None,
        )
        .expect("attach ralph");

        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "sustained".to_owned(),
                        role: ProfileRole::Sustained,
                        categories: vec![
                            TaskCategory::NewApplication,
                            TaskCategory::RoutineImplementation,
                        ],
                        min_complexity: 2,
                        max_complexity: 5,
                        executor: RoleTarget::new(
                            "openai",
                            &openai_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        ralph_enabled: true,
                        ralph_max_iterations: 120,
                        ralph_reflect_every: 5,
                        context_policy: ContextStrategy::Compact,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "audit".to_owned(),
                        role: ProfileRole::Audit,
                        categories: vec![TaskCategory::IndependentAudit],
                        min_complexity: 3,
                        max_complexity: 5,
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "hardening".to_owned(),
                        role: ProfileRole::Hardening,
                        categories: vec![TaskCategory::FeatureFreezeHardening],
                        min_complexity: 3,
                        max_complexity: 5,
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.set(Scope::Global, "audit.enabled", json!(true))?;
                s.set(Scope::Global, "audit.auditProfile", json!("audit"))?;
                s.set(Scope::Global, "audit.hardeningProfile", json!("hardening"))?;
                s.set(Scope::Global, "audit.returnProfile", json!("sustained"))?;
                s.set(Scope::Global, "audit.everyNRalphIterations", json!(5))?;
                s.set(Scope::Global, "summarizer.enabled", json!(true))?;
                s.set(Scope::Global, "summarizer.provider", json!("openai"))?;
                s.set(Scope::Global, "summarizer.model", json!(openai_id))?;
                s.set(Scope::Global, "decision.minIntervalSeconds", json!(0))?;
                Ok(())
            })
            .unwrap();
        auto_rt
            .set_mode(Scope::Global, OperatingMode::Full)
            .unwrap();

        // 1. Initial substantial task activates Ralph once and enters Implementation/sustained.
        auto_rt.set_decision_backend_override(Some(Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(|_| {
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers: BTreeMap::from([
                        (
                            "is_substantive".to_owned(),
                            Answer::Noul {
                                noul: 0.95,
                                confidence: None,
                            },
                        ),
                        (
                            "task_category".to_owned(),
                            Answer::Choice {
                                choice: "routine_implementation".to_owned(),
                                probabilities: BTreeMap::from([(
                                    "routine_implementation".to_owned(),
                                    0.95,
                                )]),
                                confidence: Some(0.95),
                            },
                        ),
                        (
                            "category_fits".to_owned(),
                            Answer::Noul {
                                noul: 0.95,
                                confidence: None,
                            },
                        ),
                        (
                            "complexity".to_owned(),
                            Answer::Score {
                                score: 3.0,
                                probabilities: BTreeMap::from([("3".to_owned(), 0.95)]),
                                legend: BTreeMap::new(),
                                confidence: Some(0.95),
                            },
                        ),
                        (
                            "risk".to_owned(),
                            Answer::Score {
                                score: 1.0,
                                probabilities: BTreeMap::from([("1".to_owned(), 0.95)]),
                                legend: BTreeMap::new(),
                                confidence: Some(0.95),
                            },
                        ),
                        (
                            "needs_planning".to_owned(),
                            Answer::Noul {
                                noul: 0.1,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_oversight".to_owned(),
                            Answer::Noul {
                                noul: 0.85,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_ralph".to_owned(),
                            Answer::Noul {
                                noul: 0.95,
                                confidence: None,
                            },
                        ),
                        (
                            "context_strategy".to_owned(),
                            Answer::Choice {
                                choice: "continue".to_owned(),
                                probabilities: BTreeMap::from([("continue".to_owned(), 0.95)]),
                                confidence: Some(0.95),
                            },
                        ),
                        (
                            "recommended_profile".to_owned(),
                            Answer::Choice {
                                choice: "sustained".to_owned(),
                                probabilities: BTreeMap::from([("sustained".to_owned(), 0.95)]),
                                confidence: Some(0.95),
                            },
                        ),
                    ]),
                    usage: DecisionUsage {
                        input_tokens: 200,
                        output_tokens: 20,
                        cached_tokens: 0,
                        reported_cost_usd: Some(0.00001),
                        estimated_cost_usd: None,
                    },
                    duration_ms: 3,
                    attempts: 1,
                    cached: false,
                })
            }),
        ))));

        let res = auto_rt.before_user_prompt(
            "Implement persistent KV storage engine with WAL",
            &session,
            &advisor_rt,
            Some(&ralph_rt),
            &|| {},
        );
        assert!(matches!(res, PromptHookResult::Proceed { .. }));
        let active_loop = ralph_rt.current().unwrap().expect("Ralph loop activated");
        assert_eq!(active_loop.status, LoopStatus::Active);
        assert_eq!(
            auto_rt.state_snapshot().phase,
            LifecyclePhase::Implementation
        );

        // 2. Trigger periodic audit -> FreshSession Stage 1, transfers Ralph ownership without duplicating!
        auto_rt.set_decision_backend_override(Some(Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(|_| {
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers: BTreeMap::from([
                        (
                            "situation".to_owned(),
                            Answer::Choice {
                                choice: "milestone_ready".to_owned(),
                                probabilities: BTreeMap::from([(
                                    "milestone_ready".to_owned(),
                                    0.95,
                                )]),
                                confidence: Some(0.95),
                            },
                        ),
                        (
                            "needs_specialist".to_owned(),
                            Answer::Noul {
                                noul: 0.05,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_audit".to_owned(),
                            Answer::Noul {
                                noul: 0.95,
                                confidence: None,
                            },
                        ),
                        (
                            "context_strategy".to_owned(),
                            Answer::Choice {
                                choice: "fresh_session".to_owned(),
                                probabilities: BTreeMap::from([("fresh_session".to_owned(), 0.95)]),
                                confidence: Some(0.95),
                            },
                        ),
                    ]),
                    usage: DecisionUsage::default(),
                    duration_ms: 3,
                    attempts: 1,
                    cached: false,
                })
            }),
        ))));
        let pre_audit_path = session.path().unwrap();
        let plan = auto_rt
            .on_checkpoint(
                DecisionTrigger::AuditTriggered,
                Some(45),
                12,
                true,
                false,
                &session,
                &advisor_rt,
                Some(&ralph_rt),
                &|| {},
            )
            .unwrap()
            .expect("audit plan");
        assert_eq!(plan.target_phase, LifecyclePhase::IndependentAuditStage1);
        assert_eq!(
            auto_rt.state_snapshot().phase,
            LifecyclePhase::IndependentAuditStage1
        );
        assert_eq!(auto_rt.state_snapshot().active_profile, "audit");
        assert_eq!(session.agent().state().model.provider, "anthropic");
        assert!(pre_audit_path.exists(), "source session archived intact");
        assert_ne!(session.path().unwrap(), pre_audit_path);
        // Ralph loop MUST NOT be duplicated and must transfer ownership to the new session!
        let loops = ralph_rt.store().list(false).unwrap();
        assert_eq!(loops.len(), 1, "must never create duplicate Ralph loops");
        assert_eq!(loops[0].owner_session_id, session.agent().session_id());

        // 3. Stage 1 -> Stage 2 comparison -> confirmed finding -> Hardening -> resolved -> Return to sustained!
        let stage2_prompt = auto_rt
            .complete_audit_stage1(
                "Independent audit found missing fsync on WAL rotation".to_owned(),
            )
            .expect("stage 2 transition");
        assert!(stage2_prompt.contains("STAGE 2"));
        assert_eq!(
            auto_rt.state_snapshot().phase,
            LifecyclePhase::IndependentAuditStage2
        );
        // Submit validated structured audit result (2.3.2 mandatory audit contract).
        let audit_id = auto_rt
            .active_audit_record()
            .expect("active audit record")
            .audit_id;
        auto_rt
            .submit_audit_result_from_value(
                &json!({
                    "auditId": audit_id,
                    "stage": 2,
                    "scopeReviewed": ["src/wal.rs"],
                    "completionStatus": "completed-with-confirmed-findings",
                    "confirmedFindings": [{
                        "findingId": "F-01",
                        "severity": "high",
                        "summary": "Missing fsync after WAL segment rename",
                        "affectedComponents": ["src/wal.rs"],
                        "evidence": "src/wal.rs:88 renames WAL segment without directory fsync",
                        "requiredCorrectiveWork": "fsync parent directory after atomic rename",
                        "verificationRequirements": ["wal crash-recovery regression test"],
                        "blocking": true
                    }],
                    "verificationRequirements": ["cargo test wal"]
                }),
                "tool",
            )
            .expect("validated audit result submission");

        auto_rt.set_decision_backend_override(Some(Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(|_| {
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers: BTreeMap::from([
                        (
                            "situation".to_owned(),
                            Answer::Choice {
                                choice: "audit_findings_confirmed".to_owned(),
                                probabilities: BTreeMap::from([(
                                    "audit_findings_confirmed".to_owned(),
                                    0.96,
                                )]),
                                confidence: Some(0.96),
                            },
                        ),
                        (
                            "needs_specialist".to_owned(),
                            Answer::Noul {
                                noul: 0.05,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_audit".to_owned(),
                            Answer::Noul {
                                noul: 0.05,
                                confidence: None,
                            },
                        ),
                        (
                            "context_strategy".to_owned(),
                            Answer::Choice {
                                choice: "fresh_session".to_owned(),
                                probabilities: BTreeMap::from([("fresh_session".to_owned(), 0.92)]),
                                confidence: Some(0.92),
                            },
                        ),
                    ]),
                    usage: DecisionUsage::default(),
                    duration_ms: 3,
                    attempts: 1,
                    cached: false,
                })
            }),
        ))));
        auto_rt
            .on_checkpoint(
                DecisionTrigger::AuditComplete,
                Some(30),
                0,
                false,
                false,
                &session,
                &advisor_rt,
                Some(&ralph_rt),
                &|| {},
            )
            .unwrap();
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Hardening);
        assert_eq!(auto_rt.state_snapshot().active_profile, "hardening");

        // Resolve findings via structured resolution and finish hardening -> automatically restores sustained profile!
        auto_rt
            .resolve_audit_findings_from_value(&json!({
                "resolvedFindingIds": ["F-01"],
                "resolutionEvidence": "Added directory fsync after WAL segment rename and verified crash recovery test"
            }))
            .expect("structured finding resolution");
        auto_rt.set_decision_backend_override(Some(Arc::new(MockDecisionBackend::new(
            "mock/jev",
            Arc::new(|_| {
                Ok(DecisionResponse {
                    id: None,
                    model: "jev-mock".to_owned(),
                    provider: Some("mock".to_owned()),
                    answers: BTreeMap::from([
                        (
                            "situation".to_owned(),
                            Answer::Choice {
                                choice: "hardening_verified".to_owned(),
                                probabilities: BTreeMap::from([(
                                    "hardening_verified".to_owned(),
                                    0.97,
                                )]),
                                confidence: Some(0.97),
                            },
                        ),
                        (
                            "needs_specialist".to_owned(),
                            Answer::Noul {
                                noul: 0.02,
                                confidence: None,
                            },
                        ),
                        (
                            "needs_audit".to_owned(),
                            Answer::Noul {
                                noul: 0.02,
                                confidence: None,
                            },
                        ),
                        (
                            "context_strategy".to_owned(),
                            Answer::Choice {
                                choice: "compact".to_owned(),
                                probabilities: BTreeMap::from([("compact".to_owned(), 0.9)]),
                                confidence: Some(0.9),
                            },
                        ),
                    ]),
                    usage: DecisionUsage::default(),
                    duration_ms: 3,
                    attempts: 1,
                    cached: false,
                })
            }),
        ))));
        // Negative control: HardeningComplete without fresh passing checks MUST be rejected!
        let rejected_plan = auto_rt
            .on_checkpoint(
                DecisionTrigger::HardeningComplete,
                Some(35),
                2,
                false,
                false,
                &session,
                &advisor_rt,
                Some(&ralph_rt),
                &|| {},
            )
            .unwrap()
            .expect("checkpoint plan");
        assert!(
            !rejected_plan.rejections.is_empty(),
            "hardening return without fresh verification checks must be rejected"
        );
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Hardening);

        // Observe a fresh passing verifying check through Advisor Policy Tracker, then conclude hardening!
        let check_args = BTreeMap::from([("command".to_owned(), json!("cargo test"))]);
        advisor_rt.observe_tool_for_test("bash", &check_args, false, "test result: ok. 42 passed");
        assert!(advisor_rt.has_fresh_passing_checks());

        auto_rt
            .on_checkpoint(
                DecisionTrigger::HardeningComplete,
                Some(35),
                2,
                false,
                false,
                &session,
                &advisor_rt,
                Some(&ralph_rt),
                &|| {},
            )
            .unwrap();
        assert_eq!(
            auto_rt.state_snapshot().phase,
            LifecyclePhase::Implementation
        );
        assert_eq!(auto_rt.state_snapshot().active_profile, "sustained");
        assert_eq!(session.agent().state().model.provider, "openai");

        // 4. Failed destination model rolls back atomically to previous model/profile/phase!
        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "broken".to_owned(),
                        role: ProfileRole::Specialist,
                        executor: RoleTarget::new("openai", "does-not-exist-model-xyz", "", None),
                        ..EngineeringProfile::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let bad_plan = OrchestrationPlan {
            trigger: DecisionTrigger::RepeatedFailure,
            effective_profile: Some("broken".to_owned()),
            target_phase: LifecyclePhase::Hardening,
            context_strategy: ContextStrategy::Continue,
            ..OrchestrationPlan::default()
        };
        let err = auto_rt
            .execute_plan(&bad_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
            .unwrap_err();
        assert!(err.contains("unknown model") || err.contains("not found") || !err.is_empty());
        assert_eq!(
            auto_rt.state_snapshot().phase,
            LifecyclePhase::Implementation
        );
        assert_eq!(auto_rt.state_snapshot().active_profile, "sustained");
        assert_eq!(session.agent().state().model.provider, "openai");
        assert!(auto_rt.state_snapshot().in_flight_tx.is_none());

        // 5. Shadow evaluation refuses external endpoint unless allowShadowExternal == true.
        auto_rt.set_decision_backend_override(None);
        auto_rt
            .edit_store(|s| {
                s.set(
                    Scope::Global,
                    "decision.endpoint",
                    json!("https://api.typesafe.ai"),
                )?;
                s.set(Scope::Global, "decision.allowShadowExternal", json!(false))?;
                Ok(())
            })
            .unwrap();
        let shadow_err = auto_rt
            .evaluate_shadow(&[], &session, &advisor_rt, Some(&ralph_rt), 5)
            .unwrap_err();
        assert!(shadow_err.contains("allowShadowExternal"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn simultaneous_transitions_are_serialized_by_exclusive_lock() {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("concurrent");
        let openai_id = catalog.provider("openai").unwrap().models()[0].id.clone();
        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "p1".to_owned(),
                        executor: RoleTarget::new("openai", &openai_id, "", None),
                        ..EngineeringProfile::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        // Hold the transition lock directly to simulate an in-flight transition.
        let held = auto_rt.transition_lock.try_lock().expect("acquire lock");
        let plan = OrchestrationPlan {
            effective_profile: Some("p1".to_owned()),
            target_phase: LifecyclePhase::Implementation,
            context_strategy: ContextStrategy::Continue,
            ..OrchestrationPlan::default()
        };
        let err = auto_rt
            .execute_plan(&plan, &session, &advisor_rt, None, &|| {})
            .unwrap_err();
        assert!(err.contains("already in progress"));
        drop(held);
        // Once released, transition succeeds cleanly.
        assert!(
            auto_rt
                .execute_plan(&plan, &session, &advisor_rt, None, &|| {})
                .is_ok()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn accelerated_105_iteration_orchestration_simulation_stays_bounded_and_consistent() {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("sim105");
        let openai_id = catalog.provider("openai").unwrap().models()[0].id.clone();
        let anth_id = catalog.provider("anthropic").unwrap().models()[0]
            .id
            .clone();
        let ralph_rt = crate::ralph_runtime::RalphRuntime::attach(
            &session,
            ralph::Store::new(auto_rt.workspace_root(), session.id().unwrap_or_default()),
            String::new(),
            Arc::new(|_| {}),
            None,
        )
        .expect("attach ralph");

        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "sustained".to_owned(),
                        role: ProfileRole::Sustained,
                        executor: RoleTarget::new(
                            "openai",
                            &openai_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        ralph_enabled: true,
                        ralph_max_iterations: 150,
                        context_policy: ContextStrategy::Compact,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "specialist".to_owned(),
                        role: ProfileRole::Specialist,
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "audit".to_owned(),
                        role: ProfileRole::Audit,
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "hardening".to_owned(),
                        role: ProfileRole::Hardening,
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.set(Scope::Global, "audit.enabled", json!(true))?;
                s.set(Scope::Global, "audit.auditProfile", json!("audit"))?;
                s.set(Scope::Global, "audit.hardeningProfile", json!("hardening"))?;
                s.set(Scope::Global, "audit.returnProfile", json!("sustained"))?;
                s.set(Scope::Global, "audit.maxAuditsPerTask", json!(10))?;
                s.set(Scope::Global, "audit.maxHardeningCycles", json!(10))?;
                s.set(Scope::Global, "rotation.maxRotationsPerTask", json!(64))?;
                s.set(Scope::Global, "rotation.cooldownTurns", json!(1))?;
                s.set(Scope::Global, "rotation.cooldownSeconds", json!(0))?;
                s.set(Scope::Global, "decision.maxDecisionsPerTask", json!(500))?;
                s.set(Scope::Global, "decision.maxDecisionsPerSession", json!(500))?;
                s.set(Scope::Global, "decision.minIntervalSeconds", json!(0))?;
                s.set(Scope::Global, "summarizer.enabled", json!(true))?;
                s.set(Scope::Global, "summarizer.provider", json!("openai"))?;
                s.set(Scope::Global, "summarizer.model", json!(openai_id))?;
                s.set(Scope::Global, "summarizer.maxCallsPerTask", json!(200))?;
                Ok(())
            })
            .unwrap();
        auto_rt
            .set_mode(Scope::Global, OperatingMode::Full)
            .unwrap();

        // Start Ralph loop via initial plan.
        let init_plan = OrchestrationPlan {
            trigger: DecisionTrigger::InitialTask,
            effective_profile: Some("sustained".to_owned()),
            target_phase: LifecyclePhase::Implementation,
            activate_ralph: true,
            context_strategy: ContextStrategy::Continue,
            overall_confidence: 0.95,
            ..OrchestrationPlan::default()
        };
        auto_rt
            .execute_plan(&init_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
            .expect("initial plan");

        let mut audit_cycles = 0u32;
        let mut hardening_cycles = 0u32;
        let mut compactions = 0u32;
        let mut fresh_rotations = 0u32;

        // Drive 105 iterations with periodic compactions, audits, hardening, specialist escalations, and returns!
        for iter in 1..=105u64 {
            auto_rt.observe_turn_outcome(false, true, 400, 120, 0.0005, false);

            // Every 25 iterations: full Audit -> Hardening -> Return to Sustained cycle!
            if iter % 25 == 0 {
                let audit_plan = OrchestrationPlan {
                    trigger: DecisionTrigger::AuditTriggered,
                    effective_profile: Some("audit".to_owned()),
                    target_phase: LifecyclePhase::IndependentAuditStage1,
                    context_strategy: ContextStrategy::FreshSession,
                    trigger_audit: true,
                    overall_confidence: 0.95,
                    ..OrchestrationPlan::default()
                };
                auto_rt
                    .execute_plan(&audit_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
                    .expect("audit transition");
                fresh_rotations += 1;
                audit_cycles += 1;

                auto_rt
                    .complete_audit_stage1(format!("Audit cycle {audit_cycles} finding"))
                    .unwrap();
                auto_rt.record_audit_finding(
                    "medium".to_owned(),
                    format!("Finding at iter {iter}"),
                    "src/lib.rs".to_owned(),
                );

                let harden_plan = OrchestrationPlan {
                    trigger: DecisionTrigger::AuditComplete,
                    effective_profile: Some("hardening".to_owned()),
                    target_phase: LifecyclePhase::Hardening,
                    context_strategy: ContextStrategy::FreshSession,
                    overall_confidence: 0.94,
                    ..OrchestrationPlan::default()
                };
                auto_rt
                    .execute_plan(&harden_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
                    .expect("hardening transition");
                fresh_rotations += 1;
                hardening_cycles += 1;

                auto_rt.resolve_all_audit_findings();
                let return_plan = OrchestrationPlan {
                    trigger: DecisionTrigger::HardeningComplete,
                    effective_profile: Some("sustained".to_owned()),
                    target_phase: LifecyclePhase::Implementation,
                    context_strategy: ContextStrategy::Continue,
                    overall_confidence: 0.96,
                    ..OrchestrationPlan::default()
                };
                auto_rt
                    .execute_plan(&return_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
                    .expect("return transition");
            } else if iter % 15 == 0 {
                // Context compaction via independent inexpensive summarizer!
                let compact_plan = OrchestrationPlan {
                    trigger: DecisionTrigger::ContextPressure,
                    effective_profile: Some("sustained".to_owned()),
                    target_phase: LifecyclePhase::Implementation,
                    context_strategy: ContextStrategy::Compact,
                    overall_confidence: 0.90,
                    ..OrchestrationPlan::default()
                };
                auto_rt
                    .execute_plan(
                        &compact_plan,
                        &session,
                        &advisor_rt,
                        Some(&ralph_rt),
                        &|| {},
                    )
                    .expect("compaction transition");
                compactions += 1;
            }
        }

        let snap = auto_rt.state_snapshot();
        assert_eq!(audit_cycles, 4);
        assert_eq!(hardening_cycles, 4);
        assert!(compactions >= 5);
        assert_eq!(fresh_rotations, 8);
        assert_eq!(snap.phase, LifecyclePhase::Implementation);
        assert_eq!(snap.active_profile, "sustained");
        assert_eq!(snap.budgets.executor.calls, 105);
        assert!(
            snap.history.len() <= crate::auto_lifecycle::MAX_HISTORY_ENTRIES,
            "history ring must remain bounded"
        );
        assert!(
            snap.archived_sessions.len() <= crate::auto_lifecycle::MAX_ARCHIVED_SESSIONS,
            "archive list must remain bounded"
        );
        assert_eq!(
            ralph_rt.store().list(false).unwrap().len(),
            1,
            "must preserve exactly one Ralph loop across 105 iterations and 8 fresh sessions"
        );
        // Every archived session file must still exist on disk!
        for rec in &snap.archived_sessions {
            assert!(
                Path::new(&rec.session_path).exists(),
                "archived session {} missing on disk",
                rec.session_path
            );
        }

        // Simulate restart recovery by opening a brand-new AutoRuntime on the same workspace.
        let reloaded = AutoRuntime::new(
            auto_rt.agent_dir.clone(),
            auto_rt.workspace_root.clone(),
            true,
            catalog,
            Arc::clone(&auto_rt.responder),
            session.notice_sender(),
            session.custom_recorder(),
            None,
        );
        let reloaded_snap = reloaded.state_snapshot();
        assert_eq!(reloaded_snap.phase, LifecyclePhase::Implementation);
        assert_eq!(reloaded_snap.active_profile, "sustained");
        assert_eq!(reloaded_snap.budgets.executor.calls, 105);
        assert_eq!(
            reloaded_snap.archived_sessions.len(),
            snap.archived_sessions.len()
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn transactional_rollback_at_every_stage_preserves_session_model_advisor_ralph_and_archive() {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("tx-every-stage");
        let openai_id = catalog.provider("openai").unwrap().models()[0].id.clone();
        let anth_id = catalog.provider("anthropic").unwrap().models()[0]
            .id
            .clone();
        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "sustained".to_owned(),
                        role: ProfileRole::Sustained,
                        executor: RoleTarget::new(
                            "openai",
                            &openai_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        ralph_enabled: true,
                        ralph_max_iterations: 20,
                        ..EngineeringProfile::default()
                    },
                )?;
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "audit".to_owned(),
                        role: ProfileRole::Audit,
                        categories: vec![TaskCategory::IndependentAudit],
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let ralph_rt = RalphRuntime::attach(
            &session,
            ralph::Store::new(root.join("work"), session.agent().session_id()),
            "base".to_owned(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
        ralph_rt
            .execute(ralph::RalphCommand::Start {
                name: "tx-loop".to_owned(),
                task_content: "# Task\n- [ ] Step 1\n".to_owned(),
                options: ralph::LoopOptions {
                    max_iterations: 20,
                    items_per_iteration: 1,
                    reflect_every: 5,
                },
            })
            .unwrap();

        let orig_session_id = session.agent().session_id();
        let orig_model = session.agent().state().model.clone();
        let orig_thinking = session.agent().state().thinking_level.clone();
        let orig_advisor = advisor_rt.overview().settings.clone();

        // Enter initial Implementation state on "sustained".
        let init_plan = OrchestrationPlan {
            trigger: DecisionTrigger::InitialTask,
            effective_profile: Some("sustained".to_owned()),
            target_phase: LifecyclePhase::Implementation,
            context_strategy: ContextStrategy::Continue,
            overall_confidence: 0.95,
            ..OrchestrationPlan::default()
        };
        auto_rt
            .execute_plan(&init_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
            .unwrap();
        let base_model = session.agent().state().model.clone();
        let base_advisor = advisor_rt.overview().settings.clone();
        let base_archives = auto_rt.archived_sessions().len();
        assert_eq!(base_archives, 0);
        let _ = (orig_model, orig_thinking, orig_advisor);

        // Inject failure at EVERY single transactional stage on a FreshSession switch to "audit"!
        let stages = [
            TransitionStage::Prepared,
            TransitionStage::StateCaptured,
            TransitionStage::HandoverValidated,
            TransitionStage::DestinationValidated,
            TransitionStage::SourceArchived,
            TransitionStage::DestinationInitialized,
            TransitionStage::Committed,
        ];
        for stage in stages {
            auto_rt.set_tx_failure_injection(Some((
                stage,
                format!("injected fault at stage {stage:?}"),
            )));
            let switch_plan = OrchestrationPlan {
                trigger: DecisionTrigger::AuditTriggered,
                effective_profile: Some("audit".to_owned()),
                target_phase: LifecyclePhase::IndependentAuditStage1,
                context_strategy: ContextStrategy::FreshSession,
                trigger_audit: true,
                overall_confidence: 0.96,
                ..OrchestrationPlan::default()
            };
            let err = auto_rt
                .execute_plan(&switch_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
                .expect_err("injected fault must fail transition");
            assert!(err.contains("injected fault"), "unexpected error: {err}");

            // Complete rollback assertions: session, model, advisor, Ralph ownership,
            // archive count, and persisted lifecycle state MUST all be intact!
            assert_eq!(
                session.agent().session_id(),
                orig_session_id,
                "session ID must roll back after fault at {stage:?}"
            );
            assert_eq!(
                session.agent().state().model.provider,
                base_model.provider,
                "model provider must roll back after fault at {stage:?}"
            );
            assert_eq!(
                advisor_rt.overview().settings.enabled,
                base_advisor.enabled,
                "advisor override must roll back after fault at {stage:?}"
            );
            let loop_after = ralph_rt
                .current()
                .unwrap()
                .expect("Ralph loop must remain owned by original session");
            assert_eq!(loop_after.name, "tx-loop");
            assert_eq!(
                auto_rt.archived_sessions().len(),
                base_archives,
                "archive list must NOT grow when transaction rolls back at {stage:?}"
            );
            let st = auto_rt.state_snapshot();
            assert_eq!(st.phase, LifecyclePhase::Implementation);
            assert_eq!(st.active_profile, "sustained");
            assert!(st.in_flight_tx.is_none());
        }

        // Now run cleanly without fault injection and verify commit succeeds cleanly!
        let clean_plan = OrchestrationPlan {
            trigger: DecisionTrigger::AuditTriggered,
            effective_profile: Some("audit".to_owned()),
            target_phase: LifecyclePhase::IndependentAuditStage1,
            context_strategy: ContextStrategy::FreshSession,
            trigger_audit: true,
            overall_confidence: 0.96,
            ..OrchestrationPlan::default()
        };
        auto_rt
            .execute_plan(&clean_plan, &session, &advisor_rt, Some(&ralph_rt), &|| {})
            .expect("clean transition must commit");
        assert_ne!(session.agent().session_id(), orig_session_id);
        assert_eq!(auto_rt.archived_sessions().len(), 1);
        assert_eq!(
            auto_rt.state_snapshot().phase,
            LifecyclePhase::IndependentAuditStage1
        );
        assert!(
            auto_rt
                .state_snapshot()
                .last_rotation_occupancy_pct
                .is_some(),
            "post-rotation occupancy must be recorded for hysteresis"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn audit_stage1_withholds_prior_narrative_and_stage2_restores_it() {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("audit-isolation");
        let openai_id = catalog.provider("openai").unwrap().models()[0].id.clone();
        let anth_id = catalog.provider("anthropic").unwrap().models()[0]
            .id
            .clone();
        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "sustained".to_owned(),
                        role: ProfileRole::Sustained,
                        executor: RoleTarget::new(
                            "openai",
                            &openai_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        ..EngineeringProfile::default()
                    },
                )?;
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "audit".to_owned(),
                        role: ProfileRole::Audit,
                        categories: vec![TaskCategory::IndependentAudit],
                        executor: RoleTarget::new(
                            "anthropic",
                            &anth_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        context_policy: ContextStrategy::FreshSession,
                        ..EngineeringProfile::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        // Seed a realistic prior handover narrative in AutoRuntime state.
        let prior_marker = "PRIOR_EXECUTOR_CONCLUSION_XYZ_9876";
        {
            let mut st = lock(&auto_rt.state);
            st.phase = LifecyclePhase::Implementation;
            st.active_profile = "sustained".to_owned();
            st.original_objective = "Build a crash-safe WAL".to_owned();
            st.last_handover = Some(HandoverV1::new(
                "ho-prior-1",
                "openai/gpt-4o-mini",
                AuthoritativeState {
                    original_user_objective: "Build a crash-safe WAL".to_owned(),
                    ..AuthoritativeState::default()
                },
                Some(crate::summarizer::NarrativeSummary {
                    project_requirements: vec!["Crash-safe WAL".to_owned()],
                    implementation_completed: vec![prior_marker.to_owned()],
                    ..crate::summarizer::NarrativeSummary::default()
                }),
                Vec::new(),
            ));
        }

        // Enter Independent Audit Stage 1 -> fresh session must NOT see prior_marker!
        let audit_plan = OrchestrationPlan {
            trigger: DecisionTrigger::AuditTriggered,
            effective_profile: Some("audit".to_owned()),
            target_phase: LifecyclePhase::IndependentAuditStage1,
            context_strategy: ContextStrategy::FreshSession,
            trigger_audit: true,
            overall_confidence: 0.95,
            ..OrchestrationPlan::default()
        };
        auto_rt
            .execute_plan(&audit_plan, &session, &advisor_rt, None, &|| {})
            .expect("enter stage 1");

        let stage1_msgs_text: String = session
            .agent()
            .state()
            .messages
            .iter()
            .map(|m| format!("{m:?}"))
            .collect();
        assert!(
            !stage1_msgs_text.contains(prior_marker),
            "Stage 1 isolated session MUST NOT contain prior executor narrative!"
        );
        assert!(
            auto_rt.state_snapshot().audit_prior_handover.is_some(),
            "prior handover must be preserved out-of-band for Stage 2"
        );

        // Complete Stage 1 -> Stage 2 comparison prompt MUST restore prior_marker!
        let stage2_prompt = auto_rt
            .complete_audit_stage1("Stage 1 independent finding: missing fsync on dir.".to_owned())
            .expect("advance to stage 2");
        assert!(
            stage2_prompt.contains(prior_marker),
            "Stage 2 prompt MUST include the preserved prior handover narrative!"
        );
        assert!(
            stage2_prompt.contains("missing fsync on dir"),
            "Stage 2 prompt must include Stage 1 independent findings"
        );
        assert_eq!(
            auto_rt.state_snapshot().phase,
            LifecyclePhase::IndependentAuditStage2
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn pause_block_cancel_loopback_validation_and_role_budget_routing() {
        // Strict RFC 3986 loopback validation rejects spoofed hostnames (F-06).
        assert!(is_loopback_http_url("http://127.0.0.1:8080/v1/systemone"));
        assert!(is_loopback_http_url("http://localhost:8080/v1/systemone"));
        assert!(is_loopback_http_url("http://[::1]:8080/v1/systemone"));
        assert!(!is_loopback_http_url(
            "http://localhost.evil.com/v1/systemone"
        ));
        assert!(!is_loopback_http_url(
            "http://127.0.0.1.evil.com/v1/systemone"
        ));
        assert!(!is_loopback_http_url("https://localhost/v1/systemone"));

        let (root, _catalog, session, advisor_rt, auto_rt) = build_fixture("halted-and-budgets");
        auto_rt
            .set_mode(Scope::Global, OperatingMode::Full)
            .unwrap();
        // Pause during Hardening -> resume MUST restore Hardening (not Implementation!).
        {
            let mut st = lock(&auto_rt.state);
            st.phase = LifecyclePhase::Hardening;
            st.active_profile = "hardening".to_owned();
            st.original_objective = "Harden parser".to_owned();
        }
        auto_rt.pause(Some("user review".to_owned()));
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Paused);
        auto_rt.resume();
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Hardening);

        // Blocked task does not silently reactivate via prompt or checkpoint.
        auto_rt.block("awaiting credentials".to_owned());
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Blocked);
        assert!(matches!(
            auto_rt.before_user_prompt("continue", &session, &advisor_rt, None, &|| {}),
            PromptHookResult::Paused { .. }
        ));
        assert!(
            auto_rt
                .on_checkpoint(
                    DecisionTrigger::RalphIterationComplete,
                    Some(20),
                    0,
                    false,
                    false,
                    &session,
                    &advisor_rt,
                    None,
                    &|| {},
                )
                .unwrap()
                .is_none()
        );
        auto_rt.resume();
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Hardening);

        // Cancelled task stays cancelled until explicit resume/reset.
        auto_rt.cancel_task(Some("aborted".to_owned()));
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Cancelled);
        assert!(matches!(
            auto_rt.before_user_prompt("do something", &session, &advisor_rt, None, &|| {}),
            PromptHookResult::Paused { .. }
        ));
        auto_rt.resume();
        assert_eq!(auto_rt.state_snapshot().phase, LifecyclePhase::Idle);

        // Role budget routing: audit turns bill budgets.audits, not budgets.executor!
        {
            let mut st = lock(&auto_rt.state);
            st.phase = LifecyclePhase::IndependentAuditStage1;
            st.active_profile = "audit".to_owned();
        }
        auto_rt.observe_turn_outcome(false, true, 500, 120, 0.015, false);
        let snap = auto_rt.state_snapshot();
        assert_eq!(snap.budgets.audits.calls, 1);
        assert_eq!(snap.budgets.audits.input_tokens, 500);
        assert_eq!(snap.budgets.executor.calls, 0);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn summarizer_budget_exhaustion_enforces_pause_and_authorized_fallback_without_overbudget_calls()
     {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("sum-budget-exhaust");
        let openai_id = catalog.provider("openai").unwrap().models()[0].id.clone();
        auto_rt
            .edit_store(|s| {
                s.upsert_profile(
                    Scope::Global,
                    EngineeringProfile {
                        name: "sustained".to_owned(),
                        role: ProfileRole::Sustained,
                        executor: RoleTarget::new(
                            "openai",
                            &openai_id,
                            "",
                            Some(AuthMechanism::Environment),
                        ),
                        ..EngineeringProfile::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();

        // Configure summarizer enabled with maxCallsPerTask = 1 and Pause on exhausted budget.
        auto_rt
            .edit_store(|s| {
                s.set(Scope::Global, "summarizer.enabled", json!(true))?;
                s.set(Scope::Global, "summarizer.provider", json!("openai"))?;
                s.set(Scope::Global, "summarizer.model", json!("gpt-4o-mini"))?;
                s.set(Scope::Global, "summarizer.maxCallsPerTask", json!(1))?;
                s.set(
                    Scope::Global,
                    "summarizer.onFailure",
                    json!("authoritative-state-only"),
                )?;
                s.set(Scope::Global, "budgets.onExhausted", json!("pause"))?;
                Ok(())
            })
            .unwrap();

        // Simulate 1 summarizer call already consumed (1/1 exhausted).
        {
            let mut st = lock(&auto_rt.state);
            st.phase = LifecyclePhase::Implementation;
            st.active_profile = "sustained".to_owned();
            st.summarizations_in_task = 1;
            st.budgets.summarizer.calls = 1;
        }

        let plan = OrchestrationPlan {
            trigger: DecisionTrigger::FollowUpMessage,
            effective_profile: Some("sustained".to_owned()),
            target_phase: LifecyclePhase::Implementation,
            context_strategy: ContextStrategy::FreshSession,
            overall_confidence: 0.95,
            ..OrchestrationPlan::default()
        };

        // 1) Under budgets.onExhausted = "pause", transition fails AND persists paused=true with 0 extra summarizer calls!
        let err = auto_rt
            .execute_plan(&plan, &session, &advisor_rt, None, &|| {})
            .expect_err("must enforce exhausted summarizer budget");
        assert!(err.contains("summarizer task call budget exhausted"));
        let snap = auto_rt.state_snapshot();
        assert!(
            snap.paused,
            "persisted state must record paused=true on budget exhaustion pause"
        );
        assert_eq!(snap.phase, LifecyclePhase::Paused);
        assert_eq!(
            snap.budgets.summarizer.calls, 1,
            "zero over-budget summarizer calls permitted"
        );

        // 2) Resume and switch budgets.onExhausted = "apply-authorized-fallback" with summarizer.onFailure = "authoritative-state-only".
        auto_rt.resume();
        auto_rt
            .edit_store(|s| {
                s.set(
                    Scope::Global,
                    "budgets.onExhausted",
                    json!("apply-authorized-fallback"),
                )?;
                Ok(())
            })
            .unwrap();

        let notices = auto_rt
            .execute_plan(&plan, &session, &advisor_rt, None, &|| {})
            .expect("apply-authorized-fallback + authoritative-state-only should rotate safely without calling summarizer");
        assert!(
            notices
                .iter()
                .any(|n| n.contains("authoritative state only")),
            "expected authoritative-state-only notice, got {notices:?}"
        );
        let snap2 = auto_rt.state_snapshot();
        assert!(!snap2.paused);
        assert_eq!(
            snap2.budgets.summarizer.calls, 1,
            "still zero over-budget summarizer calls"
        );
        assert!(
            snap2
                .last_handover
                .as_ref()
                .is_some_and(|h| h.narrative.is_none()),
            "degraded handover must contain authoritative state only"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn profile_drift_reapply_preserves_state_archives_incomplete_audit_and_blocks_silent_fallback()
    {
        let (root, catalog, session, advisor_rt, auto_rt) = build_fixture("profile-drift-reapply");

        // Start a Ralph loop at iteration 14 and pause it for an active Stage 1 audit originally
        // running on openai/gpt-4o with $8.42 accumulated metered spend and 2 completed audits.
        let ralph_rt = RalphRuntime::attach(
            &session,
            ralph::Store::new(root.join("work"), session.agent().session_id()),
            "base".to_owned(),
            Arc::new(|_| {}),
            None,
        )
        .unwrap();
        ralph_rt
            .execute(ralph::RalphCommand::Start {
                name: "goshdos-mission".to_owned(),
                task_content: "# GoshDOS\n- [ ] Continue kernel work\n".to_owned(),
                options: ralph::LoopOptions {
                    max_iterations: 100,
                    items_per_iteration: 1,
                    reflect_every: 5,
                },
            })
            .expect("start ralph");
        let mut loop_state = ralph_rt
            .store()
            .load("goshdos-mission", false)
            .expect("load ralph")
            .expect("ralph exists");
        for _ in 0..13 {
            let _ = ralph_rt.store().advance(&mut loop_state);
        }
        let _ = ralph_rt.store().suspend_for_phase("goshdos-mission");

        let initial_model = catalog
            .resolve_model("openai/gpt-4o")
            .expect("gpt-4o in test catalog")
            .model;
        session.agent().set_model(initial_model);
        session.agent().set_thinking_level("high");
        {
            let mut st = lock(&auto_rt.state);
            st.phase = LifecyclePhase::IndependentAuditStage1;
            st.active_profile = "audit".to_owned();
            st.audits_in_task = 2;
            st.audit_attempts_in_task = 2;
            st.audit_restarts_in_task = 0;
            st.budgets.executor.metered_cost_usd = 8.42;
            st.budgets
                .record_model_usage("openai", "gpt-4o", "Executor", 4, 40_000, 10_000, 8.42, 0);
            st.push_audit_finding(
                "high".to_owned(),
                "Prior open finding".to_owned(),
                "src/usb.rs:42".to_owned(),
            );
            st.active_audit = Some(AuditResultRecord::new_in_progress(
                "audit-1-2".to_owned(),
                1,
                "abc1234".to_owned(),
            ));
            st.paused = true;
            st.pre_pause_phase = Some(LifecyclePhase::IndependentAuditStage1);
            st.phase = LifecyclePhase::Paused;
        }

        // Update auto.json on disk to reassign the `audit` profile executor to a nonexistent model
        // first -> drift MUST be detected AND reapply MUST reject without mutating or falling back!
        auto_rt
            .edit_store(|s| {
                s.set(
                    Scope::Global,
                    "profiles.audit.executor.provider",
                    json!("openai"),
                )?;
                s.set(
                    Scope::Global,
                    "profiles.audit.executor.model",
                    json!("nonexistent-model-xyz"),
                )?;
                Ok(())
            })
            .unwrap();
        let drift_bad = auto_rt.detect_profile_drift(&session, &advisor_rt);
        assert!(
            drift_bad.has_drift(),
            "must detect persisted vs configured drift"
        );
        let err = auto_rt
            .reapply_active_profile(
                None,
                false,
                true,
                &session,
                &advisor_rt,
                Some(&ralph_rt),
                &|| {},
            )
            .expect_err("invalid model must fail validation cleanly without silent fallback");
        assert!(
            err.to_ascii_lowercase().contains("not found")
                || err.to_ascii_lowercase().contains("unknown")
                || err.to_ascii_lowercase().contains("unavailable"),
            "unexpected validation error: {err}"
        );
        // Verify zero state loss and zero silent provider change after failed validation!
        assert_eq!(session.agent().model_and_streaming_meta().0.id, "gpt-4o");
        assert!((auto_rt.state_snapshot().budgets.executor.metered_cost_usd - 8.42).abs() < 1e-6);

        // Now update `profiles.audit.executor` to a valid different model (`openai/gpt-4o-mini`)
        // and reapply safely!
        auto_rt
            .edit_store(|s| {
                s.set(
                    Scope::Global,
                    "profiles.audit.executor.provider",
                    json!("openai"),
                )?;
                s.set(
                    Scope::Global,
                    "profiles.audit.executor.model",
                    json!("gpt-4o-mini"),
                )?;
                s.set(
                    Scope::Global,
                    "profiles.audit.executor.thinking",
                    json!("medium"),
                )?;
                Ok(())
            })
            .unwrap();
        let outcome = auto_rt
            .reapply_active_profile(
                None,
                false,
                true,
                &session,
                &advisor_rt,
                Some(&ralph_rt),
                &|| {},
            )
            .expect("safe profile reapply should succeed");
        assert!(
            outcome.restarted_independent_audit,
            "replacing interrupted auditor must archive incomplete evidence and restart Stage 1 independently"
        );
        assert_eq!(
            session.agent().model_and_streaming_meta().0.id,
            "gpt-4o-mini"
        );

        let after = auto_rt.state_snapshot();
        assert_eq!(after.phase, LifecyclePhase::IndependentAuditStage1);
        assert!(!after.paused);
        // Unique audit count preserved (2), while restarts & attempts tracked separately!
        assert_eq!(after.audits_in_task, 2);
        assert_eq!(after.audit_restarts_in_task, 1);
        assert_eq!(after.audit_attempts_in_task, 3);
        // Metered budgets, prior findings, archived session, and Ralph iteration 14 preserved!
        assert!((after.budgets.executor.metered_cost_usd - 8.42).abs() < 1e-6);
        assert_eq!(after.audit_findings.len(), 1);
        assert!(!after.archived_sessions.is_empty());
        let ralph_loop = ralph_rt
            .store()
            .load("goshdos-mission", false)
            .expect("load ralph")
            .expect("ralph preserved");
        assert_eq!(ralph_loop.iteration, 14);
        assert!(
            !auto_rt
                .detect_profile_drift(&session, &advisor_rt)
                .has_drift(),
            "drift must clear immediately once profile is reapplied"
        );

        let _ = fs::remove_dir_all(root);
    }
}
