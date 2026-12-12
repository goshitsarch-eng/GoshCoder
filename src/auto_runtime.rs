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
    advisor::{self, Redactor, Scope},
    advisor_runtime::AdvisorRuntime,
    agent::{AssistantResponder, CancellationToken},
    agents,
    auto_config::{
        AutoSettings, AutoStore, ContextStrategy, EngineeringProfile, OperatingMode,
        PortableAutoBundle, ProfileRole, RoleTarget, ValidationIssue, validate_settings,
    },
    auto_lifecycle::{
        AUDIT_RESULT_TOOL_NAME, ArchivedSessionRecord, AuditCompletionStatus, AuditResultRecord,
        AuditResultSubmission, CUSTOM_TYPE, ClassificationInput, DecisionAuthority,
        DecisionHistoryEntry, DecisionTrigger, HARDENING_RESOLUTION_TOOL_NAME,
        HardeningResolutionSubmission, LifecyclePhase, MAX_AUDIT_CLARIFICATION_ATTEMPTS,
        OrchestrationPlan, PendingTransition, PersistedAutoState, RecoveryOutcome, TransitionStage,
        TransitionTransaction, audit_result_tool_parameters, check_budget, check_decision_gate,
        check_total_budget, classify_and_plan_checkpoint, classify_and_plan_initial,
        explain_history_entry, extract_fenced_audit_result, extract_fenced_hardening_resolution,
        format_active_session_label, hardening_resolution_tool_parameters, is_periodic_audit_due,
        load_workspace_state, save_workspace_state, validate_audit_result_submission,
    },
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
        build_audit_stage1_prompt, build_audit_stage2_prompt, build_hardening_kickoff_prompt,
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

/// Snapshot of Auto Mode status for sidebar rendering, `/auto status`, and panels.
#[derive(Clone, Debug)]
pub struct AutoOverview {
    pub settings: AutoSettings,
    pub mode: OperatingMode,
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
    pub open_audit_findings: usize,
    pub active_audit_status: Option<String>,
    pub inconsistent_audit_notice: Option<String>,
    pub hardening_cycles: u32,
    pub escalations: u32,
    pub decisions_task: u32,
    pub decisions_session: u32,
    pub summarizations_task: u32,
    pub total_metered_cost_usd: f64,
    pub decision_cost_usd: f64,
    pub summarizer_cost_usd: f64,
    pub next_checkpoint: String,
    pub user_override_profile: Option<String>,
    pub user_override_phase: Option<LifecyclePhase>,
    pub archived_sessions_count: usize,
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
/// newly incurred advisor/arbitrator calls and tokens to `PersistedAutoState.budgets`.
#[derive(Clone, Debug, Default)]
struct AdvisorSyncWatermark {
    session_id: String,
    advisor_calls: u32,
    advisor_in: u64,
    advisor_out: u64,
    arbitrator_calls: u32,
    arbitrator_in: u64,
    arbitrator_out: u64,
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
        let store = AutoStore::load(&agent_dir, Some(&workspace_root), project_trusted);
        for warning in store.warnings() {
            notices.push(NOTICE_KIND, warning.clone());
        }
        let mut settings = store.settings();
        if let Some(m) = mode_override {
            settings.mode = m;
        }
        let (mut state, load_warning) = load_workspace_state(&agent_dir, &workspace_root);
        if let Some(warn) = load_warning {
            notices.push(NOTICE_KIND, warn);
        }
        let recovery = state.recover_interrupted_transition();
        if recovery != RecoveryOutcome::Clean {
            notices.push(NOTICE_KIND, format!("Recovery: {recovery}"));
            let _ = save_workspace_state(&agent_dir, &workspace_root, &state);
        }

        let mode_code = encode_mode(settings.mode);
        Self {
            agent_dir,
            workspace_root,
            catalog,
            responder,
            notices,
            recorder,
            mode_atomic: Arc::new(AtomicU8::new(mode_code)),
            store: Arc::new(Mutex::new(store)),
            state: Arc::new(Mutex::new(state)),
            backend_override: Arc::new(Mutex::new(None)),
            engine: Arc::new(Mutex::new(None)),
            transition_lock: Arc::new(Mutex::new(())),
            active_cancel: Arc::new(Mutex::new(None)),
            tx_seq: Arc::new(AtomicU64::new(1)),
            advisor_sync_watermark: Arc::new(Mutex::new(AdvisorSyncWatermark::default())),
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

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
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

    /// Reloads two-layer config store when project `/trust` changes.
    pub fn reload_trust(&self, project_trusted: bool) {
        let store = AutoStore::load(&self.agent_dir, Some(&self.workspace_root), project_trusted);
        let mode = store.settings().mode;
        *lock(&self.store) = store;
        self.mode_atomic.store(encode_mode(mode), Ordering::Release);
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
            let new_mode = store.settings().mode;
            self.mode_atomic
                .store(encode_mode(new_mode), Ordering::Release);
            *lock(&self.engine) = None;
        }
        result
    }

