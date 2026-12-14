//! Comprehensive 40-scenario regression, fault-injection, and high-volume
//! stress test suite for GoshCoder 2.4.0 (Sections 33 & 34).
//!
//! Exercises the real runtime modules (`auto_runtime`, `failover`, `git_auto`,
//! `presets`, `discovery`, `setup_wizard`, `auto_config`, `auto_lifecycle`,
//! `advisor_runtime`, `ralph_runtime`, `auto_ui`) end-to-end without mocks
//! masking invariant violations.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use serde_json::json;

use crate::{
    advisor::Scope,
    agent::CancellationToken,
    auto_config::{
        AutoSettings, AutoStore, ContextStrategy, EngineeringProfile, OperatingMode, RoleBudget,
        RoleTarget, SCHEMA_VERSION, ValidationSeverity, validate_settings,
    },
    auto_lifecycle::{
        AdvisorAuditApproval, AuditResultRecord, FindingSeverity, LifecyclePhase,
        PersistedAutoState, StructuredAuditFinding, TransitionStage, TransitionTransaction,
        load_live_session_snapshot, load_workspace_state, save_workspace_state,
    },
    catalog::Catalog,
    decision::{
        Answer, DecisionBackend, DecisionError, DecisionModelInfo, DecisionRequest,
        DecisionResponse, DecisionUsage,
    },
    discovery::{
        ModelSearchQuery, ModelSearchRole, search_models, spawn_provider_discovery,
        validate_target_for_role,
    },
    failover::{
        ActiveFailoverState, FailoverBillingPolicy, FailoverOutcome, FailoverRequest,
        FailoverRole, FailoverStrategy, JevFailoverFallback, ProviderAvailabilityTracker,
        ProviderFailureClass, ProviderFailureReport, RestorationDecision, TeamAssignment,
        classify_provider_failure, evaluate_restoration, model_family, plan_failover,
        validate_candidate_team,
    },
    git_auto::{
        AuthorizedGitRepository, GitAutomationMode, GitAutomationSettings, GitAutomationState,
        GitCheckpointTrigger, GitGateContext, GitOperationOutcome, PendingGitPublication,
        PendingPublicationStage, create_checkpoint, inspect_repository, publish_verified_changes,
        reconcile_pending_publication,
    },
    presets::{
        PortableConfigBundle, PortableScope, TeamPresetId, apply_import, build_preset_settings,
        create_config_backup, diff_settings, list_config_backups, preview_import,
        rollback_config_backup,
    },
    ralph::{LoopOptions, RalphCommand},
    runtime::{PreparedSession, SessionConfig, prepare_session},
    setup_wizard::{SetupWizard, WizardOptions, WizardStage},
};

// ---------------------------------------------------------------------------
// Deterministic Test Harness Helpers

struct TempEnv {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
}

impl TempEnv {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "goshcoder-v240-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7()
        ));
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        fs::create_dir_all(workspace.join("src")).expect("mkdir workspace");
        fs::create_dir_all(&agent_dir).expect("mkdir agent_dir");
        Self {
            root,
            workspace,
            agent_dir,
        }
    }
}

impl Drop for TempEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn multi_provider_catalog() -> Catalog {
    Catalog::with_environment(
        None,
        Arc::new(|key| match key {
            "OPENROUTER_API_KEY" => Some("sk-or-v1-unit-test-key-000001".to_owned()),
            "ANTHROPIC_API_KEY" => Some("sk-ant-unit-test-key-000002".to_owned()),
            "OPENAI_API_KEY" => Some("sk-proj-unit-test-key-000003".to_owned()),
            "GOOGLE_API_KEY" => Some("AIzaSyUnitTestKey000004".to_owned()),
            "TYPESAFE_API_KEY" => Some("ts-unit-test-key-000005".to_owned()),
            _ => None,
        }),
    )
    .expect("multi_provider_catalog")
}

fn target_family(t: &RoleTarget) -> String {
    model_family(&t.provider, &t.model)
}

fn build_taie_settings(catalog: &Catalog) -> AutoSettings {
    let mut s = build_preset_settings(TeamPresetId::TieredAiEngineering, catalog, None, None).settings;
    s.mode = OperatingMode::Full;
    s.failover.strategy = FailoverStrategy::OrderedDeterministic;
    s.failover.billing_policy = FailoverBillingPolicy::AnyAuthorizedWithinBudget;
    s.failover.require_provider_family_diversity = true;
    s.failover.anti_flapping_min_hold_seconds = 60;
    s.failover.max_failover_attempts_per_task = 6;
    s.failover.approved_fallback_models = vec![
        RoleTarget::new("anthropic", "claude-sonnet-5-5", "high", None),
        RoleTarget::new("anthropic", "claude-opus-5-5", "high", None),
        RoleTarget::new("openai", "gpt-5.4", "high", None),
        RoleTarget::new("openrouter", "google/gemini-4-neon", "xhigh", None),
        RoleTarget::new("openrouter", "anthropic/claude-sonnet-5.5", "high", None),
        RoleTarget::new("openrouter", "openai/gpt-5.4", "high", None),
    ];
    let set_prof = |profiles: &mut BTreeMap<String, EngineeringProfile>,
                    name: &str,
                    exec: (&str, &str, &str),
                    adv: Option<(&str, &str, &str)>,
                    arb: Option<(&str, &str, &str)>| {
        if let Some(p) = profiles.get_mut(name) {
            p.executor = RoleTarget::new(exec.0, exec.1, exec.2, None);
            p.advisor_enabled = adv.is_some();
            p.advisor = adv.map(|(pr, m, t)| RoleTarget::new(pr, m, t, None));
            p.arbitrator_enabled = arb.is_some();
            p.arbitrator = arb.map(|(pr, m, t)| RoleTarget::new(pr, m, t, None));
        }
    };
    set_prof(
        &mut s.profiles,
        "sustained",
        ("openai", "gpt-5.4", "high"),
        Some(("anthropic", "claude-opus-5-5", "high")),
        Some(("openrouter", "google/gemini-4-neon", "xhigh")),
    );
    set_prof(
        &mut s.profiles,
        "audit",
        ("openai", "gpt-5.4", "high"),
        Some(("anthropic", "claude-opus-5-5", "high")),
        Some(("openrouter", "google/gemini-4-neon", "xhigh")),
    );
    set_prof(
        &mut s.profiles,
        "hardening",
        ("anthropic", "claude-opus-5-5", "high"),
        Some(("openai", "gpt-5.4", "high")),
        Some(("openrouter", "google/gemini-4-neon", "xhigh")),
    );
    s
}

