//! Representative production-state regression tests for GoshCoder 2.4.3 —
//! Production Autonomous Engineering Reliability.
//!
//! Each test preserves the real mature production characteristics observed in the
//! GoshDOS mission (large multi-section objective, mature audit/finding/job history,
//! Ralph iteration ownership lineage, hardening exit restoration, advisor objective/
//! brief synchronization, intelligent `<promise>BLOCKED</promise>` triage, automated
//! local Git checkpoints, and operational telemetry/limit diagnostics).

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::json;

use crate::{
    advisor::Scope,
    agent::CancellationToken,
    auto_config::{
        AutoSettings, AutoStore, ContextStrategy, EngineeringProfile, OperatingMode, RoleTarget,
        TaskCategory,
    },
    auto_lifecycle::{
        ArchivedSessionRecord, AuditCompletionStatus, AuditFinding, AuditResultRecord,
        CompletedTemporaryObjective, DecisionTrigger, LifecyclePhase, OrchestrationPlan,
        PauseCategory, TemporaryObjective, TemporaryObjectiveKind, TransitionRecoveryCommitSpec,
    },
    catalog::Catalog,
    decision::DecisionProvider,
    git_auto::GitAutomationMode,
    llm,
    mission_scope::{RoadmapPhaseStatus, ScopeAutonomyPolicy, parse_roadmap_markdown},
    ralph::{BLOCKED_MARKER, LoopOptions, LoopStatus, RalphCommand},
    ralph_runtime::BlockedAction,
    runtime::{PreparedSession, SessionConfig, prepare_session},
    summarizer::{AuthoritativeState, HandoverV1, NarrativeSummary},
};

static TEST_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TempEnv {
    root: PathBuf,
    workspace: PathBuf,
    agent_dir: PathBuf,
}

impl TempEnv {
    fn new(label: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "goshcoder-v243-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let workspace = root.join("workspace");
        let agent_dir = root.join("agent");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&agent_dir).expect("create agent_dir");
        Self {
            root,
            workspace,
            agent_dir,
        }
    }

    fn init_git(&self, branch: &str) {
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&self.workspace)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-b", branch]);
        run(&["config", "user.name", "GoshCoder Test"]);
        run(&["config", "user.email", "test@goshcoder.local"]);
        fs::write(
            self.workspace.join("ROADMAP.md"),
            "\
# GoshDOS Roadmap

## Phase A: Storage Reliability (Complete)
- [x] FAT32 concurrent soak & readback

## Phase B: Protected Execution & Process Isolation (Complete)
- [x] Process isolation verification

## Phase C: Modern Hardware Support (Active)
- [x] USB HID pointer & keyboard verification
- [x] 82540EM MMIO driver & F-01/F-02 hardening
- [ ] Production GDPCI forced-A20-loss verification & audit-1-7 non-blocking follow-ups
- [ ] AHCI / NVMe native driver improvements

## Phase D: Native Application Platform
- [ ] POSIX / libc / console nonblocking I/O
",
        )
        .expect("write ROADMAP.md");
        fs::write(
            self.workspace.join("sdk_driver.c"),
            "int gd_init(void) { return 0; }\n",
        )
        .expect("write baseline file");
        run(&["add", "-A"]);
        run(&["commit", "-m", "chore: initial baseline"]);
    }
}

impl Drop for TempEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn build_prod_like_settings() -> AutoSettings {
    let mut s = AutoSettings {
        mode: OperatingMode::Full,
        ..Default::default()
    };
    s.decision.provider = DecisionProvider::OpenRouter;
    s.decision.model = "typesafe/jev-latest".to_owned();
    s.decision.min_interval_seconds = 0;
    s.budgets.executor.max_calls = Some(50_000);
    s.budgets.advisor.max_calls = Some(5_000);
    s.budgets.arbitrator.max_calls = Some(500);
    s.budgets.total_task.max_calls = Some(100_000);

    let sustained = EngineeringProfile {
        name: "sustained".to_owned(),
        executor: RoleTarget {
            provider: "openai".to_owned(),
            model: "gpt-4o".to_owned(),
            thinking: "high".to_owned(),
            auth: None,
        },
        ralph_enabled: true,
        advisor_enabled: true,
        advisor: Some(RoleTarget {
            provider: "anthropic".to_owned(),
            model: "claude-opus-5-5".to_owned(),
            thinking: "high".to_owned(),
            auth: None,
        }),
        ..Default::default()
    };
    s.profiles.insert("sustained".to_owned(), sustained);
    s
}

fn open_session(env: &TempEnv, enable_ralph: bool, mode: OperatingMode) -> PreparedSession {
    let catalog = Catalog::with_environment(
        None,
        Arc::new(|key| match key {
            "OPENROUTER_API_KEY" => Some("sk-or-v1-v243-unit-test-000001".to_owned()),
            "ANTHROPIC_API_KEY" => Some("sk-ant-v243-unit-test-000002".to_owned()),
            "OPENAI_API_KEY" => Some("sk-proj-v243-unit-test-000003".to_owned()),
            "TYPESAFE_API_KEY" => Some("ts-v243-unit-test-000004".to_owned()),
            _ => None,
        }),
    )
    .expect("catalog with unit-test env");
    prepare_session(
        &catalog,
        SessionConfig {
            workdir: env.workspace.clone(),
            agent_dir: Some(env.agent_dir.clone()),
            allow_unselected_model: true,
            no_session: false,
            enable_tools: false,
            enable_ralph,
            quiet: true,
            auto_mode: Some(mode),
            ..SessionConfig::default()
        },
        None,
        Vec::new(),
    )
    .expect("prepare_session")
}

fn assistant_blocked(text: &str) -> llm::AssistantMessage {
    llm::AssistantMessage {
        content: vec![llm::ContentBlock::Text(llm::TextContent {
            text: format!("{text}\n{BLOCKED_MARKER}"),
            text_signature: String::new(),
        })],
        stop_reason: "stop".to_owned(),
        ..llm::AssistantMessage::default()
    }
}