    /// Switches operating mode (`Manual`, `Assisted`, `Full`) and saves it in `scope`.
    pub fn set_mode(&self, scope: Scope, mode: OperatingMode) -> Result<(), String> {
        self.edit_store(|store| store.set(scope, "mode", json!(mode.as_str())))?;
        if mode == OperatingMode::Manual {
            self.cancel();
            let mut st = lock(&self.state);
            st.pending_transition = None;
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        self.record_session_event("mode_change", json!({ "mode": mode.as_str() }));
        Ok(())
    }

    /// Sets mode for this session only without altering saved `auto.json`.
    pub fn set_session_mode(&self, mode: OperatingMode) {
        self.mode_atomic.store(encode_mode(mode), Ordering::Release);
        if mode == OperatingMode::Manual {
            self.cancel();
            lock(&self.state).pending_transition = None;
        }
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

    /// Re-applies the currently persisted `active_profile`'s executor model,
    /// thinking level, advisor override, and session label to the live runtime.
    pub fn apply_active_profile(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        sync_runtime: &dyn Fn(),
    ) {
        let profile_name = lock(&self.state).active_profile.clone();
        if !profile_name.is_empty()
            && let Some(prof) = self.settings().profiles.get(&profile_name)
        {
            if let Ok((model, thinking)) = self.resolve_executor_model(&prof.executor) {
                session.agent().set_model(model);
                session.agent().set_thinking_level(thinking);
            }
            let _ = advisor.apply_profile_override(prof);
        }
        self.sync_session_label(session);
        sync_runtime();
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
        if !st.phase.is_terminal_or_halted() {
            st.pre_pause_phase = Some(st.phase);
            st.phase = LifecyclePhase::Paused;
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.record_session_event("paused", json!({ "reason": st.pause_reason }));
    }

    /// Marks the active task as explicitly Blocked (will not silently resume).
    pub fn block(&self, reason: String) {
        let mut st = lock(&self.state);
        st.paused = true;
        st.pause_reason = Some(reason.clone());
        if !st.phase.is_terminal_or_halted() {
            st.pre_pause_phase = Some(st.phase);
            st.phase = LifecyclePhase::Blocked;
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.record_session_event("blocked", json!({ "reason": reason }));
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
    }

    /// Resumes Auto Mode from a paused, blocked, or cancelled state.
    pub fn resume(&self) {
        let mut st = lock(&self.state);
        st.paused = false;
        st.pause_reason = None;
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
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.record_session_event("resumed", json!({ "phase": st.phase.as_str() }));
    }

    /// Sets or clears explicit user profile or phase overrides (Section 7 & 21:
    /// user overrides ALWAYS take precedence over Jev!).
    pub fn set_override(
        &self,
        profile: Option<String>,
        phase: Option<LifecyclePhase>,
    ) -> Result<String, String> {
        let settings = self.settings();
        if let Some(ref p) = profile
            && !settings.profiles.contains_key(p)
        {
            return Err(format!("unknown engineering profile {p:?}"));
        }
        let mut st = lock(&self.state);
        st.user_override_profile = profile.clone();
        st.user_override_phase = phase;
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        self.invalidate_cache();
        Ok(match (profile, phase) {
            (None, None) => "Cleared Auto Mode overrides; Jev classification restored.".to_owned(),
            (p, ph) => format!(
                "Pinned override: profile={}, phase={}",
                p.as_deref().unwrap_or("auto"),
                ph.map_or("auto", LifecyclePhase::as_str)
            ),
        })
    }

    /// Resets workspace Auto Mode lifecycle state, cache, and counters.
    pub fn reset_state(&self) {
        self.cancel();
        let fresh = PersistedAutoState::default();
        *lock(&self.state) = fresh.clone();
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &fresh);
        self.invalidate_cache();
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

    /// Produces an [`AutoOverview`] for sidebar and `/auto status`.
    pub fn overview(
        &self,
        session: &SessionRuntime,
        advisor: &AdvisorRuntime,
        ralph: Option<&RalphRuntime>,
    ) -> AutoOverview {
        let settings = self.settings();
        let st = lock(&self.state).clone();
        let agent_state = session.agent().state();
        let adv_ov = advisor.overview();
        let active_executor = if agent_state.model.provider.is_empty() {
            "unselected".to_owned()
        } else {
            format!("{}/{}", agent_state.model.provider, agent_state.model.id)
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
        let ralph_summary = ralph
            .and_then(|r| r.current().ok().flatten())
            .map(|loop_state| loop_state.summary())
            .or_else(|| {
                st.suspended_ralph_loop.as_deref().map(|name| {
                    ralph
                        .and_then(|r| r.store().named(name).ok())
                        .map(|l| format!("suspended: {}", l.summary()))
                        .unwrap_or_else(|| format!("suspended ({name})"))
                })
            })
            .unwrap_or_else(|| "inactive".to_owned());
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
        let next_checkpoint = if st.pending_transition.is_some() {
            "awaiting approval (/auto approve)".to_owned()
        } else if st.paused {
            "paused (/auto resume)".to_owned()
        } else if settings.audit.enabled && settings.audit.every_n_ralph_iterations > 0 {
            let next_iter = st
                .last_audit_ralph_iteration
                .saturating_add(settings.audit.every_n_ralph_iterations);
            format!("audit at Ralph iter {next_iter}")
        } else {
            "next milestone / turn end".to_owned()
        };

        let open_audit_findings = st.open_audit_findings_count();
        let active_audit_status = st
            .active_audit
            .as_ref()
            .map(|a| format!("{} (stage {})", a.status.as_str(), a.stage));
        let inconsistent_audit_notice = st.inconsistent_audit_notice.clone();
        let archived_sessions_count = st.archived_sessions.len();
        let last_decision = st.history.back().cloned();
        AutoOverview {
            mode: settings.mode,
            phase: st.phase,
            paused: st.paused,
            pause_reason: st.pause_reason,
            active_profile: st.active_profile,
            current_category: st.current_category.map(|c| c.title().to_owned()),
            current_complexity: st.current_complexity,
            active_executor,
            active_advisor,
            active_arbitrator,
            ralph_summary,
            decision_engine,
            summarizer,
            last_decision,
            pending_transition: st.pending_transition,
            context_rotations: st.rotations_in_task,
            audits_completed: st.audits_in_task,
            open_audit_findings,
            active_audit_status,
            inconsistent_audit_notice,
            hardening_cycles: st.hardening_cycles_in_task,
            escalations: st.escalations_in_task,
            decisions_task: st.decisions_in_task,
            decisions_session: st.decisions_in_session,
            summarizations_task: st.summarizations_in_task,
            total_metered_cost_usd: st.budgets.total_metered_cost_usd(),
            decision_cost_usd: st.budgets.decision_engine.metered_cost_usd,
            summarizer_cost_usd: st.budgets.summarizer.metered_cost_usd,
            next_checkpoint,
            user_override_profile: st.user_override_profile,
            user_override_phase: st.user_override_phase,
            archived_sessions_count,
            settings,
        }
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
        let trigger = if st_snapshot.original_objective.is_empty()
            || matches!(
                st_snapshot.phase,
                LifecyclePhase::Idle | LifecyclePhase::Completed
            ) {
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
        let plan = {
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
                Ok(p) => p,
                Err(err) => {
                    drop(_cancel_guard);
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
            if !plan.is_continuation && trigger == DecisionTrigger::InitialTask {
                st.task_id = st.task_id.saturating_add(1);
                st.original_objective = prompt.trim().chars().take(4_000).collect();
                st.task_started_at_ms = now_millis();
                st.decisions_in_task = 0;
                st.summarizations_in_task = 0;
                st.audits_in_task = 0;
                st.hardening_cycles_in_task = 0;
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
            self.pause(Some(reason.clone()));
            self.sync_session_label(session);
            self.record_history(&plan, false, plan.canonical_policy_outcome());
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
            return PromptHookResult::AwaitingApproval { plan, summary };
        }

        match self.execute_plan(&plan, session, advisor, ralph, sync_advisor) {
            Ok(notices) => PromptHookResult::Proceed {
                applied_plan: Some(plan),
                notices,
            },
            Err(err) => {
                self.notices.push(
                    NOTICE_KIND,
                    format!("Transition failed (source state preserved): {err}"),
                );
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
        let pending = lock(&self.state)
            .pending_transition
            .take()
            .ok_or_else(|| "No pending Auto Mode transition awaits approval.".to_owned())?;
        let mut plan = pending.plan;
        plan.requires_user_approval = false;
        let result = self.execute_plan(&plan, session, advisor, ralph, sync_advisor);
        if result.is_err() {
            // Preserve state cleanly.
            let st = lock(&self.state);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
        result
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
        Ok(
            "Rejected pending Auto Mode recommendation; continuing with current profile."
                .to_owned(),
        )
    }

    /// Evaluates meaningful post-turn lifecycle checkpoints (periodic audits,
    /// repeated failures, context pressure, audit/hardening transitions).
    ///
    /// Never invokes Jev on every token or minor edit — checks deterministic
    /// gates first and only queries Jev at meaningful checkpoints.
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
            st.clone()
        };

        // Check deterministic periodic audit trigger first!
        let ralph_iter = ralph
            .and_then(|r| r.current().ok().flatten())
            .map_or(0, |l| l.iteration);
        let audit_due = is_periodic_audit_due(
            &settings,
            &st_snap,
            ralph_iter,
            verified_changed_files,
            milestone_completed,
            release_readiness,
            now_millis(),
        );
        let effective_trigger = if audit_due.is_some() {
            DecisionTrigger::AuditTriggered
        } else {
            trigger
        };

        if let Err(_cooldown_or_budget) =
            check_decision_gate(effective_trigger, &settings, &st_snap, now_millis())
        {
            return Ok(None);
        }

        let engine = self.get_or_build_engine(&settings)?;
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
                "Hardening checkpoint: openBlockingFindings={}, freshPassingChecks={}",
                st_snap.open_blocking_findings_count(),
                advisor.has_fresh_passing_checks()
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
            None,
        );
        input.active_context_percent = active_context_percent;
        input.changed_files_count = verified_changed_files;

        let plan = {
            let (cancel, _cancel_guard) = self.arm_cancellation();
            match classify_and_plan_checkpoint(
                &engine,
                &settings,
                &self.catalog,
                &st_snap,
                &input,
                effective_trigger,
                &cancel,
            ) {
                Ok(p) => p,
                Err(err) => {
                    drop(_cancel_guard);
                    let msg = err.to_string();
                    if settings.decision.on_failure
                        == crate::auto_config::DecisionFailurePolicy::Pause
                    {
                        self.pause(Some(format!(
                            "Checkpoint decision engine failure ({msg}); paused per policy."
                        )));
                        self.sync_session_label(session);
                    }
                    return Err(msg);
                }
            }
        };

        // Update decision counters & budgets.
        {
            let mut st = lock(&self.state);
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
            self.pause(Some(reason.clone()));
            self.sync_session_label(session);
            self.record_history(&plan, false, plan.canonical_policy_outcome());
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
            return Ok(Some(plan));
        }

        if plan.requires_user_approval {
            let summary = format_plan_approval_summary(&plan);
            let mut st = lock(&self.state);
            st.pending_transition = Some(PendingTransition {
                created_at_ms: now_millis(),
                plan: plan.clone(),
                prompt_summary: effective_trigger.as_str().to_owned(),
            });
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            drop(st);
            self.record_history(&plan, false, "awaiting-approval");
            self.notices.push(NOTICE_KIND, summary);
            return Ok(Some(plan));
        }

        let notices = self.execute_plan(&plan, session, advisor, ralph, sync_advisor)?;
        for n in notices {
            self.notices.push(NOTICE_KIND, n);
        }
        Ok(Some(plan))
    }

    /// Synchronizes newly incurred advisor and arbitrator usage from
    /// [`AdvisorRuntime`] into `PersistedAutoState.budgets` without double-counting
    /// across rotations or restarts.
    pub fn sync_advisor_usage(&self, advisor: &AdvisorRuntime, session_id: &str) {
        if !self.is_active() {
            return;
        }
        let ov = advisor.overview();
        let mut wm = lock(&self.advisor_sync_watermark);
        if wm.session_id != session_id {
            // New session (or freshly attached runtime): anchor baseline on restored
            // session totals if this is the very first sync on a resumed session, or
            // zero if totals are already fresh for a rotated session.
            wm.session_id = session_id.to_owned();
            wm.advisor_calls = 0;
            wm.advisor_in = 0;
            wm.advisor_out = 0;
            wm.arbitrator_calls = 0;
            wm.arbitrator_in = 0;
            wm.arbitrator_out = 0;
        }
        let d_adv_calls = ov.totals.consultations.saturating_sub(wm.advisor_calls);
        let d_adv_in = ov.totals.input_tokens.saturating_sub(wm.advisor_in);
        let d_adv_out = ov.totals.output_tokens.saturating_sub(wm.advisor_out);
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

        if d_adv_calls == 0
            && d_adv_in == 0
            && d_adv_out == 0
            && d_arb_calls == 0
            && d_arb_in == 0
            && d_arb_out == 0
        {
            return;
        }
        wm.advisor_calls = ov.totals.consultations;
        wm.advisor_in = ov.totals.input_tokens;
        wm.advisor_out = ov.totals.output_tokens;
        wm.arbitrator_calls = ov.arbitration_totals.arbitrations;
        wm.arbitrator_in = ov.arbitration_totals.input_tokens;
        wm.arbitrator_out = ov.arbitration_totals.output_tokens;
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

        let mut st = lock(&self.state);
        if d_adv_calls > 0 || d_adv_in > 0 || d_adv_out > 0 {
            st.budgets.advisor.calls = st.budgets.advisor.calls.saturating_add(d_adv_calls);
            st.budgets.advisor.input_tokens =
                st.budgets.advisor.input_tokens.saturating_add(d_adv_in);
            st.budgets.advisor.output_tokens =
                st.budgets.advisor.output_tokens.saturating_add(d_adv_out);
            st.budgets.advisor.is_subscription_or_agent = adv_sub;
        }
        if d_arb_calls > 0 || d_arb_in > 0 || d_arb_out > 0 {
            st.budgets.arbitrator.calls = st.budgets.arbitrator.calls.saturating_add(d_arb_calls);
            st.budgets.arbitrator.input_tokens =
                st.budgets.arbitrator.input_tokens.saturating_add(d_arb_in);
            st.budgets.arbitrator.output_tokens = st
                .budgets
                .arbitrator
                .output_tokens
                .saturating_add(d_arb_out);
            st.budgets.arbitrator.is_subscription_or_agent = arb_sub;
        }
        let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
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
        if failed {
            st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        } else if made_file_or_test_progress {
            st.consecutive_failures = 0;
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
        if !st.phase.is_audit() && via != "cli-recovery" && st.inconsistent_audit_notice.is_none() {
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
                st.sync_audit_findings_from_result(&record);
                st.active_audit = Some(record.clone());
                st.last_audit_result = Some(record.clone());
                st.inconsistent_audit_notice = None;
                let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
                drop(st);
                self.invalidate_cache();
                self.record_session_event(
                    "audit_result_submitted",
                    json!({
                        "auditId": record.audit_id,
                        "stage": record.stage,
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
            if rec.raw_narrative_excerpt.is_empty() && !excerpt.is_empty() {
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
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
        }
    }

    pub fn mark_audit_advisor_reviewed(&self, consultation_id: Option<u64>) {
        let mut st = lock(&self.state);
        if let Some(ref mut rec) = st.active_audit {
            rec.advisor_review_completed = true;
            rec.advisor_review_consultation_id = consultation_id;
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
            st.last_audit_result = Some(rec.clone());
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
        if let Some(ref mut rec) = st.active_audit {
            rec.advisor_review_completed = false;
            rec.advisor_review_consultation_id = Some(consultation_id);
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
                confidence: 1.0,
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
    /// withheld during Stage 1 isolation.
    pub fn complete_audit_stage1(&self, stage1_assessment: String) -> Result<String, String> {
        self.complete_audit_stage1_inner(stage1_assessment, None, 0)
    }

    /// Live runtime variant of [`Self::complete_audit_stage1`] that also updates
    /// the active session label and captures the advisor consultation baseline.
    pub fn complete_audit_stage1_with_session(
        &self,
        stage1_assessment: String,
        session: &SessionRuntime,
        advisor_consultations_now: u32,
    ) -> Result<String, String> {
        self.complete_audit_stage1_inner(
            stage1_assessment,
            Some(session),
            advisor_consultations_now,
        )
    }

    fn complete_audit_stage1_inner(
        &self,
        stage1_assessment: String,
        session: Option<&SessionRuntime>,
        advisor_consultations_now: u32,
    ) -> Result<String, String> {
        let redactor = Redactor::for_catalog(&self.catalog, std::env::vars());
        let (_, git_commit, _) = read_git_snapshot(&self.workspace_root);
        let (prompt, st_snap) = {
            let mut st = lock(&self.state);
            if st.phase != LifecyclePhase::IndependentAuditStage1 {
                return Err(format!(
                    "cannot advance audit stage 1 from phase {}",
                    st.phase.as_str()
                ));
            }
            let audit_id = st
                .active_audit
                .as_ref()
                .map(|a| a.audit_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| {
                    format!("audit-{}-{}", st.task_id.max(1), st.audits_in_task.max(1))
                });
            st.audit_stage1_report = Some(stage1_assessment.clone());
            st.phase = LifecyclePhase::IndependentAuditStage2;
            st.audit_start_advisor_consultations = advisor_consultations_now;
            st.active_audit = Some(AuditResultRecord::new_in_progress(audit_id, 2, git_commit));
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
                confidence: 1.0,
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
                rationale:
                    "Stage 1 unanchored independent audit recorded; advancing to Stage 2 comparison and structured result submission."
                        .to_owned(),
                budget_note: String::new(),
            };
            st.push_history(stage_entry);
            let _ = save_workspace_state(&self.agent_dir, &self.workspace_root, &st);
            let prompt = build_audit_stage2_prompt(&stage1_assessment, &handover, &redactor);
            (prompt, st.clone())
        };
        if let Some(sess) = session {
            self.sync_session_label_for_state(sess, &st_snap);
        }
        Ok(prompt)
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
                                out.handover
                            }
                            Err(_) => existing_prior.unwrap_or_else(|| {
                                HandoverV1::new(
                                    format!("ho-preaudit-{tx_id}"),
                                    "authoritative-only",
                                    authoritative.clone(),
                                    None,
                                    Vec::new(),
                                )
                            }),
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
                                    handover_opt = Some(out.handover);
                                }
                                Err(err) => {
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

            // Stage 4: Resolve & validate destination engineering profile, models, auth & capabilities.
            let target_profile = settings.profiles.get(&to_profile_name).cloned();
            let dest_ralph_enabled = target_profile.as_ref().is_some_and(|p| p.ralph_enabled);
            let resolved_executor: Option<(llm::Model, String)> =
                if let Some(ref prof) = target_profile {
                    Some(self.resolve_executor_model(&prof.executor)?)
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
            // consumed during audit/hardening turns (without cancelling user-owned
            // Ralph loops during ordinary Implementation).
            let entering_non_ralph_gate = !dest_ralph_enabled
                && (to_phase.is_audit() || to_phase == LifecyclePhase::Hardening);
            if entering_non_ralph_gate
                && let Some(ralph_rt) = ralph
                && let Some(ref active_loop) = active_ralph
                && active_loop.status == LoopStatus::Active
            {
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
            }

            // Stage 5 & 6: Apply context strategy & switch session/models atomically.
            let mut pending_archive_record: Option<ArchivedSessionRecord> = None;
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
                        let summaries = session.agent().state().compactions;
                        match compaction::compact_with_precomputed_summary(
                            session.agent(),
                            ho.render_for_session(),
                            &summaries,
                        ) {
                            Ok(_) => {
                                compacted_in_place = true;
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

            // Apply Advisor & Arbitrator overrides for destination profile WITHOUT losing counters/objections!
            if let Some(ref prof) = target_profile {
                let applied = advisor.apply_profile_override(prof);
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
            let should_ensure_ralph = dest_ralph_enabled
                && !to_phase.is_audit()
                && (plan.activate_ralph
                    || (to_phase == LifecyclePhase::Implementation
                        && (has_suspended_ralph || mission_authorized)));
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
            let st_committed = {
                let mut st = lock(&self.state);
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
                    if let Some(rec) = st.active_audit.take() {
                        st.last_audit_result = Some(rec);
                    }
                }
                if to_phase == LifecyclePhase::IndependentAuditStage1 {
                    st.audits_in_task = st.audits_in_task.saturating_add(1);
                    st.last_audit_at_ms = now_millis();
                    if let Some(ref r) = active_ralph {
                        st.last_audit_ralph_iteration = r.iteration;
                    }
                    if let Some(prior) = preserved_prior_for_audit_stage2 {
                        st.audit_prior_handover = Some(prior);
                    }
                    let audit_id = format!("audit-{}-{}", st.task_id.max(1), st.audits_in_task);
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
                }
                if let Some(ref loop_name) = suspended_ralph_loop {
                    st.suspended_ralph_loop = Some(loop_name.clone());
                } else if resumed_ralph_loop.is_some()
                    || (dest_ralph_enabled && to_phase == LifecyclePhase::Implementation)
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
                st.phase = to_phase;
                st.pending_transition = None;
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
                    "decisionAuthority": plan.decision_authority.as_str(),
                    "policyOutcome": plan.canonical_policy_outcome(),
                    "rationale": plan.rationale
                }),
            );

            notices.push(format!(
                "Auto Mode: {} -> {} | profile {} | context {} | {} ({:.0}%)",
                from_phase.title(),
                to_phase.title(),
                if to_profile_name.is_empty() {
                    "active"
                } else {
                    &to_profile_name
                },
                plan.context_strategy.title(),
                plan.canonical_policy_outcome(),
                plan.overall_confidence * 100.0
            ));
            Ok(notices)
        })();

        if let Err(ref err) = run_result {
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
        if out.metered_cost_usd.is_finite() && out.metered_cost_usd > 0.0 {
            st.budgets.summarizer.metered_cost_usd += out.metered_cost_usd;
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
        let loop_name = suspended_name.unwrap_or_else(|| format!("auto-task-{task_id}"));
        // If a paused/suspended loop for this mission exists, resume it preserving
        // its exact iteration count (do NOT call RalphCommand::Resume which adds +1!).
        if let Ok(existing) = ralph_rt.store().named(&loop_name) {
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
        let ralph_auth =
            ralph
                .and_then(|r| r.current().ok().flatten())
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
        let agent_state = session.agent().state();
        let active_ctx_pct = self.compute_active_context_percent(session);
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
        let audit_summary = audit_rec
            .map(AuditResultRecord::compact_summary)
            .unwrap_or_default();

        ClassificationInput {
            trigger: trigger.as_str().to_owned(),
            user_message: user_message.to_owned(),
            has_active_task: !st.original_objective.is_empty()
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
                agent_state.model.provider,
                agent_state.model.id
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
            has_pending_background_checks: bg_pending,
            waiting_on_external_process: bg_pending,
            provider_unavailable: false,
            elapsed_minutes,
            audit_status: audit_status.clone(),
            open_audit_findings_count,
            blocking_audit_findings_count,
            suspected_audit_findings_count,
            audit_requires_hardening,
            audit_advisor_review_completed,
            audit_summary,
            explicit_user_constraints: st.explicit_constraints.clone(),
            state_version: format!(
                "t{}:p{}:r{}:f{}:u{}:a{}:b{}",
                st.task_id,
                st.phase.as_str(),
                ralph_cur.as_ref().map_or(0, |r| r.iteration),
                st.consecutive_failures,
                st.unproductive_turns,
                audit_status.as_deref().unwrap_or("none"),
                blocking_audit_findings_count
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
            confidence_kind: plan.confidence_kind.clone(),
            applied_threshold: plan.applied_threshold,
            decision_authority: plan.decision_authority,
            jev_recommendation_status: plan.jev_recommendation_status.clone(),
            policy_outcome: outcome.to_owned(),
            from_phase: st.phase.as_str().to_owned(),
            to_phase: plan.target_phase.as_str().to_owned(),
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
    format!(
        "Assisted Auto recommendation:\n\
         - Classification: {} (complexity L{}, risk {}, confidence {:.0}%)\n\
         - Profile: {}\n\
         - Phase: {}\n\
         - Ralph: {} | Context: {}\n\
         - Rationale: {}\n\
         Run `/auto approve` (or `/auto resume`) to apply, or `/auto reject` to keep your current setup.",
        plan.category.title(),
        plan.complexity,
        plan.risk.as_str(),
        plan.overall_confidence * 100.0,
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
        let (root, _catalog, session, advisor_rt, auto_rt) = build_fixture("tx-every-stage");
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
        let (root, _catalog, session, advisor_rt, auto_rt) = build_fixture("audit-isolation");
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
        let (root, _catalog, session, advisor_rt, auto_rt) = build_fixture("sum-budget-exhaust");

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
}