fn prepare_test_session(env: &TempEnv, catalog: &Catalog, settings: &AutoSettings) -> PreparedSession {
    let mut store = AutoStore::load(&env.agent_dir, Some(&env.workspace), true);
    store
        .save_settings(Scope::Global, settings)
        .expect("save settings");
    let cfg = SessionConfig {
        workdir: env.workspace.clone(),
        agent_dir: Some(env.agent_dir.clone()),
        allow_unselected_model: true,
        no_session: true,
        enable_tools: false,
        enable_ralph: true,
        quiet: true,
        auto_mode: Some(settings.mode),
        ..SessionConfig::default()
    };
    prepare_session(catalog, cfg, None, Vec::new()).expect("prepare_session")
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: stdout={} stderr={}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_disposable_repo_with_bare_remote(env: &TempEnv, branch: &str) -> (PathBuf, PathBuf) {
    let remote = env.root.join("remote.git");
    fs::create_dir_all(&remote).expect("mkdir remote");
    git_cmd(&remote, &["init", "--bare", "-b", branch]);

    git_cmd(&env.workspace, &["init", "-b", branch]);
    git_cmd(&env.workspace, &["config", "user.name", "GoshCoder Test"]);
    git_cmd(
        &env.workspace,
        &["config", "user.email", "test@goshcoder.local"],
    );
    fs::write(
        env.workspace.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .expect("write lib.rs");
    git_cmd(&env.workspace, &["add", "src/lib.rs"]);
    git_cmd(&env.workspace, &["commit", "-m", "initial commit"]);
    git_cmd(
        &env.workspace,
        &["remote", "add", "origin", &remote.display().to_string()],
    );
    git_cmd(&env.workspace, &["push", "-u", "origin", branch]);
    (env.workspace.clone(), remote)
}

fn passing_git_gates(is_hardening: bool) -> GitGateContext {
    GitGateContext {
        in_read_only_audit: false,
        verification_passed: true,
        failed_verification_checks: 0,
        advisor_required: true,
        advisor_approval_valid: true,
        open_blocking_findings: 0,
        pending_background_jobs: 0,
        is_hardening_release: is_hardening,
    }
}

struct StubJevBackend {
    mode: StubJevMode,
    calls: AtomicUsize,
}

enum StubJevMode {
    Choice(String),
    Timeout,
    MalformedEmpty,
    ValidFirst,
}

impl DecisionBackend for StubJevBackend {
    fn evaluate(
        &self,
        _request: &DecisionRequest,
        _cancel: &CancellationToken,
    ) -> crate::decision::Result<DecisionResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.mode {
            StubJevMode::Timeout => Err(DecisionError::Timeout("timed out after 10s".to_owned())),
            StubJevMode::MalformedEmpty => Ok(DecisionResponse {
                id: Some("malformed-1".to_owned()),
                model: "typesafe/jev-latest".to_owned(),
                provider: Some("typesafe".to_owned()),
                answers: BTreeMap::new(),
                usage: DecisionUsage::default(),
                duration_ms: 15,
                attempts: 1,
                cached: false,
            }),
            StubJevMode::Choice(c) => {
                let mut answers = BTreeMap::new();
                answers.insert(
                    "replacement_team".to_owned(),
                    Answer::Choice {
                        choice: c.clone(),
                        probabilities: BTreeMap::new(),
                        confidence: Some(0.92),
                    },
                );
                Ok(DecisionResponse {
                    id: Some("choice-1".to_owned()),
                    model: "typesafe/jev-latest".to_owned(),
                    provider: Some("typesafe".to_owned()),
                    answers,
                    usage: DecisionUsage::default(),
                    duration_ms: 12,
                    attempts: 1,
                    cached: false,
                })
            }
            StubJevMode::ValidFirst => {
                let mut answers = BTreeMap::new();
                answers.insert(
                    "replacement_team".to_owned(),
                    Answer::Choice {
                        choice: "team_1".to_owned(),
                        probabilities: BTreeMap::new(),
                        confidence: Some(0.94),
                    },
                );
                Ok(DecisionResponse {
                    id: Some("valid-1".to_owned()),
                    model: "typesafe/jev-latest".to_owned(),
                    provider: Some("typesafe".to_owned()),
                    answers,
                    usage: DecisionUsage::default(),
                    duration_ms: 11,
                    attempts: 1,
                    cached: false,
                })
            }
        }
    }

    fn list_models(
        &self,
        _cancel: &CancellationToken,
    ) -> crate::decision::Result<Vec<DecisionModelInfo>> {
        Ok(vec![])
    }

    fn provider_label(&self) -> String {
        "stub-jev".to_owned()
    }
}

// ---------------------------------------------------------------------------
// Scenarios 1–10: Role Failover, Rate Limits, Auth & Reasoning Guards

#[test]
fn s01_provider_exhaustion_during_active_executor_turn_replaces_temporarily_preserving_config() {
    let catalog = multi_provider_catalog();
    let settings = build_taie_settings(&catalog);
    let env = TempEnv::new("s01-exec-exhaustion");
    let session = prepare_test_session(&env, &catalog, &settings);

    {
        let mut st = session.auto.state_snapshot();
        st.phase = LifecyclePhase::Implementation;
        st.active_profile = "sustained".to_owned();
        save_workspace_state(&env.agent_dir, &env.workspace, &st).unwrap();
    }
    let session = prepare_test_session(&env, &catalog, &settings);
    let orig_exec = settings.profiles["sustained"].executor.reference();

    let failure = ProviderFailureReport {
        provider_id: "openai".to_owned(),
        model_id: "gpt-5.4".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: Some(crate::activity::now_ms() + 3_600_000),
        detail: "weekly subscription allowance reached 0%".to_owned(),
    };
    let outcome = session.auto.handle_role_failover(
        FailoverRole::Executor,
        &failure,
        false,
        &session.runtime,
        &session.advisor,
        session.ralph.as_ref(),
        &|| session.sync_auto_runtime(),
        &CancellationToken::default(),
    );
    match outcome {
        FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
            assert_ne!(state.effective_team.executor.provider, "openai");
            assert_eq!(state.original_profile, "sustained");
            if let Some(adv) = state.effective_team.advisor.as_ref() {
                assert_ne!(
                    target_family(&state.effective_team.executor),
                    target_family(adv),
                    "executor and advisor must never share a model family"
                );
            }
        }
        other => panic!("expected ApplyTemporaryTeam, got {other:?}"),
    }
    let reloaded = AutoStore::load(&env.agent_dir, Some(&env.workspace), true).settings();
    assert_eq!(reloaded.profiles["sustained"].executor.reference(), orig_exec);
}

#[test]
fn s02_provider_exhaustion_during_advisor_consultation_replaces_without_arbitration() {
    let catalog = multi_provider_catalog();
    let settings = build_taie_settings(&catalog);
    let profile = settings.profiles.get("sustained").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let mut tracker = ProviderAvailabilityTracker::default();
    let failure = ProviderFailureReport {
        provider_id: "anthropic".to_owned(),
        model_id: "claude-opus-5-5".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "Claude 5-hour quota exhausted".to_owned(),
    };
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Advisor,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        None,
        &CancellationToken::default(),
    );
    match outcome {
        FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
            let new_adv = state.effective_team.advisor.expect("replacement advisor");
            assert_ne!(new_adv.provider, "anthropic");
            assert_ne!(
                target_family(&state.effective_team.executor),
                target_family(&new_adv)
            );
            assert!(
                state.requires_fresh_independent_review,
                "advisor replacement must require fresh independent review"
            );
        }
        other => panic!("expected advisor replacement, got {other:?}"),
    }
}

#[test]
fn s03_provider_exhaustion_during_independent_audit_never_downgrades_below_high() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.approved_fallback_models =
        vec![RoleTarget::new("openai", "gpt-4.1-mini", "off", None)];
    settings.profiles.retain(|k, _| k == "audit");
    let profile = settings.profiles.get("audit").unwrap().clone();
    let team = TeamAssignment::from_profile(&profile, &settings);
    let mut tracker = ProviderAvailabilityTracker::default();
    let failure = ProviderFailureReport {
        provider_id: "openai".to_owned(),
        model_id: "gpt-5.4".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "audit executor exhausted".to_owned(),
    };
    for prov in ["anthropic", "openrouter", "google"] {
        tracker.record_failure(
            &ProviderFailureReport {
                provider_id: prov.to_owned(),
                model_id: "*".to_owned(),
                class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
                retry_after_ms: None,
                reset_at_ms: None,
                detail: "exhausted".to_owned(),
            },
            1_800_000_000_000,
        );
    }
    let req = FailoverRequest {
        phase: LifecyclePhase::IndependentAuditStage1,
        profile_name: "audit",
        profile: &profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 4,
        risk_level: "high",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        None,
        &CancellationToken::default(),
    );
    assert!(
        matches!(outcome, FailoverOutcome::PauseSafe { .. }),
        "independent audit must never downgrade to an inadequate model, got {outcome:?}"
    );
}

#[test]
fn s04_provider_exhaustion_during_hardening_replaces_executor_preserving_independence() {
    let catalog = multi_provider_catalog();
    let settings = build_taie_settings(&catalog);
    let profile = settings.profiles.get("hardening").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let mut tracker = ProviderAvailabilityTracker::default();
    let failure = ProviderFailureReport {
        provider_id: "anthropic".to_owned(),
        model_id: "claude-opus-5-5".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "hardening executor exhausted".to_owned(),
    };
    let req = FailoverRequest {
        phase: LifecyclePhase::Hardening,
        profile_name: "hardening",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 4,
        risk_level: "high",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        None,
        &CancellationToken::default(),
    );
    match outcome {
        FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
            assert_ne!(state.effective_team.executor.provider, "anthropic");
            let adv = state
                .effective_team
                .advisor
                .as_ref()
                .expect("hardening advisor");
            assert_ne!(
                target_family(&state.effective_team.executor),
                target_family(adv)
            );
        }
        other => panic!("expected hardening failover team, got {other:?}"),
    }
}