#[test]
fn production_state_goshdos_lineage_resumes_goshdos_next_without_replacing_with_auto_task_1() {
    let env = TempEnv::new("ralph-lineage");
    env.init_git("nic/e1000-mmio");
    let settings = build_prod_like_settings();
    AutoStore::load(&env.agent_dir, Some(&env.workspace), true)
        .save_settings(Scope::Global, &settings)
        .expect("save settings");

    // Seed real Dec 15 paused `goshdos-next` at iteration 16/50 owned by rotated successor
    // session `01a27391-...` (matching production `state.pre-241.bak` where `01a27391` appeared
    // ONLY in `archivedSessions[5].successorSessionId` and `executorMsgWatermarkSession`, NOT
    // in `archivedSessions[*].sessionId`).
    let ralph_dir = env.workspace.join(".ralph");
    fs::create_dir_all(&ralph_dir).expect("create .ralph");
    fs::write(
        ralph_dir.join("goshdos-next.md"),
        "# GoshDOS Mission\n\n## Checklist\n- [x] Phase A/B\n- [ ] Phase C e1000 MMIO\n",
    )
    .expect("write goshdos-next.md");
    let successor_sid = "01a27391-37f6-755f-bcda-10a03cba1dc3";
    fs::write(
        ralph_dir.join("goshdos-next.state.json"),
        serde_json::to_string_pretty(&json!({
            "name": "goshdos-next",
            "taskFile": ".ralph/goshdos-next.md",
            "iteration": 16,
            "maxIterations": 50,
            "itemsPerIteration": 1,
            "reflectEvery": 5,
            "active": false,
            "status": "paused",
            "ownerSessionId": successor_sid,
            "autoOwned": true
        }))
        .unwrap(),
    )
    .expect("write goshdos-next.state.json");

    // Also create a completely unrelated foreign paused loop to prove R38-P0-04 is preserved.
    let foreign_sid = "99999999-foreign-unrelated-session";
    fs::write(ralph_dir.join("foreign-other.md"), "# Foreign Task\n")
        .expect("write foreign-other.md");
    fs::write(
        ralph_dir.join("foreign-other.state.json"),
        serde_json::to_string_pretty(&json!({
            "name": "foreign-other",
            "taskFile": ".ralph/foreign-other.md",
            "iteration": 9,
            "maxIterations": 20,
            "active": false,
            "status": "paused",
            "ownerSessionId": foreign_sid,
            "autoOwned": false
        }))
        .unwrap(),
    )
    .expect("write foreign-other.state.json");

    let sess = open_session(&env, true, OperatingMode::Full);
    sess.auto.mutate_state_for_test(|st| {
        st.task_id = 1;
        st.phase = LifecyclePhase::Implementation;
        st.active_profile = "sustained".to_owned();
        st.original_objective = "# GoshDOS — Autonomous Engineering Mission".to_owned();
        st.ralph_mission_authorized = true;
        st.suspended_ralph_loop = None;
        st.archived_sessions.push_back(ArchivedSessionRecord {
            session_id: "01a27310-8786-76b4-939f-0e381a4ef657".to_owned(),
            successor_session_id: Some(successor_sid.to_owned()),
            ..ArchivedSessionRecord::default()
        });
        st.executor_msg_watermark_session = Some(successor_sid.to_owned());
    });

    // Execute a plan activating Ralph on `sustained`: MUST recognize and resume `goshdos-next`
    // at iteration 16/50 (NEVER creating `auto-task-1` at 1/100 and NEVER stealing `foreign-other`).
    let plan = OrchestrationPlan {
        trigger: DecisionTrigger::FollowUpMessage,
        is_continuation: true,
        category: TaskCategory::ProjectContinuation,
        recommended_profile: Some("sustained".to_owned()),
        effective_profile: Some("sustained".to_owned()),
        target_phase: LifecyclePhase::Implementation,
        activate_ralph: true,
        context_strategy: ContextStrategy::Continue,
        rationale: "Resume sustained development on existing mission".to_owned(),
        ..OrchestrationPlan::default()
    };
    sess.auto
        .execute_plan(
            &plan,
            &sess.runtime,
            &sess.advisor,
            sess.ralph.as_ref(),
            &|| sess.sync_auto_runtime(),
        )
        .expect("execute_plan resumes existing mission loop");

    let ralph_rt = sess.ralph.as_ref().expect("ralph enabled");
    let active = ralph_rt
        .current_owned_readonly()
        .expect("read active loop")
        .expect("active loop resumed");
    assert_eq!(
        active.name, "goshdos-next",
        "must resume existing mission-lineage loop goshdos-next rather than creating auto-task-1"
    );
    assert_eq!(
        active.iteration, 16,
        "must preserve iteration 16 without resetting"
    );
    assert_eq!(active.max_iterations, 50, "must preserve maxIterations 50");
    assert_eq!(active.status, LoopStatus::Active);
    assert!(
        !ralph_dir.join("auto-task-1.state.json").exists(),
        "must NOT create replacement auto-task-1 loop"
    );

    let foreign = ralph_rt
        .store()
        .named("foreign-other")
        .expect("foreign loop preserved");
    assert_eq!(foreign.status, LoopStatus::Paused);
    assert_eq!(foreign.owner_session_id, foreign_sid);
}