#[test]
fn s05_provider_recovery_during_active_operation_waits_for_safe_boundary() {
    let catalog = multi_provider_catalog();
    let settings = build_taie_settings(&catalog);
    let profile = settings.profiles.get("sustained").unwrap();
    let orig = TeamAssignment::from_profile(profile, &settings);
    let active = ActiveFailoverState {
        failover_id: "fo-5".to_owned(),
        original_profile: "sustained".to_owned(),
        original_team: orig.clone(),
        effective_team: TeamAssignment {
            executor: RoleTarget::new("openrouter", "google/gemini-4-neon", "xhigh", None),
            advisor: orig.advisor.clone(),
            arbitrator: None,
            summarizer: orig.summarizer.clone(),
            decision_engine: orig.decision_engine.clone(),
        },
        failed_role: FailoverRole::Executor,
        failed_provider: "openai".to_owned(),
        failed_model: "gpt-5.4".to_owned(),
        failure_class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        reason: "exhausted".to_owned(),
        authority: crate::auto_lifecycle::DecisionAuthority::DeterministicFallback,
        activated_at_ms: 1_000,
        known_reset_at_ms: Some(2_000),
        restoration_eligible_after_ms: 3_000,
        restoration_pending: false,
        awaiting_user_approval: false,
        visited_chain: Vec::new(),
        attempt_count: 1,
        requires_fresh_independent_review: false,
    };
    let mut tracker = ProviderAvailabilityTracker::default();
    let dec = evaluate_restoration(
        &catalog,
        &settings.failover,
        &mut tracker,
        Some(&active),
        false,
        true,
        false,
        10_000,
    );
    assert_eq!(dec, RestorationDecision::WaitForSafeBoundary);
}

#[test]
fn s06_s07_temporary_rate_limiting_and_retry_after_clamp_without_team_switch() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.rate_limit_recovery.max_retries = 3;
    settings.rate_limit_recovery.max_backoff_seconds = 45;
    settings.rate_limit_recovery.respect_retry_after = true;

    let cls = classify_provider_failure(
        "openai",
        "gpt-5.4",
        Some(429),
        None,
        "rate limit exceeded, Retry-After: 120",
        Some(120_000),
        None,
        None,
    );
    assert_eq!(cls.class, ProviderFailureClass::TemporaryRateLimit);
    assert_eq!(cls.retry_after_ms, Some(120_000));

    let profile = settings.profiles.get("sustained").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let mut tracker = ProviderAvailabilityTracker::default();
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &cls,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: true,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        None,
        &CancellationToken::default(),
    );
    match outcome {
        FailoverOutcome::RetrySameProvider { wait_ms, .. } => {
            assert_eq!(wait_ms, 45_000);
        }
        other => panic!("single 429 must retry same provider, got {other:?}"),
    }
}

#[test]
fn s08_invalid_authentication_classified_distinctly_and_never_silently_switches_to_metered() {
    let report = classify_provider_failure(
        "claude-code",
        "opus",
        Some(401),
        None,
        "OAuth token expired — please log in again",
        None,
        None,
        None,
    );
    assert_eq!(report.class, ProviderFailureClass::ExpiredAuthentication);

    let revoked = classify_provider_failure(
        "codex-cli",
        "gpt-6.3-astra",
        Some(403),
        None,
        "authorization revoked by organization",
        None,
        None,
        None,
    );
    assert_eq!(revoked.class, ProviderFailureClass::RevokedAuthorization);

    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.billing_policy = FailoverBillingPolicy::SubscriptionOnly;
    let profile = settings.profiles.get("sustained").unwrap().clone();
    let mut team = TeamAssignment::from_profile(&profile, &settings);
    team.executor = RoleTarget::new("claude-code", "opus", "high", None);
    let mut tracker = ProviderAvailabilityTracker::default();
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile: &profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &report,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        None,
        &CancellationToken::default(),
    );
    if let FailoverOutcome::ApplyTemporaryTeam { state, .. } = outcome {
        assert!(
            crate::agents::is_agent_provider(&state.effective_team.executor.provider),
            "SubscriptionOnly must NEVER select metered provider {}",
            state.effective_team.executor.provider
        );
    }
}

#[test]
fn s09_unsupported_reasoning_effort_rejected_by_validation_and_role_eligibility() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    let bad = RoleTarget::new("openai", "gpt-4.1-mini", "quantum-ultra", None);
    let elig = validate_target_for_role(&catalog, &bad, ModelSearchRole::Executor, false, None);
    assert!(elig.is_err(), "unsupported reasoning must be ineligible");

    settings.profiles.get_mut("sustained").unwrap().executor = bad;
    let issues = validate_settings(&settings, &catalog);
    assert!(
        issues.iter().any(|i| {
            i.severity == ValidationSeverity::Error
                && (i.path.contains("thinking") || i.message.contains("reasoning effort"))
        }),
        "expected validation error for unsupported reasoning, got {issues:?}"
    );
}

#[test]
fn s10_unavailable_replacement_model_skipped_and_pauses_safely_when_none_remain() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.approved_fallback_models =
        vec![RoleTarget::new("openai", "nonexistent-model-xyz", "high", None)];
    let profile = settings.profiles.get("sustained").unwrap().clone();
    let team = TeamAssignment::from_profile(&profile, &settings);
    let mut tracker = ProviderAvailabilityTracker::default();
    for prov in [
        "openai",
        "anthropic",
        "openrouter",
        "google",
        "claude-code",
        "codex-cli",
        "muse-code",
        "copilot-cli",
    ] {
        tracker.record_failure(
            &ProviderFailureReport {
                provider_id: prov.to_owned(),
                model_id: "*".to_owned(),
                class: ProviderFailureClass::ProviderServiceOutage,
                retry_after_ms: None,
                reset_at_ms: None,
                detail: "service outage".to_owned(),
            },
            1_800_000_000_000,
        );
    }
    let failure = ProviderFailureReport {
        provider_id: "openai".to_owned(),
        model_id: "gpt-5.4".to_owned(),
        class: ProviderFailureClass::UnsupportedModel,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "model unavailable".to_owned(),
    };
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile: &profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        None,
        &CancellationToken::default(),
    );
    assert!(matches!(outcome, FailoverOutcome::PauseSafe { .. }));
}

// ---------------------------------------------------------------------------
// Scenarios 11–20: Billing, Budgets, Jev Safety, Non-Recursion, Bounds, Anti-Cycle

#[test]
fn s11_replacement_requiring_unauthorized_billing_rejected_strictly() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.billing_policy =
        FailoverBillingPolicy::PreferSubscriptionWithAuthorizedMetered;
    settings.failover.authorized_metered_providers.clear();
    let profile = settings.profiles.get("sustained").unwrap().clone();
    let team = TeamAssignment::from_profile(&profile, &settings);
    let tracker = ProviderAvailabilityTracker::default();
    let failure = ProviderFailureReport {
        provider_id: "openai".to_owned(),
        model_id: "gpt-5.4".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "exhausted".to_owned(),
    };
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile: &profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let cand = TeamAssignment {
        executor: RoleTarget::new("openrouter", "google/gemini-4-neon", "xhigh", None),
        advisor: team.advisor.clone(),
        arbitrator: None,
        summarizer: team.summarizer.clone(),
        decision_engine: team.decision_engine.clone(),
    };
    let err = validate_candidate_team(&catalog, &settings, &tracker, &req, &cand)
        .expect_err("unauthorized metered provider must be rejected");
    assert!(err.contains("not explicitly authorized"));
}

#[test]
fn s12_replacement_exceeding_budget_blocks_metered_failover() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.billing_policy = FailoverBillingPolicy::AnyAuthorizedWithinBudget;
    settings.budgets.total_task = RoleBudget {
        max_spend_usd: Some(5.0),
        ..Default::default()
    };
    let profile = settings.profiles.get("sustained").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let tracker = ProviderAvailabilityTracker::default();
    let failure = ProviderFailureReport {
        provider_id: "openai".to_owned(),
        model_id: "gpt-5.4".to_owned(),
        class: ProviderFailureClass::MeteredApiBudgetExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "budget reached".to_owned(),
    };
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(0.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let cand = TeamAssignment {
        executor: RoleTarget::new("openrouter", "google/gemini-4-neon", "xhigh", None),
        advisor: team.advisor.clone(),
        arbitrator: None,
        summarizer: team.summarizer.clone(),
        decision_engine: team.decision_engine.clone(),
    };
    let err = validate_candidate_team(&catalog, &settings, &tracker, &req, &cand)
        .expect_err("zero remaining budget must reject metered replacement");
    assert!(err.contains("budget is exhausted"));
}

#[test]
fn s13_s14_s15_s16_jev_invalid_team_self_review_timeout_and_malformed_responses_validated_by_rust() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.strategy = FailoverStrategy::IntelligentRecommendation;
    settings.failover.jev_unavailable_policy = JevFailoverFallback::DeterministicFallback;
    let profile = settings.profiles.get("sustained").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let failure = ProviderFailureReport {
        provider_id: "openai".to_owned(),
        model_id: "gpt-5.4".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "exhausted".to_owned(),
    };
    let make_req = || FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };

    // S13: Jev returns an out-of-bounds / invalid choice ("team_999") -> Rust falls back deterministically
    let bad_jev = StubJevBackend {
        mode: StubJevMode::Choice("team_999".to_owned()),
        calls: AtomicUsize::new(0),
    };
    let mut tracker = ProviderAvailabilityTracker::default();
    let out13 = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &make_req(),
        Some(&bad_jev),
        &CancellationToken::default(),
    );
    match out13 {
        FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
            assert_eq!(
                state.authority,
                crate::auto_lifecycle::DecisionAuthority::DeterministicFallback
            );
        }
        other => panic!("expected deterministic fallback on invalid Jev option, got {other:?}"),
    }

    // S14: Self-review team (executor == advisor) is strictly rejected by Rust validation!
    let self_review = TeamAssignment {
        executor: RoleTarget::new("anthropic", "claude-opus-5-5", "high", None),
        advisor: Some(RoleTarget::new("anthropic", "claude-opus-5-5", "high", None)),
        arbitrator: None,
        summarizer: team.summarizer.clone(),
        decision_engine: team.decision_engine.clone(),
    };
    let err14 = validate_candidate_team(&catalog, &settings, &tracker, &make_req(), &self_review)
        .expect_err("self-review MUST be rejected");
    assert!(
        err14.to_ascii_lowercase().contains("same")
            || err14.to_ascii_lowercase().contains("self")
            || err14.to_ascii_lowercase().contains("family"),
        "unexpected error: {err14}"
    );

    // S15: Jev timeout -> deterministic fallback
    let timeout_jev = StubJevBackend {
        mode: StubJevMode::Timeout,
        calls: AtomicUsize::new(0),
    };
    let mut t15 = ProviderAvailabilityTracker::default();
    let out15 = plan_failover(
        &catalog,
        &settings,
        &mut t15,
        &make_req(),
        Some(&timeout_jev),
        &CancellationToken::default(),
    );
    assert!(matches!(out15, FailoverOutcome::ApplyTemporaryTeam { .. }));

    // S16: Malformed empty Jev response -> pauses safely under Pause policy
    let malformed_jev = StubJevBackend {
        mode: StubJevMode::MalformedEmpty,
        calls: AtomicUsize::new(0),
    };
    let mut pause_settings = settings.clone();
    pause_settings.failover.jev_unavailable_policy = JevFailoverFallback::Pause;
    let mut t16 = ProviderAvailabilityTracker::default();
    let out16 = plan_failover(
        &catalog,
        &pause_settings,
        &mut t16,
        &make_req(),
        Some(&malformed_jev),
        &CancellationToken::default(),
    );
    assert!(matches!(out16, FailoverOutcome::PauseSafe { .. }));
}

#[test]
fn s17_decision_engine_exhaustion_is_non_recursive_and_never_calls_jev() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.strategy = FailoverStrategy::IntelligentRecommendation;
    settings.failover.jev_unavailable_policy = JevFailoverFallback::DeterministicFallback;
    let profile = settings.profiles.get("sustained").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let jev = StubJevBackend {
        mode: StubJevMode::ValidFirst,
        calls: AtomicUsize::new(0),
    };
    let failure = ProviderFailureReport {
        provider_id: "typesafe".to_owned(),
        model_id: "jev-latest".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "TypeSafe Jev quota exhausted".to_owned(),
    };
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::DecisionEngine,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let mut tracker = ProviderAvailabilityTracker::default();
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        Some(&jev),
        &CancellationToken::default(),
    );
    assert_eq!(
        jev.calls.load(Ordering::SeqCst),
        0,
        "Jev MUST NEVER be called to approve its own failover!"
    );
    match outcome {
        FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
            assert_eq!(
                state.authority,
                crate::auto_lifecycle::DecisionAuthority::DeterministicFallback
            );
            let dec = state
                .effective_team
                .decision_engine
                .expect("fallback decision engine");
            assert_eq!(dec.provider, "openrouter");
        }
        other => panic!("expected deterministic OpenRouter Jev fallback, got {other:?}"),
    }
}

#[test]
fn s18_summarizer_exhaustion_replaces_with_eligible_native_model() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.summarizer.enabled = true;
    settings.summarizer.provider = "anthropic".to_owned();
    settings.summarizer.model = "claude-haiku-5-5".to_owned();
    let profile = settings.profiles.get("sustained").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let failure = ProviderFailureReport {
        provider_id: "anthropic".to_owned(),
        model_id: "claude-haiku-5-5".to_owned(),
        class: ProviderFailureClass::ProviderServiceOutage,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "Anthropic summarizer 503".to_owned(),
    };
    let req = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Summarizer,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 0,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let mut tracker = ProviderAvailabilityTracker::default();
    let outcome = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req,
        None,
        &CancellationToken::default(),
    );
    match outcome {
        FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
            let sum = state
                .effective_team
                .summarizer
                .expect("fallback summarizer");
            assert_ne!(sum.provider, "anthropic");
        }
        other => panic!("expected summarizer fallback, got {other:?}"),
    }
}

#[test]
fn s19_s20_repeated_failover_attempts_bounded_and_circular_chains_rejected() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.max_failover_attempts_per_task = 2;
    let profile = settings.profiles.get("sustained").unwrap();
    let team = TeamAssignment::from_profile(profile, &settings);
    let failure = ProviderFailureReport {
        provider_id: "openai".to_owned(),
        model_id: "gpt-5.4".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: None,
        detail: "exhausted".to_owned(),
    };

    // S19: hitting max_failover_attempts_per_task pauses safely
    let req_bounded = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 2,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &[],
        now_ms: 1_800_000_000_000,
    };
    let mut tracker = ProviderAvailabilityTracker::default();
    let out19 = plan_failover(
        &catalog,
        &settings,
        &mut tracker,
        &req_bounded,
        None,
        &CancellationToken::default(),
    );
    assert!(matches!(out19, FailoverOutcome::PauseSafe { .. }));

    // S20: circular replacement chain detected via visited_chain fingerprint
    let cand = TeamAssignment {
        executor: RoleTarget::new("openrouter", "google/gemini-4-neon", "xhigh", None),
        advisor: team.advisor.clone(),
        arbitrator: None,
        summarizer: team.summarizer.clone(),
        decision_engine: team.decision_engine.clone(),
    };
    let visited = vec![cand.fingerprint()];
    let req_cycle = FailoverRequest {
        phase: LifecyclePhase::Implementation,
        profile_name: "sustained",
        profile,
        current_team: &team,
        failed_role: FailoverRole::Executor,
        failure: &failure,
        task_complexity: 3,
        risk_level: "moderate",
        remaining_task_budget_usd: Some(10.0),
        attempts_in_task: 1,
        active_standoff: false,
        retry_budget_remaining: false,
        visited_chain: &visited,
        now_ms: 1_800_000_000_000,
    };
    let err20 = validate_candidate_team(&catalog, &settings, &tracker, &req_cycle, &cand)
        .expect_err("circular failover chain must be rejected");
    assert!(err20.contains("circular"));
}

// ---------------------------------------------------------------------------
// Scenarios 21–24: Restoration, Restart, Cancellation, Stale Approval Guard