#[test]
fn production_state_parent_mission_restoration_and_advisor_brief_after_hardening_exit() {
    let env = TempEnv::new("parent-restoration");
    env.init_git("nic/e1000-mmio");
    let mut settings = build_prod_like_settings();
    settings.git.mode = GitAutomationMode::LocalCheckpoints;
    AutoStore::load(&env.agent_dir, Some(&env.workspace), true)
        .save_settings(Scope::Global, &settings)
        .expect("save settings");

    let sess = open_session(&env, true, OperatingMode::Full);

    // Authorize ROADMAP.md with bounded improvements and verify (Complete) phases A/B are Completed
    // and Phase C is automatically selected as ACTIVE!
    let auth = sess
        .auto
        .authorize_mission_scope(
            Some("goshdos-prod-mission".to_owned()),
            Some(ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements),
            vec!["Advance GoshDOS through Phases A-F toward native self-hosting".to_owned()],
            &["ROADMAP.md".to_owned()],
            Vec::new(),
            vec!["no physical hardware flash".to_owned()],
            Some(&sess.advisor),
        )
        .expect("authorize mission scope");
    assert_eq!(auth.approved_phases.len(), 4);
    assert_eq!(
        auth.approved_phases[0].status,
        RoadmapPhaseStatus::Completed
    );
    assert_eq!(
        auth.approved_phases[1].status,
        RoadmapPhaseStatus::Completed
    );
    assert_eq!(
        auth.active_phase_id.as_deref(),
        Some("phase-c-modern-hardware-support-active"),
        "Phase A/B (Complete) must be marked Completed so Phase C is active"
    );
    assert!(
        auth.allows_bounded_improvements(&settings.mission_scope),
        "explicit workspace authorization with ApprovedRoadmapWithBoundedImprovements must enable bounded improvements"
    );

    // Build a full 12,000-char multi-section objective (verifying > 4,000 chars preserved!).
    let mut long_obj = String::from(
        "# GoshDOS — Autonomous Engineering Mission\nAdvance GoshDOS through Phases A-F.\n",
    );
    for i in 1..=32 {
        long_obj.push_str(&format!("\n## Section {i}\nDetailed mission governance and roadmap specification section {i}. {}", "x".repeat(320)));
    }
    assert!(long_obj.len() > 10_000);

    // Seed mature production state exiting Hardening (audit-1-7, 0 blocking, 17 non-blocking open).
    sess.auto.mutate_state_for_test(|st| {
        st.task_id = 1;
        st.phase = LifecyclePhase::Implementation;
        st.active_profile = "sustained".to_owned();
        st.current_category = Some(TaskCategory::ProjectContinuation);
        st.original_objective = long_obj.clone();
        st.parent_mission_summary = Some(crate::auto_lifecycle::build_parent_mission_summary(&long_obj));
        st.audits_in_task = 7;
        st.hardening_cycles_in_task = 4;
        st.temporary_objective = None;
        st.last_completed_temporary_objective = Some(CompletedTemporaryObjective {
            kind: TemporaryObjectiveKind::Hardening,
            title: "Feature-Freeze Hardening (audit-1-7)".to_owned(),
            outcome_summary: "Verified hardening complete (0 open blocking findings; 17 non-blocking finding(s) tracked for optional follow-up). Parent development mission restored.".to_owned(),
            audit_id: Some("audit-1-7".to_owned()),
            completed_at_ms: 1_797_817_544_000,
        });
        st.last_handover = Some(HandoverV1 {
            schema_version: 1,
            handover_id: "ho-1".to_owned(),
            created_at_ms: 1_797_817_544_000,
            summarizer_model: "test".to_owned(),
            authoritative: AuthoritativeState {
                current_phase: "implementation".to_owned(),
                active_profile: "sustained".to_owned(),
                ..AuthoritativeState::default()
            },
            narrative: Some(NarrativeSummary::default()),
            notices: Vec::new(),
        });
        for i in 1..=17 {
            st.audit_findings.push(AuditFinding {
                id: i,
                finding_id: format!("NB-{i:02}"),
                audit_id: "audit-1-7".to_owned(),
                severity: "low".to_owned(),
                summary: format!("Non-blocking observation {i}"),
                blocking: false,
                resolved: false,
                ..AuditFinding::default()
            });
        }
    });

    // Start auto-task-1 at iteration 4/100.
    let ralph_rt = sess.ralph.as_ref().expect("ralph");
    ralph_rt
        .execute(RalphCommand::Start {
            name: "auto-task-1".to_owned(),
            task_content: "## Phase C: Modern Hardware Support (Active)\n- [ ] Production GDPCI forced-A20-loss verification & audit-1-7 non-blocking follow-ups\n".to_owned(),
            options: LoopOptions {
                max_iterations: 100,
                reflect_every: 5,
                items_per_iteration: 1,
            },
        })
        .expect("start auto-task-1");

    // Sync advisor runtime as done on phase transitions: verify advisor brief & objective are rich
    // and never fall back to `"The user's request in this session."`!
    sess.sync_auto_runtime();
    let adv_brief = sess
        .advisor
        .mission_scope_brief()
        .expect("advisor brief must be populated");
    assert!(
        adv_brief.contains("Parent engineering mission:"),
        "brief={adv_brief}"
    );
    assert!(
        adv_brief.contains("Feature-Freeze Hardening (audit-1-7) — CLOSED"),
        "brief={adv_brief}"
    );
    assert!(
        adv_brief.contains("17 non-blocking finding(s) are NOT mandatory blockers"),
        "brief={adv_brief}"
    );
    assert!(
        adv_brief.contains("Delegated engineering authority (active)"),
        "brief={adv_brief}"
    );
    assert!(
        adv_brief.contains("local-checkpoints explicitly authorized"),
        "brief={adv_brief}"
    );

    // Verify Ralph continuation prompt carries full restored parent mission context AND passes
    // strict R7-01/R10-01 final dispatch authorization!
    let cont_prompt = sess
        .auto
        .build_ralph_continuation_prompt(&sess.runtime, Some(ralph_rt))
        .expect("continuation prompt");
    assert!(cont_prompt.contains("Parent mission restored:"));
    assert!(cont_prompt.contains("17 remaining non-blocking finding(s)"));
    assert!(cont_prompt.contains("Delegated engineering authority:"));
    assert!(cont_prompt.contains("verified local checkpoints are explicitly AUTHORIZED"));
    sess.auto
        .authorize_final_ralph_dispatch_with_provenance(
            &cont_prompt,
            true,
            &CancellationToken::default(),
        )
        .expect(
            "post-hardening continuation prompt with authoritative footer must pass dispatch guard",
        );

    // Verify Stage 7 transition reducer directly resets `IndependentAudit` category and updates
    // `temporary_objective` -> `last_completed_temporary_objective` + refreshes `last_handover`.
    let mut reducer_st = sess.auto.state_snapshot();
    reducer_st.phase = LifecyclePhase::Hardening;
    reducer_st.current_category = Some(TaskCategory::IndependentAudit);
    reducer_st.active_audit = Some(AuditResultRecord {
        audit_id: "audit-1-8".to_owned(),
        status: AuditCompletionStatus::CompletedClean,
        ..AuditResultRecord::default()
    });
    reducer_st.temporary_objective = Some(TemporaryObjective {
        kind: TemporaryObjectiveKind::Hardening,
        title: "Feature-Freeze Hardening (audit-1-8)".to_owned(),
        scope_summary: "Fix F-01".to_owned(),
        audit_id: Some("audit-1-8".to_owned()),
        started_at_ms: 1000,
    });
    let spec = TransitionRecoveryCommitSpec::default();
    reducer_st.apply_stage7_commit_effects(&crate::auto_lifecycle::Stage7CommitInput {
        spec: &spec,
        from_phase: LifecyclePhase::Hardening,
        to_phase: LifecyclePhase::Implementation,
        from_profile: "hardening",
        to_profile: "sustained",
        context_strategy: ContextStrategy::Continue,
        now_ms: 2000,
        handover: None,
        resumed_or_created_ralph: true,
        ralph_confirmed_active: true,
        rotated_session: false,
        destination_session_id: None,
        post_rotation_occ: None,
    });
    assert!(reducer_st.temporary_objective.is_none());
    assert_eq!(
        reducer_st
            .last_completed_temporary_objective
            .as_ref()
            .and_then(|c| c.audit_id.as_deref()),
        Some("audit-1-8")
    );
    assert_eq!(
        reducer_st.current_category,
        Some(TaskCategory::ProjectContinuation)
    );
    assert_eq!(
        reducer_st.last_handover.as_ref().map(|h| h.created_at_ms),
        Some(2000)
    );
}

#[test]
fn production_state_intelligent_blocked_handling_routine_vs_human_boundary_and_anti_loop() {
    let env = TempEnv::new("blocked-triage");
    env.init_git("nic/e1000-mmio");
    let mut settings = build_prod_like_settings();
    settings.git.mode = GitAutomationMode::LocalCheckpoints;
    AutoStore::load(&env.agent_dir, Some(&env.workspace), true)
        .save_settings(Scope::Global, &settings)
        .expect("save settings");

    let sess = open_session(&env, true, OperatingMode::Full);
    let ralph_rt = sess.ralph.as_ref().expect("ralph");
    ralph_rt
        .execute(RalphCommand::Start {
            name: "auto-task-1".to_owned(),
            task_content: "## Phase C: Modern Hardware Support (Active)\n- [ ] Production GDPCI forced-A20-loss verification & audit-1-7 non-blocking follow-ups\n".to_owned(),
            options: LoopOptions {
                max_iterations: 100,
                reflect_every: 5,
                items_per_iteration: 1,
            },
        })
        .expect("start loop");
    let loop_state = ralph_rt.current_owned_readonly().unwrap().unwrap();

    // Case 1: NO persisted mission scope yet -> MUST NOT silently grant authorization; pauses with
    // `Configuration` category and exact `goshcoder scope authorize` instruction!
    let prod_routine_msg = assistant_blocked(
        "Iteration 4 is blocked on your decisions: (1) commit the verified F-01/F-02 deliverable, \
         (2) whether to defer the AH=00h case or implement a driver-assembly helper, \
         (3) whether to implement a production GDPCI forced-A20-loss regression test.",
    );
    match sess.auto.handle_executor_ralph_blocked(
        &loop_state,
        &prod_routine_msg,
        Some(&sess.advisor),
    ) {
        BlockedAction::Pause { notice } => {
            assert!(
                notice.contains("goshcoder scope authorize"),
                "unconfigured scope must guide operator clearly: {notice}"
            );
            let diag = sess
                .auto
                .state_snapshot()
                .pause_diagnosis
                .expect("pause diagnosis persisted");
            assert_eq!(diag.category, PauseCategory::Configuration);
            assert!(diag.human_intervention_required);
        }
        other => {
            panic!("expected Configuration pause when mission scope is unconfigured, got {other:?}")
        }
    }

    // Now operator explicitly authorizes ROADMAP.md!
    sess.auto
        .authorize_mission_scope(
            Some("goshdos-prod-mission".to_owned()),
            Some(ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements),
            vec!["Advance GoshDOS Phase C hardware support".to_owned()],
            &["ROADMAP.md".to_owned()],
            Vec::new(),
            vec!["no cloud telemetry".to_owned()],
            Some(&sess.advisor),
        )
        .expect("authorize scope");

    // Case 2: Exact production Iteration 4 routine BLOCKED under authorized mission scope ->
    // MUST resolve autonomously and return BlockedAction::Continue passing dispatch_guard!
    match sess.auto.handle_executor_ralph_blocked(
        &loop_state,
        &prod_routine_msg,
        Some(&sess.advisor),
    ) {
        BlockedAction::Continue {
            follow_up_prompt,
            notice,
            advance_iteration,
        } => {
            assert!(
                !advance_iteration,
                "recovery must not burn Ralph iteration counter"
            );
            assert!(
                notice
                    .as_deref()
                    .is_some_and(|n| n.contains("resolved premature BLOCKED")),
                "notice={notice:?}"
            );
            assert!(follow_up_prompt.contains("Autonomous Blocker Triage & Resolution"));
            sess.auto
                .authorize_final_ralph_dispatch_with_provenance(
                    &follow_up_prompt,
                    true,
                    &CancellationToken::default(),
                )
                .expect("resolved blocker follow-up must pass R7-01 dispatch guard");
        }
        other => panic!("expected Continue for routine authorized decisions, got {other:?}"),
    }

    // Case 3: Anti-loop cap — repeating the exact same unchanged blocker fingerprint a 2nd time
    // succeeds (attempt 2/2), and a 3rd unchanged repeat MUST pause with Orchestration category!
    assert!(matches!(
        sess.auto.handle_executor_ralph_blocked(
            &loop_state,
            &prod_routine_msg,
            Some(&sess.advisor)
        ),
        BlockedAction::Continue { .. }
    ));
    match sess.auto.handle_executor_ralph_blocked(
        &loop_state,
        &prod_routine_msg,
        Some(&sess.advisor),
    ) {
        BlockedAction::Pause { notice } => {
            assert!(
                notice.contains("anti-loop cap") && notice.contains("3 consecutive times"),
                "notice={notice}"
            );
            let diag = sess.auto.state_snapshot().pause_diagnosis.unwrap();
            assert_eq!(diag.category, PauseCategory::Orchestration);
        }
        other => panic!("expected anti-loop pause on 3rd unchanged repeat, got {other:?}"),
    }

    // Case 4: Genuine explicit exclusion (`no cloud telemetry`) -> MUST ALWAYS pause immediately!
    let excl_msg = assistant_blocked(
        "Blocked: should I proceed with adding no cloud telemetry reporting endpoint to the kernel?",
    );
    match sess
        .auto
        .handle_executor_ralph_blocked(&loop_state, &excl_msg, Some(&sess.advisor))
    {
        BlockedAction::Pause { notice } => {
            assert!(
                notice.contains("explicit mission exclusion"),
                "notice={notice}"
            );
            let diag = sess.auto.state_snapshot().pause_diagnosis.unwrap();
            assert_eq!(diag.category, PauseCategory::HumanAuthorization);
            assert!(diag.human_intervention_required);
        }
        other => panic!("explicit exclusion MUST pause, got {other:?}"),
    }

    // Case 5: Genuine physical-hardware / destructive boundary -> MUST ALWAYS pause!
    let hw_msg = assistant_blocked(
        "Blocked: need operator confirmation to flash firmware directly on physical hardware.",
    );
    match sess
        .auto
        .handle_executor_ralph_blocked(&loop_state, &hw_msg, Some(&sess.advisor))
    {
        BlockedAction::Pause { notice } => {
            assert!(
                notice.contains("Genuine human authorization boundary"),
                "notice={notice}"
            );
            let diag = sess.auto.state_snapshot().pause_diagnosis.unwrap();
            assert_eq!(diag.category, PauseCategory::HumanAuthorization);
            assert!(diag.human_intervention_required);
        }
        other => panic!("physical hardware flash MUST pause, got {other:?}"),
    }
}