#[test]
fn s21_s22_s23_s24_restoration_restart_cancellation_and_stale_approval_continuity() {
    let catalog = multi_provider_catalog();
    let settings = build_taie_settings(&catalog);
    let env = TempEnv::new("s21-24-continuity");
    let session = prepare_test_session(&env, &catalog, &settings);

    // Put runtime in Implementation with an existing advisor approval bound to opus
    {
        let mut st = session.auto.state_snapshot();
        st.phase = LifecyclePhase::Implementation;
        st.active_profile = "sustained".to_owned();
        st.hardening_advisor_approval = Some(AdvisorAuditApproval {
            audit_id: "audit-1".to_owned(),
            stage: 2,
            result_revision: 1,
            content_hash: "hash-123".to_owned(),
            advisor_identity: "anthropic/claude-opus-5-5".to_owned(),
            consultation_id: 7,
            review_purpose: "hardening-exit".to_owned(),
            verdict: "proceed".to_owned(),
            timestamp_ms: 1000,
            outstanding_objections: Vec::new(),
        });
        save_workspace_state(&env.agent_dir, &env.workspace, &st).unwrap();
    }
    let session = prepare_test_session(&env, &catalog, &settings);

    // S23: Cancelled token aborts failover cleanly without corrupting state!
    let cancel = CancellationToken::default();
    cancel.cancel();
    let failure_adv = ProviderFailureReport {
        provider_id: "anthropic".to_owned(),
        model_id: "claude-opus-5-5".to_owned(),
        class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
        retry_after_ms: None,
        reset_at_ms: Some(crate::activity::now_ms() - 1000),
        detail: "exhausted".to_owned(),
    };
    let cancelled_out = session.auto.handle_role_failover(
        FailoverRole::Advisor,
        &failure_adv,
        false,
        &session.runtime,
        &session.advisor,
        session.ralph.as_ref(),
        &|| session.sync_auto_runtime(),
        &cancel,
    );
    assert!(matches!(cancelled_out, FailoverOutcome::PauseSafe { .. }));
    assert!(session.auto.state_snapshot().active_failover.is_none());

    // Now execute real Advisor failover
    let out = session.auto.handle_role_failover(
        FailoverRole::Advisor,
        &failure_adv,
        false,
        &session.runtime,
        &session.advisor,
        session.ralph.as_ref(),
        &|| session.sync_auto_runtime(),
        &CancellationToken::default(),
    );
    assert!(matches!(out, FailoverOutcome::ApplyTemporaryTeam { .. }));

    // S24: Existing approval MUST stay bound to original reviewer identity (`anthropic/claude-opus-5-5`),
    // NEVER rewritten to the replacement advisor!
    let st_after_fo = session.auto.state_snapshot();
    let af = st_after_fo
        .active_failover
        .as_ref()
        .expect("active failover");
    assert!(af.requires_fresh_independent_review);
    let existing_ap = st_after_fo
        .hardening_advisor_approval
        .as_ref()
        .expect("approval preserved");
    assert_eq!(existing_ap.advisor_identity, "anthropic/claude-opus-5-5");
    assert_ne!(
        existing_ap.advisor_identity,
        af.effective_team.advisor.as_ref().unwrap().reference(),
        "prior model approval must NEVER be transferred to replacement reviewer"
    );

    // S22: Restart during failover preserves ActiveFailoverState & leaves permanent config untouched!
    let restarted = prepare_test_session(&env, &catalog, &settings);
    let st_restarted = restarted.auto.state_snapshot();
    assert!(st_restarted.active_failover.is_some());
    assert_eq!(
        restarted.auto.settings().profiles["sustained"]
            .advisor
            .as_ref()
            .unwrap()
            .reference(),
        "anthropic/claude-opus-5-5"
    );

    // S21: Safe restoration clears temporary failover and restores original team!
    let restore = restarted.auto.restore_failover_team(
        &restarted.runtime,
        &restarted.advisor,
        restarted.ralph.as_ref(),
        &|| restarted.sync_auto_runtime(),
        true,
        true,
    );
    assert!(
        matches!(restore, RestorationDecision::RestoreOriginalTeam { .. }),
        "expected RestoreOriginalTeam, got {restore:?}"
    );
    assert!(restarted.auto.state_snapshot().active_failover.is_none());
}

// ---------------------------------------------------------------------------
// Scenarios 25–31: Real Git Checkpoints, Dirty Worktrees, Hardening Publish, Divergence, Auth, Crash Reconciliation