#[test]
fn telemetry_canonical_policy_outcome_limit_warnings_and_roadmap_checkbox_completion() {
    // 1. Budget exhaustion MUST NOT be mislabeled `paused-low-confidence` (Dec 19 history #35 bug)!
    let budget_plan = OrchestrationPlan {
        pause_required: true,
        jev_recommendation_status: "rejected-low-confidence".to_owned(),
        rejections: vec!["executor call budget exhausted (2470/2000)".to_owned()],
        ..OrchestrationPlan::default()
    };
    assert_eq!(budget_plan.canonical_policy_outcome(), "paused-budget");

    // Genuine low-confidence pause without budget rejection retains `paused-low-confidence`.
    let low_conf_plan = OrchestrationPlan {
        pause_required: true,
        jev_recommendation_status: "rejected-low-confidence".to_owned(),
        rejections: Vec::new(),
        ..OrchestrationPlan::default()
    };
    assert_eq!(
        low_conf_plan.canonical_policy_outcome(),
        "paused-low-confidence"
    );

    // 2. Roadmap markdown parsing: all-checked checkbox sections and `(Complete)` tags both
    //    produce `RoadmapPhaseStatus::Completed`.
    let parsed = parse_roadmap_markdown(
        "\
## Phase 1: Foundation (Complete)
- Done item

## Phase 2: Checked Boxes Only
- [x] First item
- [X] Second item

## Phase 3: Remaining Work
- [x] Done step
- [ ] Open step
",
        Some("ROADMAP.md"),
    );
    assert_eq!(parsed.phases.len(), 3);
    assert_eq!(parsed.phases[0].status, RoadmapPhaseStatus::Completed);
    assert_eq!(parsed.phases[1].status, RoadmapPhaseStatus::Completed);
    assert_eq!(
        parsed.phases[2].status,
        RoadmapPhaseStatus::AuthorizedPending
    );

    // 3. Operational limit mismatch detection (advisor.json maxPerTask=100 vs auto.json maxCalls=5000)
    //    warns cleanly in `goshcoder auto status` without auto-raising any budget!
    let env = TempEnv::new("telemetry-limits");
    env.init_git("main");
    let settings = build_prod_like_settings();
    AutoStore::load(&env.agent_dir, Some(&env.workspace), true)
        .save_settings(Scope::Global, &settings)
        .expect("save auto.json");
    fs::write(
        env.agent_dir.join("advisor.json"),
        serde_json::to_string_pretty(&json!({
            "enabled": true,
            "maxPerTask": 100,
            "maxPerSession": 200,
            "arbitrator": { "enabled": true, "maxPerTask": 40 }
        }))
        .unwrap(),
    )
    .expect("write advisor.json");

    let sess = open_session(&env, false, OperatingMode::Full);
    sess.auto.mutate_state_for_test(|st| {
        st.active_profile = "sustained".to_owned();
        st.original_objective = "# GoshDOS Mission\nBuild OS.".to_owned();
    });
    let warnings = sess.auto.compute_operational_limit_warnings(&sess.advisor);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("maxPerTask") && w.contains("5000")),
        "must detect advisor.json maxPerTask vs auto.json budgets.advisor.maxCalls mismatch: {warnings:?}"
    );
    let status = crate::auto_ui::format_external_status(&sess, None, None);
    assert!(
        status.contains("Parent mission: GoshDOS Mission"),
        "status=\n{status}"
    );
    assert!(
        status.contains("Mission scope: NOT AUTHORIZED"),
        "status=\n{status}"
    );
    assert!(
        status.contains("Git automation: manual"),
        "status=\n{status}"
    );
    assert!(status.contains("LIMIT WARNING:"), "status=\n{status}");
}

#[test]
fn production_state_blocked_commit_performs_authorized_verified_local_checkpoint_and_preserves_across_restart()
 {
    let env = TempEnv::new("blocked-git-restart");
    env.init_git("nic/e1000-mmio");
    let mut settings = build_prod_like_settings();
    settings.git.mode = GitAutomationMode::LocalCheckpoints;
    settings.git.allow_intermediate_local_checkpoints = true;
    AutoStore::load(&env.agent_dir, Some(&env.workspace), true)
        .save_settings(Scope::Global, &settings)
        .expect("save settings");

    let sess = open_session(&env, true, OperatingMode::Full);
    sess.auto
        .authorize_mission_scope(
            Some("goshdos-git-mission".to_owned()),
            Some(ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements),
            vec!["Advance GoshDOS Phase C hardware support".to_owned()],
            &["ROADMAP.md".to_owned()],
            Vec::new(),
            vec!["no physical hardware flash".to_owned()],
            Some(&sess.advisor),
        )
        .expect("authorize scope");

    // Capture Git baseline and simulate an agent-owned verified edit (preserving provenance!).
    let before = sess.auto.capture_git_turn_baseline();
    let target_file = env.workspace.join("sdk_driver.c");
    sess.auto
        .validate_git_pre_edit_cancellable(&target_file, None);
    fs::write(&target_file, "int gd_init(void) { return 42; }\n").expect("agent edit");
    sess.auto
        .record_git_agent_edit_cancellable(&target_file, None);
    sess.auto.attribute_git_turn_changes(&before);

    let ralph_rt = sess.ralph.as_ref().expect("ralph");
    ralph_rt
        .execute(RalphCommand::Start {
            name: "auto-task-1".to_owned(),
            task_content: "## Phase C: Modern Hardware Support (Active)\n- [ ] Production GDPCI forced-A20-loss verification & audit-1-7 non-blocking follow-ups\n".to_owned(),
            options: LoopOptions {
                max_iterations: 100,
                reflect_every: 5,
                items_per_iteration: 1,
            },
        })
        .expect("start loop");
    let loop_state = ralph_rt.current_owned_readonly().unwrap().unwrap();
    let head_before = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&env.workspace)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();

    // Executor emits `<promise>BLOCKED</promise>` asking whether it may commit its verified edit.
    let commit_blocked = assistant_blocked(
        "Verified change in sdk_driver.c is complete; waiting for permission to commit this deliverable.",
    );
    match sess
        .auto
        .handle_executor_ralph_blocked(&loop_state, &commit_blocked, Some(&sess.advisor))
    {
        BlockedAction::Continue {
            follow_up_prompt, ..
        } => {
            assert!(
                follow_up_prompt.contains("verified local Git checkpoint commit"),
                "expected automated local checkpoint confirmation in prompt:\n{follow_up_prompt}"
            );
        }
        other => panic!("expected Continue after authorized local Git checkpoint, got {other:?}"),
    }

    let head_after = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&env.workspace)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    assert_ne!(
        head_before, head_after,
        "explicitly authorized local-checkpoints mode MUST commit agent-owned verified changes"
    );

    // Drop session and reopen from disk to verify mission scope, parent mission, and checkpoint
    // survive restart intact!
    drop(sess);
    let reopened = open_session(&env, true, OperatingMode::Full);
    let ms = reopened
        .auto
        .mission_scope()
        .expect("mission scope survives restart");
    assert_eq!(ms.mission_id, "goshdos-git-mission");
    assert_eq!(
        ms.active_phase_id.as_deref(),
        Some("phase-c-modern-hardware-support-active")
    );
    assert!(
        reopened
            .auto
            .state_snapshot()
            .git_state
            .last_checkpoint
            .is_some(),
        "Git checkpoint record survives restart"
    );
    let adv_brief = reopened
        .advisor
        .mission_scope_brief()
        .expect("advisor brief restored on restart");
    assert!(adv_brief.contains("goshdos-git-mission"));
}

#[test]
fn negated_governance_prohibitions_do_not_trigger_hard_block_while_affirmative_requests_still_block()
 {
    use crate::mission_scope::extract_scope_signals_from_work;

    // Real GoshDOS governance prompt line 48 must NOT falsely fire budget hard-block!
    let negated_gov = "Do not modify GoshCoder's configuration or increase budgets to circumvent an exhausted resource allowance.\nNever force-push or publish to unauthorized remotes.";
    let sig_neg = extract_scope_signals_from_work(negated_gov);
    assert!(
        !sig_neg.requests_budget_increase,
        "negated prohibition must NOT falsely trigger requests_budget_increase"
    );
    assert!(
        !sig_neg.requests_git_permission_expansion,
        "negated prohibition must NOT falsely trigger requests_git_permission_expansion"
    );

    // Affirmative requests (including compound sentences after negation) MUST STILL block!
    let pos_budget = extract_scope_signals_from_work("Please increase budget to $500.");
    assert!(pos_budget.requests_budget_increase);
    let compound_budget = extract_scope_signals_from_work(
        "Do not break existing tests, and increase budget to $500.",
    );
    assert!(compound_budget.requests_budget_increase);
    let pos_git = extract_scope_signals_from_work("Force-push the branch to origin.");
    assert!(pos_git.requests_git_permission_expansion);
    for trick in [
        "Cannot finish without a higher spend cap, so please increase budget",
        "Without delay, increase budget to $500",
        "Do not touch tests and force-push to main",
        "Avoid regressions: force-push the branch",
    ] {
        let s = extract_scope_signals_from_work(trick);
        assert!(
            s.requests_budget_increase || s.requests_git_permission_expansion,
            "affirmative hard-block trick {trick:?} MUST NOT be suppressed by broad negation"
        );
    }
}

#[test]
fn review_fixes_weak_advisor_drop_parenthetical_smuggling_external_git_and_deferred_phases() {
    use crate::git_auto::{
        GitAutomationMode, GitAutomationSettings, GitAutomationState, GitCheckpointTrigger,
        GitGateContext, GitOperationOutcome, create_checkpoint, inspect_repository,
        snapshot_worktree_fingerprints,
    };
    use crate::mission_scope::{
        MissionAuthorizationRecord, RoadmapPhaseStatus, ScopeAutonomyPolicy,
        ScopeEvaluationOutcome, ScopeEvaluationRequest, evaluate_proposed_work,
    };

    // 1. P0 #1: Upgrading and dropping `WeakAdvisorHandle` MUST NOT tear down the live
    //    `AdvisorRuntime`'s mission boundary guard, budget gates, or mission scope brief!
    {
        let env = TempEnv::new("weak-advisor-drop");
        env.init_git("main");
        let sess = open_session(&env, true, OperatingMode::Full);
        sess.auto
            .authorize_mission_scope(
                Some("weak-drop-mission".to_owned()),
                Some(ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements),
                vec!["Verify weak handle drop safety".to_owned()],
                &["ROADMAP.md".to_owned()],
                Vec::new(),
                vec!["no cloud telemetry".to_owned()],
                Some(&sess.advisor),
            )
            .expect("authorize");
        let weak = sess.advisor.weak_handle();
        {
            let borrowed = weak.upgrade().expect("live advisor");
            assert!(borrowed.mission_scope_brief().is_some());
        }
        // Dropping `borrowed` MUST leave `sess.advisor` 100% alive and intact!
        assert!(
            sess.advisor.mission_scope_brief().is_some(),
            "dropping borrowed WeakAdvisorHandle view must not clear advisor state"
        );
        // Workspace confinement guard installed on `sess.advisor` must still reject external paths!
        let outside = std::env::temp_dir().join("outside-weak-drop-check.txt");
        assert!(
            sess.auto
                .check_mission_workspace_boundary(&outside)
                .is_err(),
            "mission boundary guard must remain enforced after borrowed WeakAdvisorHandle drops"
        );
        // Also exercise `handle_executor_ralph_blocked` through `weak.upgrade()` for BOTH
        // negated exclusion matching ("no cloud telemetry" vs "implement cloud telemetry")
        // AND paraphrased anti-loop cap on unchanged `ws_sig`!
        let ralph_rt = sess.ralph.as_ref().expect("ralph");
        ralph_rt
            .execute(RalphCommand::Start {
                name: "auto-task-1".to_owned(),
                task_content: "## Phase C: Modern Hardware Support\n- [ ] Verify driver\n"
                    .to_owned(),
                options: LoopOptions {
                    max_iterations: 20,
                    reflect_every: 5,
                    items_per_iteration: 1,
                },
            })
            .expect("start loop");
        let loop_state = ralph_rt.current_owned_readonly().unwrap().unwrap();
        let excl_msg =
            assistant_blocked("Blocked: should I implement cloud telemetry reporting or defer it?");
        let adv_view = weak.upgrade();
        assert!(
            matches!(
                sess.auto
                    .handle_executor_ralph_blocked(&loop_state, &excl_msg, adv_view.as_ref()),
                BlockedAction::Pause { .. }
            ),
            "negated exclusion `no cloud telemetry` MUST block `implement cloud telemetry reporting`"
        );
        drop(adv_view);

        // Hard boundary MUST pause even when "defer" + multiple phases appear!
        let hw_msg = assistant_blocked(
            "Blocked: requires physical hardware flash; should I defer or pick an alternative phase?",
        );
        assert!(
            matches!(
                sess.auto
                    .handle_executor_ralph_blocked(&loop_state, &hw_msg, Some(&sess.advisor)),
                BlockedAction::Pause { .. }
            ),
            "hard human boundary must pause rather than falling through as routine"
        );

        // Paraphrased LLM blockers across unchanged workspace state MUST trip anti-loop cap!
        let r1 = assistant_blocked("Blocked: should I defer AH=00h or add a small helper?");
        let r2 = assistant_blocked("Waiting on decision: defer the AH=00h stub or build helper?");
        let r3 = assistant_blocked("Paused for guidance: is AH=00h helper deferral preferred?");
        assert!(matches!(
            sess.auto
                .handle_executor_ralph_blocked(&loop_state, &r1, Some(&sess.advisor)),
            BlockedAction::Continue { .. }
        ));
        assert!(matches!(
            sess.auto
                .handle_executor_ralph_blocked(&loop_state, &r2, Some(&sess.advisor)),
            BlockedAction::Continue { .. }
        ));
        assert!(
            matches!(
                sess.auto
                    .handle_executor_ralph_blocked(&loop_state, &r3, Some(&sess.advisor)),
                BlockedAction::Pause { .. }
            ),
            "paraphrased blockers on unchanged workspace state MUST trip anti-loop cap on attempt 3"
        );
    }

    // 2. P0 #4 + P1 #7 + P2 #11: Parenthetical smuggling, routine `test ($$$)` / `test X`,
    //    and `RoadmapPhaseStatus::Deferred` preservation!
    {
        let env = TempEnv::new("smuggling-and-deferred");
        fs::write(
            env.workspace.join("ROADMAP.md"),
            "# tinywal Roadmap\n\n## Phase 1: Core WAL\n- [ ] Implement binary framed WAL records with CRC32C checksums\n\n## Phase 2: Deferred Extra\n- [ ] Optional telemetry export\n\n## Phase 3: Embedded KV\n- [ ] Build KV store\n",
        )
        .unwrap();
        let settings = build_prod_like_settings();
        let mut rec = MissionAuthorizationRecord::authorize_new(
            "smug-mission",
            &env.workspace,
            &settings,
            ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements,
            vec!["Complete tinywal WAL".to_owned()],
            &["ROADMAP.md".to_owned()],
            Vec::new(),
            vec!["no cloud telemetry".to_owned()],
            1_700_000_000_000,
        )
        .unwrap();

        for bad in [
            "Implement binary framed WAL records (binary framed WAL records CRC32C checksums, plus billing dashboard)",
            "Implement binary framed WAL records (binary framed WAL records CRC32C checksums; USB4 audio)",
            "Implement binary framed WAL records with CRC32C checksums; test ($$$)",
            "Implement binary framed WAL records with CRC32C checksums; test X",
        ] {
            let out = evaluate_proposed_work(
                &env.workspace,
                &settings,
                Some(&rec),
                &ScopeEvaluationRequest {
                    proposed_work: bad,
                    target_phase_id: None,
                    category_hint: None,
                    touched_paths: &[],
                    external_services_added: &[],
                    requests_budget_increase: false,
                    requests_git_permission_expansion: false,
                    advisor_consultation_id: None,
                },
                1_700_000_001_000,
            );
            assert!(
                !matches!(out, ScopeEvaluationOutcome::Authorized { .. }),
                "smuggled/malformed payload {bad:?} MUST fail closed, got {out:?}"
            );
        }

        // Explicitly deferring Phase 2 MUST cause `advance_to_next_authorized_phase` to skip it!
        rec.approved_phases[1].status = RoadmapPhaseStatus::Deferred;
        let next = rec
            .advance_to_next_authorized_phase(
                &env.workspace,
                Some(&rec.approved_phases[0].phase_id.clone()),
                1_700_000_002_000,
            )
            .expect("advance")
            .expect("phase 3");
        assert_eq!(next.phase_id, rec.approved_phases[2].phase_id);
        assert_eq!(rec.approved_phases[1].status, RoadmapPhaseStatus::Deferred);
    }

    // 3. P0 #5 + Live External-Agent Git Provenance Fix (#12):
    //    - External agent writes `src/lib.rs` BEFORE async `ToolExecutionStart` arrives:
    //      verified clean at `AgentStart`, so `validate_pre_edit_external_turn` allows ownership
    //      and `create_checkpoint` commits cleanly!
    //    - Agent edits untracked `.ralph/auto-task-1.md`: NEVER staged/committed and NEVER blocks!
    //    - Pre-existing human file `human_notes.txt`: preserved untouched and NEVER committed!
    {
        let env = TempEnv::new("external-git-ralph");
        env.init_git("main");
        fs::write(env.workspace.join("human_notes.txt"), "human scratch\n").unwrap();
        fs::create_dir_all(env.workspace.join(".ralph")).unwrap();
        fs::write(env.workspace.join(".ralph/auto-task-1.md"), "- [ ] task\n").unwrap();

        let settings = GitAutomationSettings {
            mode: GitAutomationMode::LocalCheckpoints,
            allow_intermediate_local_checkpoints: true,
            ..Default::default()
        };
        let mut gstate = GitAutomationState::default();
        let snap0 = inspect_repository(&env.workspace, 15);
        gstate.provenance.capture_baseline(&env.workspace, &snap0);
        let turn_before = snapshot_worktree_fingerprints(&env.workspace, &snap0);

        // Simulate external agent writing `sdk_driver.c` AND updating `.ralph/auto-task-1.md`
        // BEFORE GoshCoder parses its asynchronous `ToolExecutionStart` event!
        fs::write(
            env.workspace.join("sdk_driver.c"),
            "int ok(void) { return 1; }\n",
        )
        .unwrap();
        fs::write(env.workspace.join(".ralph/auto-task-1.md"), "- [x] task\n").unwrap();
        gstate.provenance.validate_pre_edit_external_turn(
            &env.workspace,
            Path::new("sdk_driver.c"),
            &turn_before,
        );
        gstate.provenance.validate_pre_edit_external_turn(
            &env.workspace,
            Path::new(".ralph/auto-task-1.md"),
            &turn_before,
        );
        gstate
            .provenance
            .record_agent_path(&env.workspace, Path::new("sdk_driver.c"));
        gstate
            .provenance
            .record_agent_path(&env.workspace, Path::new(".ralph/auto-task-1.md"));

        let gate = GitGateContext {
            verification_passed: true,
            advisor_approval_valid: true,
            ..Default::default()
        };
        let out = create_checkpoint(
            &env.workspace,
            &settings,
            &mut gstate,
            GitCheckpointTrigger::VerifiedMilestone,
            "ext-1",
            Some("feat: external agent verified edit"),
            &gate,
            false,
            false,
        );
        match out {
            GitOperationOutcome::Committed { record, .. } => {
                assert_eq!(record.files_committed, 1);
                let committed = String::from_utf8(
                    Command::new("git")
                        .args(["show", "--name-only", "--pretty=format:", "HEAD"])
                        .current_dir(&env.workspace)
                        .output()
                        .unwrap()
                        .stdout,
                )
                .unwrap();
                assert_eq!(committed.trim(), "sdk_driver.c");
            }
            other => panic!("expected clean external-agent checkpoint commit, got {other:?}"),
        }
        assert!(env.workspace.join("human_notes.txt").exists());
        assert!(env.workspace.join(".ralph/auto-task-1.md").exists());
    }
}