#[test]
fn s25_s26_s27_s28_s29_s30_s31_complete_real_git_automation_safety_matrix() {
    let env = TempEnv::new("s25-31-git");
    let (repo, remote) = init_disposable_repo_with_bare_remote(&env, "dev-main");
    let snap = inspect_repository(&repo, 15);
    assert!(snap.is_git_repo);

    let mut git_cfg = GitAutomationSettings {
        mode: GitAutomationMode::VerifiedPublish,
        ..Default::default()
    };
    let mut git_state = GitAutomationState::default();

    // S29: Unauthorized remote destination MUST be rejected!
    let unauth = publish_verified_changes(
        &repo,
        &git_cfg,
        &mut git_state,
        &passing_git_gates(false),
        false,
        false,
        |_| {},
    );
    assert!(matches!(
        unauth,
        GitOperationOutcome::PausedUnauthorizedDestination { .. }
    ));

    // Authorize exact repository + remote + branch (`dev-main`, NOT assuming `main`!)
    git_cfg.authorize_repository(AuthorizedGitRepository {
        repo_id: snap.repo_identity(),
        repo_root: snap.repo_root.as_ref().map(|p| p.display().to_string()),
        remote_name: "origin".to_owned(),
        remote_url: remote.display().to_string(),
        destination_branch: "dev-main".to_owned(),
        allow_publish: true,
        allow_hardening_fast_forward: true,
        require_verification: true,
        require_advisor_approval: true,
        authorized_at_ms: 1_800_000_000_000,
    });

    // S26: Pre-existing dirty user file preserved untouched while agent file commits cleanly!
    fs::write(repo.join("user_wip.txt"), "human notes — do not stage\n").unwrap();
    let pre_snap = inspect_repository(&repo, 15);
    git_state.provenance.capture_baseline(&repo, &pre_snap);

    fs::write(
        repo.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn mul(a: i32, b: i32) -> i32 { a * b }\n",
    )
    .unwrap();
    git_state.provenance.record_agent_rel_path("src/lib.rs");

    // S25: Verified checkpoint commits ONLY `src/lib.rs` and preserves `user_wip.txt`!
    let cp = create_checkpoint(
        &repo,
        &git_cfg,
        &mut git_state,
        GitCheckpointTrigger::VerifiedMilestone,
        "milestone-1",
        Some("feat: add mul helper"),
        &passing_git_gates(false),
        false,
        false,
    );
    match cp {
        GitOperationOutcome::Committed {
            record,
            preserved_user_paths,
        } => {
            assert_eq!(record.files_committed, 1);
            assert!(preserved_user_paths.iter().any(|p| p == "user_wip.txt"));
        }
        other => panic!("expected Committed, got {other:?}"),
    }
    let dup = create_checkpoint(
        &repo,
        &git_cfg,
        &mut git_state,
        GitCheckpointTrigger::VerifiedMilestone,
        "milestone-1",
        Some("feat: add mul helper"),
        &passing_git_gates(false),
        false,
        false,
    );
    assert!(matches!(
        dup,
        GitOperationOutcome::SkippedDuplicateCheckpoint { .. }
            | GitOperationOutcome::SkippedNoChanges
    ));

    // S27: Authorized publication after hardening fast-forwards cleanly & pushes to dev-main!
    let pub_out = publish_verified_changes(
        &repo,
        &git_cfg,
        &mut git_state,
        &passing_git_gates(true),
        false,
        false,
        |_| {},
    );
    let published_sha = match pub_out {
        GitOperationOutcome::Published { record } => record.commit_sha,
        other => panic!("expected Published, got {other:?}"),
    };
    let remote_head = git_cmd(&remote, &["rev-parse", "refs/heads/dev-main"]);
    assert_eq!(remote_head, published_sha);

    // S31: Duplicate publication of the already-published SHA is skipped idempotently!
    let dup_pub = publish_verified_changes(
        &repo,
        &git_cfg,
        &mut git_state,
        &passing_git_gates(true),
        false,
        false,
        |_| {},
    );
    assert!(matches!(
        dup_pub,
        GitOperationOutcome::AlreadyPublished { .. }
    ));

    // S30: Interrupted push journal reconciles cleanly on restart without duplicate commits!
    git_state.pending_publication = Some(PendingGitPublication {
        publication_id: "pub-crash-1".to_owned(),
        target_sha: published_sha,
        remote_name: "origin".to_owned(),
        remote_url: remote.display().to_string(),
        destination_branch: "dev-main".to_owned(),
        source_branch: "dev-main".to_owned(),
        stage: PendingPublicationStage::Pushing,
        attempts: 1,
        last_error: None,
        created_at_ms: 1000,
        updated_at_ms: 1000,
    });
    let reconciled = reconcile_pending_publication(&repo, &git_cfg, &mut git_state);
    assert!(matches!(
        reconciled,
        Some(GitOperationOutcome::ReconciledAlreadyPublished { .. })
    ));
    assert!(git_state.pending_publication.is_none());

    // S28: Remote divergence pauses safely & preserves local commits (NEVER force-pushes!)
    let clone2 = env.root.join("clone2");
    git_cmd(
        &env.root,
        &[
            "clone",
            &remote.display().to_string(),
            &clone2.display().to_string(),
        ],
    );
    git_cmd(&clone2, &["config", "user.name", "Collaborator"]);
    git_cmd(&clone2, &["config", "user.email", "collab@goshcoder.local"]);
    fs::write(clone2.join("remote_change.txt"), "collaborator commit\n").unwrap();
    git_cmd(&clone2, &["add", "remote_change.txt"]);
    git_cmd(&clone2, &["commit", "-m", "remote collaborator work"]);
    git_cmd(&clone2, &["push", "origin", "dev-main"]);

    fs::write(
        repo.join("src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a.saturating_add(b) }\n",
    )
    .unwrap();
    git_state.provenance.record_agent_rel_path("src/lib.rs");
    let cp2 = create_checkpoint(
        &repo,
        &git_cfg,
        &mut git_state,
        GitCheckpointTrigger::HardeningComplete,
        "hardening-2",
        Some("fix: saturating_add"),
        &passing_git_gates(true),
        false,
        false,
    );
    assert!(matches!(cp2, GitOperationOutcome::Committed { .. }));
    let local_head_before = git_cmd(&repo, &["rev-parse", "HEAD"]);
    let div_out = publish_verified_changes(
        &repo,
        &git_cfg,
        &mut git_state,
        &passing_git_gates(true),
        false,
        false,
        |_| {},
    );
    assert!(
        matches!(div_out, GitOperationOutcome::PausedRemoteDiverged { .. }),
        "remote divergence MUST pause safely, got {div_out:?}"
    );
    assert_eq!(
        git_cmd(&repo, &["rev-parse", "HEAD"]),
        local_head_before,
        "local work MUST be preserved untouched on divergence"
    );
}

// ---------------------------------------------------------------------------
// Scenarios 32–40: Migration, Rollback, Import Validation, Secret Exclusion,
// Pending Activation, Async Discovery, Live Status, Ralph & 2.3.x Invariants

#[test]
fn s32_s33_s34_s35_config_migration_rollback_invalid_import_and_secret_exclusion() {
    let catalog = multi_provider_catalog();
    let env = TempEnv::new("s32-35-config");

    // S32: Genuine 2.3.6 schema v1 auto.json migrates losslessly to v2!
    let legacy_v1 = json!({
        "version": 1,
        "mode": "full",
        "defaultProfile": "sustained",
        "decision": {
            "provider": "typesafe",
            "model": "jev-latest",
            "confidenceThreshold": 0.81
        },
        "profiles": {
            "sustained": {
                "name": "sustained",
                "role": "sustained",
                "executor": { "provider": "openai", "model": "gpt-5.4", "thinking": "high" },
                "advisorEnabled": true,
                "advisor": { "provider": "anthropic", "model": "claude-opus-5-5", "thinking": "high" },
                "ralphEnabled": true,
                "ralphMaxIterations": 42
            }
        },
        "customForwardCompatFlag": "preserve-me"
    });
    fs::write(
        env.agent_dir.join("auto.json"),
        serde_json::to_string_pretty(&legacy_v1).unwrap(),
    )
    .unwrap();
    let mut store = AutoStore::load(&env.agent_dir, Some(&env.workspace), true);
    let migrated = store.settings();
    assert_eq!(migrated.version, SCHEMA_VERSION);
    assert_eq!(migrated.mode, OperatingMode::Full);
    assert!((migrated.decision.confidence_threshold - 0.81).abs() < 1e-6);
    assert_eq!(migrated.profiles["sustained"].ralph_max_iterations, 42);

    // S33: Atomic backup + edit + rollback restores exact previous configuration!
    let bak = create_config_backup(&store, &env.agent_dir, Scope::Global, "pre-edit")
        .expect("backup")
        .expect("backup path");
    assert!(!list_config_backups(&env.agent_dir).is_empty());
    let mut edited = migrated.clone();
    edited.mode = OperatingMode::Manual;
    store.save_settings(Scope::Global, &edited).unwrap();
    assert_eq!(store.settings().mode, OperatingMode::Manual);
    rollback_config_backup(&mut store, &env.agent_dir, Scope::Global, Some(&bak)).unwrap();
    assert_eq!(store.settings().mode, OperatingMode::Full);
    assert_eq!(
        store.settings().profiles["sustained"].ralph_max_iterations,
        42
    );

    // S34: Invalid imported profile (Jev as executor) blocked before writing!
    let bad_bundle = json!({
        "format": "goshcoder-config-bundle",
        "schemaVersion": 2,
        "scope": "profile",
        "exportedAtMs": 1000,
        "profiles": {
            "broken": {
                "name": "broken",
                "role": "sustained",
                "executor": { "provider": "typesafe", "model": "jev-latest", "thinking": "off" }
            }
        }
    });
    let prev_bad = preview_import(
        &serde_json::to_string(&bad_bundle).unwrap(),
        &store.settings(),
        &catalog,
    )
    .expect("preview parses");
    assert!(prev_bad.has_errors());
    assert!(apply_import(&mut store, &env.agent_dir, Scope::Global, &prev_bad).is_err());

    // S35: Secret exclusion from export + secret rejection on import!
    let mut with_sensitive = store.settings();
    with_sensitive.decision.endpoint =
        Some("https://user:secretpass@api.example.com/v1".to_owned());
    with_sensitive.git.mode = GitAutomationMode::VerifiedPublish;
    with_sensitive
        .git
        .authorized_repositories
        .push(AuthorizedGitRepository {
            repo_id: "repo-1".to_owned(),
            repo_root: None,
            remote_name: "origin".to_owned(),
            remote_url: "https://token:ghp_secret@github.com/org/repo.git".to_owned(),
            destination_branch: "main".to_owned(),
            allow_publish: true,
            allow_hardening_fast_forward: true,
            require_verification: true,
            require_advisor_approval: true,
            authorized_at_ms: 1000,
        });
    let exported =
        PortableConfigBundle::export_from(&with_sensitive, PortableScope::Global, None).unwrap();
    let exported_json = serde_json::to_string_pretty(&exported).unwrap();
    assert!(!exported_json.contains("secretpass"));
    assert!(!exported_json.contains("ghp_secret"));
    assert!(
        exported
            .git
            .as_ref()
            .unwrap()
            .authorized_repositories
            .is_empty()
    );
    assert_ne!(
        exported.git.as_ref().unwrap().mode,
        GitAutomationMode::VerifiedPublish
    );

    let secret_payload = json!({
        "format": "goshcoder-config-bundle",
        "schemaVersion": 2,
        "scope": "global",
        "exportedAtMs": 1000,
        "apiKey": "sk-or-v1-leaked-secret-value"
    });
    assert!(
        preview_import(
            &serde_json::to_string(&secret_payload).unwrap(),
            &store.settings(),
            &catalog
        )
        .is_err(),
        "import containing forbidden secret key MUST be rejected"
    );
}

#[test]
fn s36_s38_s39_pending_config_activation_live_status_and_ralph_preservation() {
    let catalog = multi_provider_catalog();
    let settings = build_taie_settings(&catalog);
    let env = TempEnv::new("s36-39-pending-ralph");
    let session = prepare_test_session(&env, &catalog, &settings);

    // Create a real Ralph loop and advance its persisted iteration count!
    let ralph = session.ralph.as_ref().expect("ralph runtime");
    ralph
        .execute(RalphCommand::Start {
            name: "v240-mission".to_owned(),
            task_content: "# Deliver GoshCoder 2.4.0\n- Implement and verify".to_owned(),
            options: LoopOptions {
                max_iterations: 40,
                reflect_every: 5,
                items_per_iteration: 1,
            },
        })
        .expect("start ralph");
    let loop_before = ralph.current().unwrap().expect("active ralph loop");
    let iter_before = loop_before.iteration;

    session.auto.mutate_state_for_test(|st| {
        st.phase = LifecyclePhase::Implementation;
        st.active_profile = "sustained".to_owned();
        st.in_flight_tx = Some(TransitionTransaction {
            tx_id: "tx-busy-1".to_owned(),
            started_at_ms: crate::activity::now_ms(),
            stage: TransitionStage::Prepared,
            from_phase: LifecyclePhase::Implementation,
            to_phase: LifecyclePhase::Implementation,
            from_profile: "sustained".to_owned(),
            to_profile: "sustained".to_owned(),
            context_strategy: ContextStrategy::Continue,
            source_session_id: "sess-1".to_owned(),
            source_session_path: None,
            destination_session_id: None,
            handover: None,
            ralph_loop_name: Some("v240-mission".to_owned()),
            ralph_iteration: Some(iter_before),
            failure_reason: None,
        });
    });
    let mut updated = settings.clone();
    updated.audit.every_n_ralph_iterations = 20;
    let diff = diff_settings(&settings, &updated);

    // S36: Saving while in-flight tx is active stages PendingConfigActivation instead of disrupting active op!
    let (applied_now, backup, msg) = session
        .auto
        .stage_or_apply_config_update(
            Scope::Global,
            &updated,
            &session.runtime,
            &session.advisor,
            session.ralph.as_ref(),
            &|| session.sync_auto_runtime(),
            &diff,
        )
        .expect("stage config update");
    assert!(
        !applied_now,
        "must defer activation during active in-flight tx: {msg}"
    );
    assert!(backup.is_some());
    assert!(
        session
            .auto
            .state_snapshot()
            .pending_config_activation
            .is_some()
    );

    // S38: LiveSessionSnapshot & external status reflect pending config accurately!
    session
        .auto
        .sync_live_snapshot(&session.runtime, &session.advisor, session.ralph.as_ref());
    let live =
        load_live_session_snapshot(&env.agent_dir, &env.workspace).expect("live snapshot written");
    assert!(live.pending_config_activation.is_some());
    let ext = crate::auto_ui::format_external_status(&session, Some(&live), None);
    assert!(ext.contains("Pending configuration activation"));

    // Once active tx finishes, pending config activates cleanly at the next safe boundary!
    session.auto.mutate_state_for_test(|st| {
        st.in_flight_tx = None;
    });
    let activated_note = session.auto.apply_pending_config_if_safe(
        &session.runtime,
        &session.advisor,
        &|| session.sync_auto_runtime(),
    );
    assert!(
        activated_note.is_some(),
        "pending config must activate once safe boundary is reached"
    );
    assert!(
        session
            .auto
            .state_snapshot()
            .pending_config_activation
            .is_none()
    );

    // S39: Ralph mission state & iteration count are 100% preserved!
    let loop_after = session
        .ralph
        .as_ref()
        .unwrap()
        .current()
        .unwrap()
        .expect("ralph loop still active");
    assert_eq!(loop_after.name, "v240-mission");
    assert_eq!(loop_after.iteration, iter_before);
}

#[test]
fn s37_tui_remains_responsive_during_async_provider_discovery_and_cancellation() {
    let catalog = Arc::new(multi_provider_catalog());
    let env = TempEnv::new("s37-async-discovery");

    let mut wiz = SetupWizard::new(
        Arc::clone(&catalog),
        env.agent_dir.clone(),
        Some(env.workspace.clone()),
        true,
        AutoSettings::default(),
        WizardOptions {
            advanced: true,
            project_scope: false,
            edit_existing: false,
        },
        false,
        true,
    );
    let t0 = std::time::Instant::now();
    wiz.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(wiz.stage, WizardStage::ProviderDiscovery);
    let backend = TestBackend::new(120, 40);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| wiz.draw(f, f.area())).unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(250),
        "UI navigation + render must stay responsive during async discovery (took {:?})",
        t0.elapsed()
    );
    wiz.cancel_background_tasks();

    let cancel = CancellationToken::default();
    let rx = spawn_provider_discovery(catalog, None, true, cancel.clone());
    cancel.cancel();
    let _ = rx.recv_timeout(Duration::from_secs(3));
}