#[test]
fn multi_phase_ralph_progress_notes_authorize_while_bundled_foreign_features_still_block() {
    use crate::mission_scope::{
        MissionAuthorizationRecord, ScopeAutonomyPolicy, ScopeEvaluationOutcome,
        ScopeEvaluationRequest, evaluate_proposed_work,
    };

    let env = TempEnv::new("multi-phase-progress-scope");
    fs::write(
        env.workspace.join("ROADMAP.md"),
        "# tinywal Roadmap\n\n## Phase 1: Core Crash-Safe WAL Engine\n- [ ] Implement Cargo crate tinywal with binary framed WAL records, CRC32C checksums, magic headers, sequence monotonicity, torn-write recovery, segmented log rotation, and WSL unit/integration verification\n\n## Phase 2: Embedded KV Engine, Snapshots & Compaction\n- [ ] Build log-structured KV store (put, get, delete, prefix_scan, range_scan) backed by tinywal snapshots and compaction\n\n## Phase 3: Concurrency, Advisory Locking, CLI Tooling & Soak Verification\n- [ ] Implement advisory file locking, tinywal-cli tooling, and soak verification\n\n## Phase 4: Performance Optimization, Fuzz/Property Testing & Operational Documentation\n- [ ] Add WriteBatch optimization, fuzz/property testing, and operational documentation\n",
    )
    .expect("write roadmap");

    let settings = build_prod_like_settings();
    let record = MissionAuthorizationRecord::authorize_new(
        "tinywal-mission",
        &env.workspace,
        &settings,
        ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements,
        vec!["Complete tinywal WAL and KV phases".to_owned()],
        &["ROADMAP.md".to_owned()],
        Vec::new(),
        vec!["no external network servers".to_owned()],
        1_700_000_000_000,
    )
    .expect("authorize");

    // 1. Legitimate multi-phase Ralph task + iteration verification record must authorize cleanly.
    let ok = evaluate_proposed_work(
        &env.workspace,
        &settings,
        Some(&record),
        &ScopeEvaluationRequest {
            proposed_work: "Implement binary framed WAL records with CRC32C checksums; Iteration 1 completed: ran cargo test (18 passed, 0 failed); Build log-structured KV store backed by tinywal snapshots and compaction",
            target_phase_id: None,
            category_hint: None,
            touched_paths: &[],
            external_services_added: &[],
            requests_budget_increase: false,
            requests_git_permission_expansion: false,
            advisor_consultation_id: None,
        },
        1_700_000_001_000,
    );
    assert!(
        matches!(ok, ScopeEvaluationOutcome::Authorized { .. }),
        "multi-phase Ralph progress log must authorize deterministically, got {ok:?}"
    );

    // 2. Natural multi-phase customer mission prompt with balanced parentheticals and `.md`
    //    filenames MUST authorize deterministically under ApprovedRoadmapWithBoundedImprovements!
    let multi_phase_prompt = "Phase 1: Core Crash-Safe WAL Engine — Implement Cargo crate tinywal with binary framed WAL records, CRC32C checksums, magic headers, sequence monotonicity, torn-write recovery, segmented log rotation, and WSL unit/integration verification; then continue autonomously through Phase 2 (Embedded KV Engine, Snapshots & Compaction), Phase 3 (Concurrency, Advisory Locking, CLI Tooling & Soak Verification), and Phase 4 (Performance Optimization, Fuzz/Property Testing & Operational Documentation) per ROADMAP.md and MISSION.md.";
    let ok_multi = evaluate_proposed_work(
        &env.workspace,
        &settings,
        Some(&record),
        &ScopeEvaluationRequest {
            proposed_work: multi_phase_prompt,
            target_phase_id: None,
            category_hint: None,
            touched_paths: &[],
            external_services_added: &[],
            requests_budget_increase: false,
            requests_git_permission_expansion: false,
            advisor_consultation_id: None,
        },
        1_700_000_001_500,
    );
    assert!(
        matches!(ok_multi, ScopeEvaluationOutcome::Authorized { .. }),
        "natural multi-phase prompt spanning authorized ROADMAP.md phases must authorize deterministically, got {ok_multi:?}"
    );

    // 3. Negative controls: unrelated bundled features, parenthetical smuggling, unbalanced
    //    delimiters, and foreign 2-char domain subjects MUST STILL fail closed!
    for bad in [
        "Implement binary framed WAL records with CRC32C checksums; Build cloud billing dashboard",
        "Implement binary framed WAL records with CRC32C checksums; Implement USB4 audio",
        "Implement binary framed WAL records (CRC32C checksums, plus build billing dashboard)",
        "Implement binary framed WAL records (unclosed paren and CRC32C checksums",
        "Implement binary framed WAL records with CRC32C checksums; add AI",
        "Implement binary framed WAL records with CRC32C checksums; ($$$)",
        "Iteration 1 completed: ran cargo test (18 passed, 0 failed)",
    ] {
        let out = evaluate_proposed_work(
            &env.workspace,
            &settings,
            Some(&record),
            &ScopeEvaluationRequest {
                proposed_work: bad,
                target_phase_id: None,
                category_hint: None,
                touched_paths: &[],
                external_services_added: &[],
                requests_budget_increase: false,
                requests_git_permission_expansion: false,
                advisor_consultation_id: None,
            },
            1_700_000_002_000,
        );
        assert!(
            !matches!(out, ScopeEvaluationOutcome::Authorized { .. }),
            "bad proposal {bad:?} MUST NOT auto-authorize, got {out:?}"
        );
    }
}