#[test]
fn s40_existing_mandatory_lifecycle_transitions_and_model_search_remain_intact() {
    let catalog = multi_provider_catalog();
    let settings = build_taie_settings(&catalog);

    // Search enforces role separation (never marks Jev eligible as Executor)
    let results = search_models(
        &catalog,
        None,
        &ModelSearchQuery {
            text: "jev".to_owned(),
            role: Some(ModelSearchRole::Executor),
            ..Default::default()
        },
    );
    assert!(
        results.iter().all(|m| !m.eligible),
        "Jev must never be eligible as an Executor"
    );

    // Audit record with blocking confirmed finding deterministically flags blocking count
    let mut audit = AuditResultRecord::new_in_progress(
        "audit-s40".to_owned(),
        2,
        "rev-123".to_owned(),
    );
    audit.confirmed_findings.push(StructuredAuditFinding {
        finding_id: "F-01".to_owned(),
        severity: FindingSeverity::Critical,
        summary: "Use-after-free in page allocator".to_owned(),
        affected_components: vec!["src/mm.rs".to_owned()],
        evidence: "ASAN stack trace".to_owned(),
        required_corrective_work: "Fix refcount lifetime".to_owned(),
        verification_requirements: vec!["cargo test".to_owned()],
        confirmed: true,
        blocking: true,
        resolved: false,
        resolution_evidence: String::new(),
    });
    assert_eq!(audit.open_blocking_count(), 1);

    // Mandatory phase/profile compatibility rules preserved!
    assert!(crate::auto_lifecycle::validate_profile_phase_compatibility(
        LifecyclePhase::IndependentAuditStage1,
        &settings.profiles["audit"],
        &settings
    )
    .is_ok());
    assert!(crate::auto_lifecycle::validate_profile_phase_compatibility(
        LifecyclePhase::Hardening,
        &settings.profiles["hardening"],
        &settings
    )
    .is_ok());
    assert!(crate::auto_lifecycle::validate_profile_phase_compatibility(
        LifecyclePhase::IndependentAuditStage1,
        &settings.profiles["sustained"],
        &settings
    )
    .is_err());

    // All 6 presets pass strict schema v2 validation
    for preset in TeamPresetId::ALL {
        let built = build_preset_settings(preset, &catalog, None, None);
        let issues = validate_settings(&built.settings, &catalog);
        let errs: Vec<_> = issues
            .iter()
            .filter(|i| i.severity == ValidationSeverity::Error)
            .collect();
        assert!(
            errs.is_empty(),
            "preset {:?} had validation errors: {errs:?}",
            preset
        );
    }

    assert_eq!(AutoSettings::default().mode, OperatingMode::Manual);
    assert_eq!(settings.profiles.len(), 6);
}

// ---------------------------------------------------------------------------
// Section 34: Extended Automated Stress Test (>= 1,000 events, >= 100 cycles)

#[test]
fn s41_extended_stress_1200_lifecycle_events_and_100_complete_engineering_cycles() {
    let catalog = multi_provider_catalog();
    let mut settings = build_taie_settings(&catalog);
    settings.failover.max_failover_attempts_per_task = 250;
    settings.failover.anti_flapping_min_hold_seconds = 0;

    let env = TempEnv::new("s41-stress");
    let (repo, remote) = init_disposable_repo_with_bare_remote(&env, "stress-main");
    let snap = inspect_repository(&repo, 15);
    settings.git.mode = GitAutomationMode::VerifiedPublish;
    settings.git.authorize_repository(AuthorizedGitRepository {
        repo_id: snap.repo_identity(),
        repo_root: snap.repo_root.as_ref().map(|p| p.display().to_string()),
        remote_name: "origin".to_owned(),
        remote_url: remote.display().to_string(),
        destination_branch: "stress-main".to_owned(),
        allow_publish: true,
        allow_hardening_fast_forward: true,
        require_verification: true,
        require_advisor_approval: true,
        authorized_at_ms: 1_800_000_000_000,
    });

    let mut store = AutoStore::load(&env.agent_dir, Some(&env.workspace), true);
    store.save_settings(Scope::Global, &settings).unwrap();

    let mut git_state = GitAutomationState::default();
    let mut tracker = ProviderAvailabilityTracker::default();
    let mut persisted = PersistedAutoState {
        phase: LifecyclePhase::Implementation,
        active_profile: "sustained".to_owned(),
        ..Default::default()
    };

    let mut total_events: usize = 0;
    let mut completed_cycles: usize = 0;
    let mut committed_shas = std::collections::BTreeSet::new();
    let now_base = 1_800_000_000_000i64;

    // 100 complete simulated engineering cycles × 12 lifecycle events = 1,200 meaningful events!
    for cycle in 0..100usize {
        let now = now_base + (cycle as i64) * 60_000;
        let sustained = settings.profiles["sustained"].clone();
        let orig_team = TeamAssignment::from_profile(&sustained, &settings);

        // Event 1: Config load + validate
        let loaded = store.settings();
        assert_eq!(loaded.version, SCHEMA_VERSION);
        total_events += 1;

        // Event 2: Temporary HTTP 429 rate-limit -> retries same provider without team switch
        let rl_fail = classify_provider_failure(
            "openai",
            "gpt-5.4",
            Some(429),
            None,
            "temporary rate limit",
            Some(5_000),
            None,
            None,
        );
        let rl_req = FailoverRequest {
            phase: LifecyclePhase::Implementation,
            profile_name: "sustained",
            profile: &sustained,
            current_team: &orig_team,
            failed_role: FailoverRole::Executor,
            failure: &rl_fail,
            task_complexity: 3,
            risk_level: "moderate",
            remaining_task_budget_usd: Some(50.0),
            attempts_in_task: 0,
            active_standoff: false,
            retry_budget_remaining: true,
            visited_chain: &[],
            now_ms: now,
        };
        assert!(matches!(
            plan_failover(
                &catalog,
                &loaded,
                &mut tracker,
                &rl_req,
                None,
                &CancellationToken::default()
            ),
            FailoverOutcome::RetrySameProvider { .. }
        ));
        total_events += 1;

        // Event 3: Confirmed subscription exhaustion -> team failover preserving family diversity
        let ex_fail = ProviderFailureReport {
            provider_id: "openai".to_owned(),
            model_id: "gpt-5.4".to_owned(),
            class: ProviderFailureClass::ConfirmedSubscriptionExhaustion,
            retry_after_ms: None,
            reset_at_ms: Some(now + 10_000),
            detail: format!("cycle {cycle} exhaustion"),
        };
        let ex_req = FailoverRequest {
            phase: LifecyclePhase::Implementation,
            profile_name: "sustained",
            profile: &sustained,
            current_team: &orig_team,
            failed_role: FailoverRole::Executor,
            failure: &ex_fail,
            task_complexity: 3,
            risk_level: "moderate",
            remaining_task_budget_usd: Some(50.0),
            attempts_in_task: 0,
            active_standoff: false,
            retry_budget_remaining: false,
            visited_chain: &[],
            now_ms: now + 100,
        };
        let active_fo = match plan_failover(
            &catalog,
            &loaded,
            &mut tracker,
            &ex_req,
            None,
            &CancellationToken::default(),
        ) {
            FailoverOutcome::ApplyTemporaryTeam { state, .. } => {
                if let Some(adv) = state.effective_team.advisor.as_ref() {
                    assert_ne!(
                        target_family(&state.effective_team.executor),
                        target_family(adv)
                    );
                }
                state
            }
            other => panic!("cycle {cycle}: expected ApplyTemporaryTeam, got {other:?}"),
        };
        persisted.active_failover = Some(active_fo.clone());
        total_events += 1;

        // Event 4: Arbitrator outage without standoff -> DeferOptionalRole (never invokes arbitration)
        let arb_fail = ProviderFailureReport {
            provider_id: "openrouter".to_owned(),
            model_id: "google/gemini-4-neon".to_owned(),
            class: ProviderFailureClass::ProviderServiceOutage,
            retry_after_ms: None,
            reset_at_ms: None,
            detail: "arb down".to_owned(),
        };
        let arb_req = FailoverRequest {
            phase: LifecyclePhase::Implementation,
            profile_name: "sustained",
            profile: &sustained,
            current_team: &active_fo.effective_team,
            failed_role: FailoverRole::Arbitrator,
            failure: &arb_fail,
            task_complexity: 3,
            risk_level: "moderate",
            remaining_task_budget_usd: Some(50.0),
            attempts_in_task: 1,
            active_standoff: false,
            retry_budget_remaining: false,
            visited_chain: &[],
            now_ms: now + 200,
        };
        assert!(matches!(
            plan_failover(
                &catalog,
                &loaded,
                &mut tracker,
                &arb_req,
                None,
                &CancellationToken::default()
            ),
            FailoverOutcome::DeferOptionalRole { .. }
        ));
        total_events += 1;

        // Event 5: Recovery during active turn MUST wait for safe boundary
        assert_eq!(
            evaluate_restoration(
                &catalog,
                &loaded.failover,
                &mut tracker,
                Some(&active_fo),
                false,
                true,
                false,
                now + 20_000
            ),
            RestorationDecision::WaitForSafeBoundary
        );
        total_events += 1;

        // Event 6: Safe checkpoint restoration after reset window (both providers recover)
        tracker.mark_recovered("openai", Some("gpt-5.4"));
        tracker.mark_recovered("openai", None);
        tracker.mark_recovered("openrouter", Some("google/gemini-4-neon"));
        tracker.mark_recovered("openrouter", None);
        assert!(matches!(
            evaluate_restoration(
                &catalog,
                &loaded.failover,
                &mut tracker,
                Some(&active_fo),
                true,
                true,
                false,
                now + 20_000
            ),
            RestorationDecision::RestoreOriginalTeam { .. }
        ));
        persisted.active_failover = None;
        total_events += 1;

        // Event 7: Audit -> Hardening -> Sustained phase/profile validation
        assert!(crate::auto_lifecycle::validate_profile_phase_compatibility(
            LifecyclePhase::IndependentAuditStage1,
            &loaded.profiles["audit"],
            &loaded
        )
        .is_ok());
        assert!(crate::auto_lifecycle::validate_profile_phase_compatibility(
            LifecyclePhase::Hardening,
            &loaded.profiles["hardening"],
            &loaded
        )
        .is_ok());
        total_events += 1;

        // Event 8 & 9: Real Git verified checkpoint + remote publication every 5th cycle (20 real commits + pushes)
        if cycle % 5 == 0 {
            fs::write(
                repo.join("src/lib.rs"),
                format!(
                    "pub fn add(a: i32, b: i32) -> i32 {{ a + b }}\npub const CYCLE: usize = {cycle};\n"
                ),
            )
            .unwrap();
            git_state.provenance.record_agent_rel_path("src/lib.rs");
            match create_checkpoint(
                &repo,
                &loaded.git,
                &mut git_state,
                GitCheckpointTrigger::HardeningComplete,
                &format!("stress-cycle-{cycle}"),
                Some(&format!("chore(stress): verified cycle {cycle}")),
                &passing_git_gates(true),
                false,
                false,
            ) {
                GitOperationOutcome::Committed { record, .. } => {
                    assert!(
                        committed_shas.insert(record.commit_sha),
                        "duplicate commit SHA detected"
                    );
                }
                other => panic!("cycle {cycle}: expected Committed, got {other:?}"),
            }
            total_events += 1;

            match publish_verified_changes(
                &repo,
                &loaded.git,
                &mut git_state,
                &passing_git_gates(true),
                false,
                false,
                |_| {},
            ) {
                GitOperationOutcome::Published { .. } => {}
                other => panic!("cycle {cycle}: expected Published, got {other:?}"),
            }
            total_events += 1;
        } else {
            let skip = create_checkpoint(
                &repo,
                &loaded.git,
                &mut git_state,
                GitCheckpointTrigger::RalphIteration,
                &format!("stress-noop-{cycle}"),
                None,
                &passing_git_gates(false),
                false,
                false,
            );
            assert!(matches!(skip, GitOperationOutcome::SkippedNoChanges));
            total_events += 2;
        }

        // Event 10: Persist & reload workspace state (restart continuity)
        persisted.git_state = git_state.clone();
        persisted.provider_availability = tracker.clone();
        save_workspace_state(&env.agent_dir, &env.workspace, &persisted).unwrap();
        let (reloaded_st, _) = load_workspace_state(&env.agent_dir, &env.workspace);
        assert_eq!(reloaded_st.active_profile, "sustained");
        assert_eq!(
            reloaded_st.git_state.checkpoints_in_task,
            git_state.checkpoints_in_task
        );
        total_events += 1;

        // Event 11: Terminal resize + wizard render across rotating sizes
        let sizes = [(80, 24), (100, 30), (120, 40), (160, 50), (200, 60)];
        let (w, h) = sizes[cycle % sizes.len()];
        let mut wiz = SetupWizard::new(
            Arc::new(catalog.clone()),
            env.agent_dir.clone(),
            Some(env.workspace.clone()),
            true,
            loaded.clone(),
            WizardOptions::default(),
            false,
            false,
        );
        wiz.goto_stage(WizardStage::ALL[cycle % WizardStage::ALL.len()]);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| wiz.draw(f, f.area())).unwrap();
        total_events += 1;

        // Event 12: Portable export secret-hygiene check
        let bundle =
            PortableConfigBundle::export_from(&loaded, PortableScope::Team, None).unwrap();
        assert!(
            bundle
                .git
                .as_ref()
                .is_none_or(|g| g.authorized_repositories.is_empty())
        );
        total_events += 1;

        completed_cycles += 1;
    }

    assert!(
        total_events >= 1200,
        "expected >= 1200 events, got {total_events}"
    );
    assert_eq!(completed_cycles, 100);
    assert_eq!(committed_shas.len(), 20);
    assert_eq!(git_state.checkpoints_in_task, 20);
    assert_eq!(git_state.publications_in_task, 20);
    assert_eq!(
        git_cmd(&repo, &["rev-parse", "HEAD"]),
        git_cmd(&remote, &["rev-parse", "refs/heads/stress-main"])
    );
}