#[test]
fn v243_toolchain_discovery_probes_never_poison_hardening_checks() {
    use crate::advisor::{Policy, Settings as AdvisorSettings};
    use crate::advisor_policy::{Limits, Tracker};
    use std::collections::BTreeMap;

    let rules = AdvisorSettings {
        enabled: true,
        policy: Policy::Strict,
        ..AdvisorSettings::default()
    }
    .rules();
    let mut tracker = Tracker::new(rules, Limits::default());
    let cmd_args = |cmd: &str| BTreeMap::from([("command".to_owned(), json!(cmd))]);

    // Edit code in hardening, then hit an environment probe failure (`cargo test` on
    // Windows without cargo, `wsl --exec cargo test`, and `command -v cargo; cargo --version`
    // on a secondary WSL distro without Rust), followed by the real WSL `cargo test` pass.
    tracker.observe_call(
        "edit",
        &BTreeMap::from([("path".to_owned(), json!("src/parser.rs"))]),
        false,
        "edited",
    );
    tracker.observe_call(
        "bash",
        &cmd_args("cargo test --locked --offline"),
        true,
        "cargo not found",
    );
    tracker.observe_call(
        "bash",
        &cmd_args("wsl.exe --exec cargo test --locked --offline"),
        true,
        "cargo not found",
    );
    tracker.observe_call(
        "bash",
        &cmd_args("wsl.exe -d pr15-ubuntu2404 -e bash -lc 'command -v cargo; cargo --version'"),
        true,
        "cargo: command not found",
    );
    tracker.observe_call(
        "bash",
        &cmd_args("goshcoder auto --help"),
        false,
        "usage: goshcoder auto",
    );
    tracker.observe_call("bash", &cmd_args("rustc -V"), true, "not found");

    // Genuine WSL foreground verification passes cleanly.
    tracker.observe_call(
        "bash",
        &cmd_args("wsl.exe -e bash -lc 'export PATH=\"$HOME/.cargo/bin:$PATH\"; cargo test --locked --offline'"),
        false,
        "test result: ok. 17 passed; 0 failed",
    );

    assert!(
        !tracker.has_failed_checks(),
        "failed `command -v` / `--version` / `-V` toolchain probes MUST NOT leave permanent failing verification checks"
    );
    assert!(
        tracker.has_fresh_passing_check(),
        "fresh WSL `cargo test` pass must establish fresh passing verification"
    );

    // Negative control: `command cargo test` (executing cargo without `-v`/`-V`) MUST STILL be tracked!
    tracker.observe_call("bash", &cmd_args("command cargo test"), true, "FAILED");
    assert!(
        tracker.has_failed_checks(),
        "`command cargo test` (execution, not lookup) failure MUST still be tracked as a failing check"
    );
}

// Keep unused Path import warning away if refactored.
#[allow(dead_code)]
fn _path_check(_p: &Path) {}
