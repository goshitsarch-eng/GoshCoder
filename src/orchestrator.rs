//! The deterministic controller.
//!
//! `step(mission, input) -> actions` is a pure function over the persisted
//! [`Mission`]: it reads an event (a Coder turn ended, an Advisor result
//! arrived, verification finished, a provider failed, the process restarted,
//! the operator typed a command), changes the record, and returns what the
//! runtime must do next (dispatch a role, run verification, make a checkpoint,
//! rotate a session, ask the human, stop). It performs no I/O and consults no
//! model about what happens next, so every production failure is a unit test
//! here with a captured record.
//!
//! The rules it enforces, in one place:
//!
//! - An Advisor `revise` sends the complete feedback back to the Coder. It
//!   never pauses the mission. Only blocking findings gate completion.
//! - The same blocking objection returning after a revision, revision rounds
//!   running out, an Advisor `escalate`, or a structured Coder disagreement
//!   opens a dispute, which goes to the Engineering Lead. Identical
//!   objections are never cycled.
//! - The Lead's decision is binding within authorization. It cannot raise a
//!   budget, widen scope or waive mandatory verification; the engine simply
//!   has no input that would let it.
//! - A Coder `BLOCKED` claim is investigated by the Lead, not passed to the
//!   human.
//! - Mandatory verification passes only on trustworthy evidence bound to the
//!   implementation digest. Unverifiable never counts as passed.
//! - Temporary assignments interrupt the parent and return to it.
//! - Identical recovery attempts are bounded; the Lead is asked when they run
//!   out; the human is asked only for the things in
//!   [`HumanRequestKind`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::mission::{
    AdvisorVerdict, Assignment, AssignmentKind, AssignmentOrigin, AssignmentStatus, Checkpoint,
    CompletionClaim, DecisionTrigger, Dispatch, DispatchKind, Dispute, DisputeReason,
    DisputeStatus, EvidenceSource, Finding, FindingSeverity, FindingStatus, HumanDecision,
    HumanRequest, HumanRequestKind, LeadDecision, LeadVerdict, Mission, Phase, RecoveryAttempt,
    Review, ReviewPurpose, RoadmapPhaseStatus, Role, TemporaryKind, VerificationOutcome,
    VerificationRecord, clip, fingerprint,
};

// ---------------------------------------------------------------------------
// Policy

/// The knobs the team configuration hands the controller. Everything else
/// about behavior is fixed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Policy {
    /// Review every completed assignment. Off, the Advisor is only consulted
    /// for audits and when the Coder asks.
    pub review_each_assignment: bool,
    /// Advisor `revise` rounds before a disagreement becomes a dispute.
    pub max_revision_rounds: u32,
    /// Independent audit after this many completed assignments; 0 disables.
    pub audit_every_assignments: u32,
    /// Independent audit when this long has passed since the last one.
    pub audit_every_ms: Option<i64>,
    /// After a Lead decision directs work, the Advisor verifies the outcome.
    pub verify_lead_decisions: bool,
    /// Commands GoshCoder runs itself, monitored, as mandatory verification.
    pub verification_commands: Vec<String>,
    /// Whether an assignment needs verification evidence to complete. With
    /// no commands configured, the Coder's own reliable foreground runs are
    /// the evidence.
    pub verification_required: bool,
    /// Coder turns on one assignment (since the last Lead decision) before
    /// the Lead is asked about a stall.
    pub max_coder_turns_per_assignment: u32,
    /// Turns in a row in which the Coder did nothing before the Lead is asked.
    pub max_idle_turns: u32,
    /// Consecutive verification failures before the Lead is asked.
    pub max_verification_failures: u32,
    /// Times the same recovery may be tried before the Lead is asked.
    pub max_identical_recovery_attempts: u32,
    /// Retries of one dispatch after a transient provider failure.
    pub max_dispatch_retries: u32,
    /// Times the Lead may ask for more evidence on one dispute.
    pub max_evidence_rounds: u32,
    /// Configured fallbacks per role.
    pub fallbacks: BTreeMap<Role, usize>,
    /// Backoff for the first transient retry; doubles each time.
    pub retry_backoff_ms: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            review_each_assignment: true,
            max_revision_rounds: 2,
            audit_every_assignments: 8,
            audit_every_ms: None,
            verify_lead_decisions: true,
            verification_commands: Vec::new(),
            verification_required: true,
            max_coder_turns_per_assignment: 24,
            max_idle_turns: 2,
            max_verification_failures: 3,
            max_identical_recovery_attempts: 2,
            max_dispatch_retries: 3,
            max_evidence_rounds: 1,
            fallbacks: BTreeMap::new(),
            retry_backoff_ms: 15_000,
        }
    }
}

// ---------------------------------------------------------------------------
// Inputs

/// How a provider or turn failed, as far as the controller cares.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureClass {
    /// Rate limit, network blip, server error: retry with backoff.
    Transient,
    /// The provider or model is confirmed unavailable: use a fallback.
    Unavailable,
    /// A subscription or metered allowance is spent: use a fallback.
    Exhausted,
    /// Credentials expired or were revoked: a fallback, then the human.
    Authentication,
    /// Not known: retry a bounded number of times, then treat as unavailable.
    #[default]
    Unknown,
}

/// Tokens and cost one dispatch consumed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UsageDelta {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub metered_cost_usd: f64,
    pub subscription: bool,
}

/// Verification evidence the Coder's own turn produced, as the runtime read
/// it from the tool calls (reliable exit status, after the last edit).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TurnEvidence {
    pub fresh_passing: bool,
    pub failed: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TurnFailure {
    pub class: FailureClass,
    /// The context window is full; a fresh session with a handover fixes it.
    pub context_exhausted: bool,
    pub detail: String,
}

/// What the runtime observed of one Coder turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CoderTurn {
    pub dispatch_id: String,
    pub summary: String,
    pub claim: Option<CompletionClaim>,
    /// Whether the Coder ran any tool.
    pub acted: bool,
    pub files_changed: u32,
    pub evidence: TurnEvidence,
    pub failure: Option<TurnFailure>,
    /// A structured statement that the Coder disagrees with the outstanding
    /// review, with its reasons.
    pub disagreement: Option<String>,
    /// Roadmap phase ids the Coder reported complete.
    pub phase_completions: Vec<String>,
    /// Digest of the implementation after the turn.
    pub digest: String,
    /// Monitored jobs still running when the turn ended.
    pub running_jobs: Vec<String>,
    pub usage: UsageDelta,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AdvisorResult {
    pub dispatch_id: String,
    pub verdict: AdvisorVerdict,
    pub summary: String,
    pub findings: Vec<(FindingSeverity, String)>,
    pub provider: String,
    pub model: String,
    pub digest: String,
    pub journal_seq: Option<u64>,
    pub usage: UsageDelta,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LeadResult {
    pub dispatch_id: String,
    pub verdict: LeadVerdict,
    pub rationale: String,
    pub directives: Vec<String>,
    pub advisor_verifies: Option<bool>,
    /// For `request-human`: what kind of decision the Lead believes is the
    /// human's.
    pub human_kind: Option<HumanRequestKind>,
    pub provider: String,
    pub model: String,
    pub journal_seq: Option<u64>,
    pub usage: UsageDelta,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VerificationResult {
    pub verification_id: u64,
    pub outcome: VerificationOutcome,
    pub exit_codes: Vec<i32>,
    pub detail: String,
    pub digest: String,
    pub source: Option<EvidenceSource>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "command")]
pub enum OperatorCommand {
    Pause {
        note: String,
    },
    Resume,
    Abandon {
        note: String,
    },
    Decide {
        request_id: u64,
        decision: HumanDecision,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "input")]
pub enum Input {
    /// The mission was just created or explicitly started.
    Start,
    /// The process restarted with this record on disk.
    Restart,
    CoderTurnEnded(CoderTurn),
    AdvisorReturned(AdvisorResult),
    LeadReturned(LeadResult),
    RoleFailed {
        dispatch_id: String,
        role: Role,
        class: FailureClass,
        detail: String,
        retry_after_ms: Option<u64>,
    },
    VerificationFinished(VerificationResult),
    /// A monitored job the Coder left running ended.
    JobFinished {
        job_id: String,
        succeeded: bool,
        detail: String,
    },
    CheckpointFinished {
        assignment_id: u64,
        ok: bool,
        commit_sha: String,
        short_sha: String,
        message: String,
        detail: String,
        /// The worktree needs the Coder's attention before a checkpoint can
        /// be made (secret material, ambiguous ownership).
        needs_remediation: bool,
    },
    Operator(OperatorCommand),
}

// ---------------------------------------------------------------------------
// Actions

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "action")]
pub enum Action {
    Dispatch(Dispatch),
    RetryDispatch {
        dispatch: Dispatch,
        after_ms: u64,
    },
    /// Switch the role to its `index`th configured fallback (1-based) before
    /// the dispatch that follows.
    UseFallback {
        role: Role,
        index: usize,
    },
    RunVerification {
        verification_id: u64,
        assignment_id: u64,
        commands: Vec<String>,
    },
    Checkpoint {
        assignment_id: u64,
        verification_id: Option<u64>,
        message: String,
    },
    RotateSession {
        role: Role,
        reason: String,
    },
    RequestHuman(HumanRequest),
    /// Nothing to do until another input arrives (a job is running, the
    /// mission is paused or awaiting the human).
    Wait,
    Completed,
    Ended(Phase),
}

// ---------------------------------------------------------------------------
// Entry point

/// Applies one input to the mission and returns what to do.
pub fn step(mission: &mut Mission, input: Input, policy: &Policy, now_ms: i64) -> Vec<Action> {
    let mut out = Vec::new();
    mission.touch(now_ms);
    if mission.phase.is_terminal() {
        if let Input::Operator(OperatorCommand::Decide { .. }) = &input {
            // A decision on an ended mission changes nothing.
        }
        out.push(Action::Ended(mission.phase));
        return out;
    }
    match input {
        Input::Start => {
            if mission.inflight.is_none() {
                begin_next(mission, policy, now_ms, &mut out);
            } else {
                resume_inflight(mission, true, policy, now_ms, &mut out);
            }
        }
        Input::Restart => restart(mission, policy, now_ms, &mut out),
        Input::CoderTurnEnded(turn) => coder_turn_ended(mission, turn, policy, now_ms, &mut out),
        Input::AdvisorReturned(result) => {
            advisor_returned(mission, result, policy, now_ms, &mut out)
        }
        Input::LeadReturned(result) => lead_returned(mission, result, policy, now_ms, &mut out),
        Input::RoleFailed {
            dispatch_id,
            role,
            class,
            detail,
            retry_after_ms,
        } => role_failed(
            mission,
            &dispatch_id,
            role,
            class,
            &detail,
            retry_after_ms,
            policy,
            now_ms,
            &mut out,
        ),
        Input::VerificationFinished(result) => {
            verification_finished(mission, result, policy, now_ms, &mut out)
        }
        Input::JobFinished {
            job_id,
            succeeded,
            detail,
        } => job_finished(
            mission, &job_id, succeeded, &detail, policy, now_ms, &mut out,
        ),
        Input::CheckpointFinished {
            assignment_id,
            ok,
            commit_sha,
            short_sha,
            message,
            detail,
            needs_remediation,
        } => checkpoint_finished(
            mission,
            assignment_id,
            ok,
            commit_sha,
            short_sha,
            message,
            &detail,
            needs_remediation,
            policy,
            now_ms,
            &mut out,
        ),
        Input::Operator(command) => operator(mission, command, policy, now_ms, &mut out),
    }
    if out.is_empty() {
        out.push(Action::Wait);
    }
    out
}

// ---------------------------------------------------------------------------
// Dispatching

/// Restarts that may find the same dispatch in flight before it counts as a
/// failure of the role rather than of the process.
const MAX_DISPATCH_RESTARTS: u32 = 3;

/// Engineering Lead decisions on one assignment before the human is asked.
/// Each decision is given a chance to work; past this many the team is going
/// round in circles at the human's expense.
const MAX_DECISIONS_PER_ASSIGNMENT: usize = 8;

/// The assignment a Lead decision is about.
fn trigger_assignment(mission: &Mission, trigger: &DecisionTrigger) -> Option<u64> {
    match trigger {
        DecisionTrigger::Dispute { dispute_id } => {
            mission.dispute(*dispute_id).map(|d| d.assignment_id)
        }
        DecisionTrigger::Stall { assignment_id }
        | DecisionTrigger::VerificationFailure { assignment_id }
        | DecisionTrigger::BlockedClaim { assignment_id, .. } => Some(*assignment_id),
        DecisionTrigger::RecoveryExhausted { .. } | DecisionTrigger::AuditDispute { .. } => {
            mission.current_assignment
        }
    }
}

/// The request to raise when the Lead has decided about one assignment too
/// often since the human last spoke about it.
fn decision_bound(mission: &Mission, trigger: &DecisionTrigger) -> Option<HumanRequest> {
    let id = trigger_assignment(mission, trigger)?;
    let since = mission
        .resolved_human_requests
        .iter()
        .filter(|r| r.assignment_id == Some(id))
        .filter_map(|r| r.decided_at_ms)
        .max()
        .unwrap_or(i64::MIN);
    let made = mission
        .decisions
        .iter()
        .filter(|d| d.assignment_id == Some(id) && d.created_at_ms > since)
        .count();
    (made >= MAX_DECISIONS_PER_ASSIGNMENT).then(|| HumanRequest {
        kind: HumanRequestKind::UnrecoverableCondition,
        summary: format!(
            "The Engineering Lead has decided {made} times about one assignment and it is still not settled. The mission waits rather than spend more on the same question."
        ),
        attempted: attempted_summary(mission, Some(id)),
        options: vec![
            "approve: let the team keep trying".to_owned(),
            "direct: tell the Coder how to settle it".to_owned(),
            "abandon: end the mission".to_owned(),
        ],
        assignment_id: Some(id),
        ..HumanRequest::default()
    })
}

fn issue(mission: &mut Mission, kind: DispatchKind, now_ms: i64, out: &mut Vec<Action>) {
    let role = kind.role();
    if let Some(request) = budget_block(mission, role) {
        request_human(mission, request, now_ms, out);
        return;
    }
    if let DispatchKind::LeadDecide { trigger } = &kind
        && let Some(request) = decision_bound(mission, trigger)
    {
        request_human(mission, request, now_ms, out);
        return;
    }
    mission.phase = match &kind {
        DispatchKind::CoderWork { .. }
        | DispatchKind::CoderRevise { .. }
        | DispatchKind::CoderDecision { .. }
        | DispatchKind::CoderFixVerification { .. }
        | DispatchKind::CoderHumanDirection { .. } => Phase::Working,
        DispatchKind::AdvisorReview { .. } | DispatchKind::AdvisorAudit => Phase::Reviewing,
        DispatchKind::LeadDecide { .. } => Phase::ResolvingDispute,
    };
    if let Some(id) = kind.assignment_id()
        && let Some(assignment) = mission.assignment_mut(id)
    {
        if assignment.started_at_ms.is_none() {
            assignment.started_at_ms = Some(now_ms);
        }
        if matches!(role, Role::Coder) && assignment.status == AssignmentStatus::Pending {
            assignment.status = AssignmentStatus::InProgress;
        }
    }
    let id = format!("dispatch-{}", mission.allocate_id());
    let dispatch = Dispatch {
        id,
        kind,
        started_at_ms: now_ms,
        attempts: 0,
        restarts: 0,
    };
    mission.inflight = Some(dispatch.clone());
    if mission.paused_by_operator {
        // Recorded, not sent: a paused mission spends nothing. Resume sends it.
        out.push(Action::Wait);
        return;
    }
    out.push(Action::Dispatch(dispatch));
}

/// Re-issues the in-flight dispatch after a restart or resume. `interrupted`
/// says the dispatch itself was cut short, which only so many times is taken
/// for bad luck; the operator's own pause and resume never count.
fn resume_inflight(
    mission: &mut Mission,
    interrupted: bool,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let Some(mut dispatch) = mission.inflight.take() else {
        begin_next(mission, policy, now_ms, out);
        return;
    };
    if interrupted {
        dispatch.restarts += 1;
    }
    if dispatch.restarts > MAX_DISPATCH_RESTARTS {
        // The same dispatch keeps dying with the process: treat it as a
        // failure of the role rather than retrying forever.
        let role = dispatch.kind.role();
        mission.inflight = Some(dispatch.clone());
        role_failed(
            mission,
            &dispatch.id,
            role,
            FailureClass::Unknown,
            "the dispatch was interrupted repeatedly",
            None,
            policy,
            now_ms,
            out,
        );
        return;
    }
    // A dispatch the Coder never actually started is still a beginning.
    if let DispatchKind::CoderWork {
        assignment_id,
        resumed,
    } = &mut dispatch.kind
    {
        *resumed = mission
            .assignment(*assignment_id)
            .is_some_and(|a| a.coder_turns > 0);
    }
    dispatch.started_at_ms = now_ms;
    mission.inflight = Some(dispatch.clone());
    out.push(Action::Dispatch(dispatch));
}

fn stale(mission: &Mission, dispatch_id: &str) -> bool {
    mission
        .inflight
        .as_ref()
        .is_none_or(|dispatch| dispatch.id != dispatch_id)
}

// ---------------------------------------------------------------------------
// Choosing work

/// Picks the next thing to do when nothing is in flight: an open temporary
/// assignment, the parent assignment, an audit that is due, a new assignment
/// from the roadmap, or completion.
fn begin_next(mission: &mut Mission, policy: &Policy, now_ms: i64, out: &mut Vec<Action>) {
    if mission.paused_by_operator || mission.phase == Phase::AwaitingHuman {
        out.push(Action::Wait);
        return;
    }
    // Finished work is committed before anything new touches the tree.
    if let Some(id) = mission.pending_checkpoint {
        match mission.assignment(id) {
            Some(assignment) if mission.authorization.git_mode.commits_locally() => {
                out.push(Action::Checkpoint {
                    assignment_id: id,
                    verification_id: assignment.verified_by,
                    message: format!(
                        "{}: {}",
                        if assignment.is_temporary() {
                            "fix"
                        } else {
                            "feat"
                        },
                        clip(&assignment.title, 60)
                    ),
                });
                return;
            }
            _ => mission.pending_checkpoint = None,
        }
    }
    if !mission.waiting_for_jobs.is_empty() {
        out.push(Action::Wait);
        return;
    }
    // Open temporary work first: it interrupted the parent for a reason.
    if let Some(id) = mission
        .assignments
        .iter()
        .find(|a| a.is_temporary() && a.status.is_open())
        .map(|a| a.id)
    {
        mission.current_assignment = Some(id);
        continue_assignment(mission, id, now_ms, out);
        return;
    }
    // Then the parent that was interrupted, or the open parent.
    if let Some(id) = mission
        .interrupted_parent
        .take()
        .filter(|id| mission.assignment(*id).is_some_and(|a| a.status.is_open()))
        .or_else(|| {
            mission
                .assignments
                .iter()
                .find(|a| !a.is_temporary() && a.status.is_open())
                .map(|a| a.id)
        })
    {
        mission.current_assignment = Some(id);
        continue_assignment(mission, id, now_ms, out);
        return;
    }
    // Nothing open. Is an audit due before new work starts?
    if audit_due(mission, policy, now_ms) {
        mission.current_assignment = None;
        issue(mission, DispatchKind::AdvisorAudit, now_ms, out);
        return;
    }
    // New parent work from the roadmap or the objective.
    match next_parent_assignment(mission, now_ms) {
        Some(id) => {
            mission.current_assignment = Some(id);
            issue(
                mission,
                DispatchKind::CoderWork {
                    assignment_id: id,
                    resumed: false,
                },
                now_ms,
                out,
            );
        }
        None => {
            mission.phase = Phase::Completed;
            mission.current_assignment = None;
            mission.inflight = None;
            if mission
                .recovery
                .iter()
                .any(|a| a.fingerprint == "checkpoint" && !a.resolved)
            {
                mission.note(
                    "The last local checkpoint could not be created, so the work since the one before it is in the worktree but not committed.",
                );
            }
            mission.note("Mission completed: every authorized assignment is done and verified.");
            out.push(Action::Completed);
        }
    }
}

fn audit_due(mission: &Mission, policy: &Policy, now_ms: i64) -> bool {
    if mission.metrics.assignments_completed == 0 {
        return false;
    }
    let by_count = policy.audit_every_assignments > 0
        && mission.assignments_since_audit >= policy.audit_every_assignments;
    let by_time = policy.audit_every_ms.is_some_and(|every| {
        let last = mission.last_audit_at_ms.unwrap_or(mission.created_at_ms);
        now_ms.saturating_sub(last) >= every && mission.assignments_since_audit > 0
    });
    by_count || by_time
}

/// Dispatches the Coder on an open assignment according to where it stands.
fn continue_assignment(mission: &mut Mission, id: u64, now_ms: i64, out: &mut Vec<Action>) {
    let Some(assignment) = mission.assignment(id) else {
        return;
    };
    let kind = match assignment.status {
        AssignmentStatus::Revising => assignment
            .reviews
            .last()
            .map(|review_id| DispatchKind::CoderRevise {
                assignment_id: id,
                review_id: *review_id,
            })
            .unwrap_or(DispatchKind::CoderWork {
                assignment_id: id,
                resumed: true,
            }),
        AssignmentStatus::Disputed => {
            // A dispute without a decision in flight: ask the Lead again.
            match mission.open_dispute() {
                Some(dispute) => DispatchKind::LeadDecide {
                    trigger: DecisionTrigger::Dispute {
                        dispute_id: dispute.id,
                    },
                },
                None => DispatchKind::CoderWork {
                    assignment_id: id,
                    resumed: true,
                },
            }
        }
        AssignmentStatus::Claimed => {
            // Claimed but neither verified nor reviewed: pick up where the
            // claim left off.
            match assignment.verified_digest.clone() {
                Some(_) => DispatchKind::AdvisorReview {
                    assignment_id: id,
                    round: assignment.review_rounds + 1,
                    purpose: if assignment.review_rounds == 0 {
                        ReviewPurpose::Completion
                    } else {
                        ReviewPurpose::Revision
                    },
                },
                None => DispatchKind::CoderWork {
                    assignment_id: id,
                    resumed: true,
                },
            }
        }
        _ => DispatchKind::CoderWork {
            assignment_id: id,
            resumed: assignment.coder_turns > 0,
        },
    };
    issue(mission, kind, now_ms, out);
}

/// Creates the next parent assignment from the roadmap, or the single
/// objective assignment, or nothing when the mission is done.
fn next_parent_assignment(mission: &mut Mission, now_ms: i64) -> Option<u64> {
    if let Some(roadmap) = mission.roadmap.as_ref() {
        if roadmap.all_settled() {
            return None;
        }
        let phase = roadmap.next_pending()?.clone();
        let id = mission.allocate_id();
        let instructions = if phase.objectives.is_empty() {
            format!("Complete roadmap phase \"{}\".", phase.title)
        } else {
            format!(
                "Complete roadmap phase \"{}\":\n{}",
                phase.title,
                phase
                    .objectives
                    .iter()
                    .map(|objective| format!("- {objective}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        if let Some(roadmap) = mission.roadmap.as_mut()
            && let Some(entry) = roadmap.phases.iter_mut().find(|p| p.id == phase.id)
        {
            entry.status = RoadmapPhaseStatus::InProgress;
        }
        mission.assignments.push(Assignment {
            id,
            kind: Some(AssignmentKind::Parent),
            origin: Some(AssignmentOrigin::RoadmapPhase {
                phase_id: phase.id.clone(),
            }),
            title: phase.title.clone(),
            instructions,
            created_at_ms: now_ms,
            ..Assignment::default()
        });
        return Some(id);
    }
    // Without a roadmap the objective is one assignment, created once.
    if mission
        .assignments
        .iter()
        .any(|a| matches!(a.origin, Some(AssignmentOrigin::Objective)))
    {
        return None;
    }
    let id = mission.allocate_id();
    mission.assignments.push(Assignment {
        id,
        kind: Some(AssignmentKind::Parent),
        origin: Some(AssignmentOrigin::Objective),
        title: mission.title.clone(),
        instructions: mission.objective.clone(),
        created_at_ms: now_ms,
        ..Assignment::default()
    });
    Some(id)
}

/// Opens a temporary assignment, remembering the parent it interrupts.
fn open_temporary(
    mission: &mut Mission,
    kind: TemporaryKind,
    origin: AssignmentOrigin,
    title: String,
    instructions: String,
    now_ms: i64,
) -> u64 {
    if let Some(current) = mission.current()
        && !current.is_temporary()
        && current.status.is_open()
    {
        mission.interrupted_parent = Some(current.id);
    }
    let id = mission.allocate_id();
    mission.assignments.push(Assignment {
        id,
        kind: Some(AssignmentKind::Temporary { temporary: kind }),
        origin: Some(origin),
        title,
        instructions,
        created_at_ms: now_ms,
        ..Assignment::default()
    });
    mission.current_assignment = Some(id);
    id
}

// ---------------------------------------------------------------------------
// Coder turns

fn coder_turn_ended(
    mission: &mut Mission,
    turn: CoderTurn,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    if stale(mission, &turn.dispatch_id) {
        mission.note(format!(
            "Ignored a Coder result for dispatch {} that is no longer in flight.",
            turn.dispatch_id
        ));
        return;
    }
    let dispatch = mission.inflight.take().expect("checked above");
    let Some(assignment_id) = dispatch.kind.assignment_id() else {
        return;
    };
    record_usage(mission, Role::Coder, &turn.usage);
    mission.metrics.coder_turns += 1;
    mission.metrics.productive_ms += now_ms.saturating_sub(dispatch.started_at_ms).max(0) as u64;

    if mission.paused_by_operator
        && (turn.failure.is_some() || (turn.claim.is_none() && turn.disagreement.is_none()))
    {
        // The pause stopped this turn, or the Coder had more to do. Either
        // way the same dispatch goes on when the operator resumes.
        mission.inflight = Some(dispatch);
        out.push(Action::Wait);
        return;
    }

    // Phase completions the Coder reports are claims. They are recorded on
    // the assignment below and reach the roadmap only when the assignment
    // is verified, reviewed and finished.

    if let Some(failure) = &turn.failure {
        mission.inflight = Some(dispatch.clone());
        if failure.context_exhausted {
            mission.metrics.session_rotations += 1;
            out.push(Action::RotateSession {
                role: Role::Coder,
                reason: "the Coder's context window is full".to_owned(),
            });
            resume_inflight(mission, true, policy, now_ms, out);
            return;
        }
        role_failed(
            mission,
            &dispatch.id,
            Role::Coder,
            failure.class,
            &failure.detail,
            None,
            policy,
            now_ms,
            out,
        );
        return;
    }

    role_succeeded(mission, Role::Coder);
    let summary = clip(turn.summary.trim(), 2_000);
    {
        let Some(assignment) = mission.assignment_mut(assignment_id) else {
            return;
        };
        assignment.coder_turns += 1;
        if turn.acted || turn.files_changed > 0 {
            assignment.idle_turns = 0;
        } else {
            assignment.idle_turns += 1;
        }
        if !summary.is_empty() {
            assignment.last_summary = summary;
        }
        assignment.last_digest = turn.digest.clone();
        assignment.last_claim = turn.claim.clone();
        assignment.coder_disagreement = turn.disagreement.clone();
        for phase_id in &turn.phase_completions {
            if !assignment.reported_phase_completions.contains(phase_id) {
                assignment.reported_phase_completions.push(phase_id.clone());
            }
        }
    }

    // A structured disagreement with the outstanding review is a dispute.
    if let Some(position) = turn
        .disagreement
        .as_deref()
        .filter(|p| !p.trim().is_empty())
    {
        let review_id = mission
            .assignment(assignment_id)
            .and_then(|a| a.reviews.last().copied());
        if let Some(review_id) = review_id {
            open_dispute(
                mission,
                assignment_id,
                DisputeReason::CoderDisagreement,
                Some(review_id),
                position.to_owned(),
                now_ms,
                out,
            );
            return;
        }
    }

    match turn.claim.clone() {
        Some(CompletionClaim::Blocked { reason }) => {
            // Never a pause. The Lead decides whether it is technical or
            // genuinely the human's.
            mission.note(format!(
                "The Coder reported itself blocked; asking the Engineering Lead to evaluate: {}",
                clip(&reason, 200)
            ));
            issue(
                mission,
                DispatchKind::LeadDecide {
                    trigger: DecisionTrigger::BlockedClaim {
                        assignment_id,
                        reason,
                    },
                },
                now_ms,
                out,
            );
        }
        Some(CompletionClaim::Complete) => {
            after_claim(
                mission,
                assignment_id,
                &turn,
                &dispatch.kind,
                policy,
                now_ms,
                out,
            );
        }
        None => {
            if !turn.running_jobs.is_empty() {
                // The Coder is waiting for its own long job. So do we.
                mission.waiting_for_jobs = turn.running_jobs.clone();
                out.push(Action::Wait);
                return;
            }
            let (idle, turns_since_lead, has_stall_decision) = mission
                .assignment(assignment_id)
                .map(|a| {
                    (
                        a.idle_turns,
                        a.coder_turns.saturating_sub(a.turns_at_last_decision),
                        false,
                    )
                })
                .unwrap_or_default();
            let _ = has_stall_decision;
            if idle >= policy.max_idle_turns
                || turns_since_lead >= policy.max_coder_turns_per_assignment
            {
                mission.note(if idle >= policy.max_idle_turns {
                    "The Coder ended turns without acting; asking the Engineering Lead how to proceed.".to_owned()
                } else {
                    format!(
                        "The Coder has spent {turns_since_lead} turns on one assignment; asking the Engineering Lead to review the approach."
                    )
                });
                issue(
                    mission,
                    DispatchKind::LeadDecide {
                        trigger: DecisionTrigger::Stall { assignment_id },
                    },
                    now_ms,
                    out,
                );
                return;
            }
            // Ordinary continuation: the same kind of work, next turn.
            let kind = match dispatch.kind {
                DispatchKind::CoderWork { .. } | DispatchKind::CoderHumanDirection { .. } => {
                    DispatchKind::CoderWork {
                        assignment_id,
                        resumed: true,
                    }
                }
                other => other,
            };
            issue(mission, kind, now_ms, out);
        }
    }
}

/// The Coder said the assignment is done. Verification comes first, then the
/// Advisor, so the review has evidence and a broken build never costs a
/// review.
fn after_claim(
    mission: &mut Mission,
    assignment_id: u64,
    turn: &CoderTurn,
    dispatch_kind: &DispatchKind,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    if let Some(assignment) = mission.assignment_mut(assignment_id) {
        assignment.status = AssignmentStatus::Claimed;
    }
    let after_decision = matches!(dispatch_kind, DispatchKind::CoderDecision { .. });
    let already_verified = !turn.digest.is_empty()
        && mission
            .assignment(assignment_id)
            .and_then(|a| a.verified_digest.as_deref())
            == Some(turn.digest.as_str());
    if policy.verification_required && !already_verified {
        // What passed before says nothing about what is claimed now.
        if let Some(assignment) = mission.assignment_mut(assignment_id) {
            assignment.verified_by = None;
            assignment.verified_digest = None;
        }
        if !policy.verification_commands.is_empty() {
            start_verification(mission, assignment_id, policy, now_ms, out);
            return;
        }
        // No managed commands: the Coder's own reliable runs are the
        // evidence, and they must be fresh.
        if turn.evidence.fresh_passing {
            let id = mission.allocate_id();
            mission.verifications.push(VerificationRecord {
                id,
                assignment_id,
                commands: Vec::new(),
                outcome: VerificationOutcome::Passed,
                source: Some(EvidenceSource::ForegroundTool),
                exit_codes: Vec::new(),
                implementation_digest: turn.digest.clone(),
                detail: turn.evidence.detail.clone(),
                started_at_ms: now_ms,
                finished_at_ms: Some(now_ms),
            });
            mission.metrics.verification_runs += 1;
            if let Some(assignment) = mission.assignment_mut(assignment_id) {
                assignment.verified_by = Some(id);
                assignment.verified_digest = Some(turn.digest.clone());
                assignment.verification_failures = 0;
            }
        } else {
            let id = mission.allocate_id();
            let outcome = if turn.evidence.failed {
                VerificationOutcome::Failed
            } else {
                VerificationOutcome::Unverifiable
            };
            let detail = if turn.evidence.detail.is_empty() {
                "No reliable, fresh verification run was observed in the Coder's turn.".to_owned()
            } else {
                turn.evidence.detail.clone()
            };
            mission.verifications.push(VerificationRecord {
                id,
                assignment_id,
                commands: Vec::new(),
                outcome,
                source: Some(EvidenceSource::ForegroundTool),
                exit_codes: Vec::new(),
                implementation_digest: turn.digest.clone(),
                detail,
                started_at_ms: now_ms,
                finished_at_ms: Some(now_ms),
            });
            mission.metrics.verification_runs += 1;
            verification_failed(mission, assignment_id, id, policy, now_ms, out);
            return;
        }
    }
    proceed_to_review(mission, assignment_id, after_decision, policy, now_ms, out);
}

fn start_verification(
    mission: &mut Mission,
    assignment_id: u64,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let id = mission.allocate_id();
    mission.verifications.push(VerificationRecord {
        id,
        assignment_id,
        commands: policy.verification_commands.clone(),
        outcome: VerificationOutcome::Unverifiable,
        source: None,
        exit_codes: Vec::new(),
        implementation_digest: String::new(),
        detail: String::new(),
        started_at_ms: now_ms,
        finished_at_ms: None,
    });
    mission.metrics.verification_runs += 1;
    mission.phase = Phase::Verifying;
    mission.inflight = None;
    if mission.paused_by_operator {
        // Resume runs it.
        out.push(Action::Wait);
        return;
    }
    out.push(Action::RunVerification {
        verification_id: id,
        assignment_id,
        commands: policy.verification_commands.clone(),
    });
}

/// Verification passed (or is not required): review, or finish.
fn proceed_to_review(
    mission: &mut Mission,
    assignment_id: u64,
    after_decision: bool,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let (review_rounds, approved_digest, verified_digest) = mission
        .assignment(assignment_id)
        .map(|a| {
            (
                a.review_rounds,
                a.approved_digest.clone(),
                a.verified_digest.clone(),
            )
        })
        .unwrap_or_default();
    // The Lead says per decision whether the Advisor checks the outcome; the
    // configured review of every assignment stands either way.
    let after_decision = after_decision
        && mission
            .assignment(assignment_id)
            .and_then(|a| a.decisions.last())
            .and_then(|id| mission.decision(*id))
            .map_or(policy.verify_lead_decisions, |d| d.advisor_verifies);
    let wants_review = after_decision || policy.review_each_assignment;
    let already_approved = approved_digest.is_some()
        && verified_digest.is_some()
        && approved_digest == verified_digest;
    if !wants_review || already_approved {
        finish_assignment(mission, assignment_id, policy, now_ms, out);
        return;
    }
    let purpose = if after_decision {
        ReviewPurpose::DecisionVerification
    } else if review_rounds == 0 {
        ReviewPurpose::Completion
    } else {
        ReviewPurpose::Revision
    };
    issue(
        mission,
        DispatchKind::AdvisorReview {
            assignment_id,
            round: review_rounds + 1,
            purpose,
        },
        now_ms,
        out,
    );
}

/// Marks the assignment done, records progress, makes a checkpoint when
/// authorized, and moves on.
fn finish_assignment(
    mission: &mut Mission,
    assignment_id: u64,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let reported_phases = mission
        .assignment(assignment_id)
        .map(|a| a.reported_phase_completions.clone())
        .unwrap_or_default();
    let (is_temporary, origin, title) = {
        let Some(assignment) = mission.assignment_mut(assignment_id) else {
            return;
        };
        assignment.status = AssignmentStatus::Done;
        assignment.completed_at_ms = Some(now_ms);
        for finding in &mut assignment.open_blocking {
            if finding.status == FindingStatus::Open {
                finding.status = FindingStatus::Resolved;
            }
        }
        (
            assignment.is_temporary(),
            assignment.origin.clone(),
            assignment.title.clone(),
        )
    };
    // A dispute that evidence settled, with no decision needed, ends here.
    for dispute in &mut mission.disputes {
        if dispute.assignment_id == assignment_id && dispute.status == DisputeStatus::Open {
            dispute.status = DisputeStatus::Resolved;
            dispute.closed_at_ms = Some(now_ms);
            mission.metrics.disputes_resolved_autonomously += 1;
        }
    }
    // Findings this assignment resolved.
    let resolved: Vec<u64> = mission
        .assignment(assignment_id)
        .map(|a| a.open_blocking.iter().map(|f| f.id).collect())
        .unwrap_or_default();
    for finding in &mut mission.findings {
        if resolved.contains(&finding.id) && finding.status == FindingStatus::Open {
            finding.status = FindingStatus::Resolved;
        }
    }
    // The phase this assignment was for, and any phase the Coder reported
    // complete while on it, are done now that the work is approved.
    let mut done_phases: Vec<String> = reported_phases;
    if let Some(AssignmentOrigin::RoadmapPhase { phase_id }) = &origin
        && !done_phases.contains(phase_id)
    {
        done_phases.push(phase_id.clone());
    }
    if let Some(roadmap) = mission.roadmap.as_mut() {
        for phase_id in &done_phases {
            if let Some(phase) = roadmap.phases.iter_mut().find(|p| &p.id == phase_id)
                && phase.status != RoadmapPhaseStatus::Completed
            {
                phase.status = RoadmapPhaseStatus::Completed;
                phase.completed_by_assignment = Some(assignment_id);
            }
        }
    }
    mission.metrics.assignments_completed += 1;
    if is_temporary {
        mission.metrics.temporary_assignments_completed += 1;
    } else {
        mission.assignments_since_audit += 1;
    }
    mission.note(format!("Assignment done: {title}"));
    if mission.authorization.git_mode.commits_locally() {
        // `begin_next` asks for the checkpoint first; its result arrives as
        // an input and the next assignment starts then.
        mission.inflight = None;
        mission.pending_checkpoint = Some(assignment_id);
    }
    begin_next(mission, policy, now_ms, out);
}

// ---------------------------------------------------------------------------
// Verification results

fn verification_finished(
    mission: &mut Mission,
    result: VerificationResult,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let Some(record) = mission.verification_mut(result.verification_id) else {
        mission.note(format!(
            "Ignored a verification result for unknown record {}.",
            result.verification_id
        ));
        return;
    };
    if record.finished_at_ms.is_some() {
        return;
    }
    record.outcome = result.outcome;
    record.exit_codes = result.exit_codes.clone();
    record.detail = clip(&result.detail, 4_000);
    record.implementation_digest = result.digest.clone();
    record.source = result.source.clone();
    record.finished_at_ms = Some(now_ms);
    let assignment_id = record.assignment_id;
    match result.outcome {
        VerificationOutcome::Passed => {
            if let Some(assignment) = mission.assignment_mut(assignment_id) {
                assignment.verified_by = Some(result.verification_id);
                assignment.verified_digest = Some(result.digest.clone());
                assignment.verification_failures = 0;
            }
            let after_decision = mission
                .assignment(assignment_id)
                .and_then(|a| a.decisions.last())
                .is_some_and(|decision_id| {
                    mission
                        .decision(*decision_id)
                        .is_some_and(|d| d.verdict.directs_coder())
                })
                && mission
                    .assignment(assignment_id)
                    .is_some_and(|a| a.approved_digest.is_none() || a.review_rounds == 0)
                && mission
                    .assignment(assignment_id)
                    .is_some_and(|a| a.turns_at_last_decision > 0);
            proceed_to_review(mission, assignment_id, after_decision, policy, now_ms, out);
        }
        VerificationOutcome::Failed | VerificationOutcome::Unverifiable => {
            mission.metrics.verification_failures += 1;
            verification_failed(
                mission,
                assignment_id,
                result.verification_id,
                policy,
                now_ms,
                out,
            );
        }
    }
}

fn verification_failed(
    mission: &mut Mission,
    assignment_id: u64,
    verification_id: u64,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let failures = {
        let Some(assignment) = mission.assignment_mut(assignment_id) else {
            return;
        };
        assignment.verification_failures += 1;
        assignment.status = AssignmentStatus::InProgress;
        assignment.verification_failures
    };
    if failures >= policy.max_verification_failures {
        mission.note(format!(
            "Verification failed {failures} times in a row; asking the Engineering Lead."
        ));
        issue(
            mission,
            DispatchKind::LeadDecide {
                trigger: DecisionTrigger::VerificationFailure { assignment_id },
            },
            now_ms,
            out,
        );
        return;
    }
    issue(
        mission,
        DispatchKind::CoderFixVerification {
            assignment_id,
            verification_id,
        },
        now_ms,
        out,
    );
}

// ---------------------------------------------------------------------------
// Advisor results

fn advisor_returned(
    mission: &mut Mission,
    result: AdvisorResult,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    if stale(mission, &result.dispatch_id) {
        mission.note(format!(
            "Ignored an Advisor result for dispatch {} that is no longer in flight.",
            result.dispatch_id
        ));
        return;
    }
    let dispatch = mission.inflight.take().expect("checked above");
    record_usage(mission, Role::Advisor, &result.usage);
    mission.metrics.advisor_reviews += 1;
    mission.metrics.productive_ms += now_ms.saturating_sub(dispatch.started_at_ms).max(0) as u64;
    if result.verdict == AdvisorVerdict::Unavailable {
        mission.inflight = Some(dispatch.clone());
        role_failed(
            mission,
            &dispatch.id,
            Role::Advisor,
            FailureClass::Unknown,
            "the Advisor returned no usable review",
            None,
            policy,
            now_ms,
            out,
        );
        return;
    }
    role_succeeded(mission, Role::Advisor);
    match dispatch.kind.clone() {
        DispatchKind::AdvisorAudit => audit_returned(mission, result, policy, now_ms, out),
        DispatchKind::AdvisorReview {
            assignment_id,
            round,
            purpose,
        } => review_returned(
            mission,
            assignment_id,
            round,
            purpose,
            result,
            policy,
            now_ms,
            out,
        ),
        other => {
            mission.note(format!(
                "Ignored an Advisor result for a {} dispatch.",
                other.role().title()
            ));
            mission.inflight = Some(dispatch);
        }
    }
}

/// Records a review and its findings; returns the review id and the blocking
/// findings.
fn record_review(
    mission: &mut Mission,
    assignment_id: Option<u64>,
    purpose: ReviewPurpose,
    round: u32,
    result: &AdvisorResult,
    now_ms: i64,
) -> (u64, Vec<Finding>) {
    let review_id = mission.allocate_id();
    let mut finding_ids = Vec::new();
    let mut blocking = Vec::new();
    for (severity, text) in &result.findings {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let id = mission.allocate_id();
        let finding = Finding {
            id,
            severity: *severity,
            text: clip(text, 4_000),
            fingerprint: fingerprint(text),
            review_id,
            assignment_id,
            status: FindingStatus::Open,
            created_at_ms: now_ms,
        };
        finding_ids.push(id);
        if *severity == FindingSeverity::Blocking {
            blocking.push(finding.clone());
        }
        mission.findings.push(finding);
    }
    mission.reviews.push(Review {
        id: review_id,
        assignment_id,
        purpose,
        round,
        verdict: result.verdict,
        summary: clip(result.summary.trim(), 2_000),
        finding_ids,
        reviewer_provider: result.provider.clone(),
        reviewer_model: result.model.clone(),
        implementation_digest: (!result.digest.is_empty()).then(|| result.digest.clone()),
        created_at_ms: now_ms,
        journal_seq: result.journal_seq,
    });
    if let Some(id) = assignment_id
        && let Some(assignment) = mission.assignment_mut(id)
    {
        assignment.reviews.push(review_id);
        assignment.review_rounds = round;
    }
    (review_id, blocking)
}

#[allow(clippy::too_many_arguments)]
fn review_returned(
    mission: &mut Mission,
    assignment_id: u64,
    round: u32,
    purpose: ReviewPurpose,
    result: AdvisorResult,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let previous_blocking: Vec<String> = mission
        .assignment(assignment_id)
        .map(|a| {
            a.open_blocking
                .iter()
                .map(|f| f.fingerprint.clone())
                .collect()
        })
        .unwrap_or_default();
    let had_objection = !previous_blocking.is_empty();
    let (review_id, blocking) = record_review(
        mission,
        Some(assignment_id),
        purpose,
        round,
        &result,
        now_ms,
    );

    // Previous blocking findings are resolved unless raised again.
    let repeated: Vec<String> = blocking
        .iter()
        .filter(|f| previous_blocking.contains(&f.fingerprint))
        .map(|f| f.fingerprint.clone())
        .collect();
    if let Some(assignment) = mission.assignment_mut(assignment_id) {
        for finding in &mut assignment.open_blocking {
            if !repeated.contains(&finding.fingerprint) {
                finding.status = FindingStatus::Resolved;
            }
        }
        let resolved_ids: Vec<u64> = assignment
            .open_blocking
            .iter()
            .filter(|f| f.status == FindingStatus::Resolved)
            .map(|f| f.id)
            .collect();
        assignment
            .open_blocking
            .retain(|f| f.status != FindingStatus::Resolved);
        for finding in &mut mission.findings {
            if resolved_ids.contains(&finding.id) {
                finding.status = FindingStatus::Resolved;
            }
        }
    }

    let verdict = if result.verdict == AdvisorVerdict::Proceed && !blocking.is_empty() {
        mission.note(
            "The Advisor said proceed but listed blocking findings; the findings decide, so the Coder addresses them first.",
        );
        AdvisorVerdict::Revise
    } else {
        result.verdict
    };
    match verdict {
        AdvisorVerdict::Proceed => {
            if had_objection {
                mission.metrics.advisor_objections_resolved += 1;
            }
            if let Some(assignment) = mission.assignment_mut(assignment_id) {
                assignment.coder_disagreement = None;
            }
            finish_approved(mission, assignment_id, &result.digest, policy, now_ms, out);
        }
        AdvisorVerdict::Revise => {
            if blocking.is_empty() {
                // Only non-blocking and optional findings: recorded, not a
                // gate. The work proceeds.
                mission.note(
                    "The Advisor asked for revisions but raised no blocking finding; the findings are recorded and the assignment proceeds.",
                );
                finish_approved(mission, assignment_id, &result.digest, policy, now_ms, out);
                return;
            }
            mission.metrics.advisor_objections += 1;
            if let Some(assignment) = mission.assignment_mut(assignment_id) {
                for finding in &blocking {
                    if !assignment
                        .open_blocking
                        .iter()
                        .any(|f| f.fingerprint == finding.fingerprint)
                    {
                        assignment.open_blocking.push(finding.clone());
                    }
                }
                assignment.status = AssignmentStatus::Revising;
            }
            if !repeated.is_empty() {
                open_dispute(
                    mission,
                    assignment_id,
                    DisputeReason::RepeatedObjection,
                    Some(review_id),
                    String::new(),
                    now_ms,
                    out,
                );
                return;
            }
            if round > policy.max_revision_rounds {
                open_dispute(
                    mission,
                    assignment_id,
                    DisputeReason::StalledRevisions,
                    Some(review_id),
                    String::new(),
                    now_ms,
                    out,
                );
                return;
            }
            issue(
                mission,
                DispatchKind::CoderRevise {
                    assignment_id,
                    review_id,
                },
                now_ms,
                out,
            );
        }
        AdvisorVerdict::Escalate => {
            mission.metrics.advisor_objections += 1;
            if let Some(assignment) = mission.assignment_mut(assignment_id) {
                for finding in &blocking {
                    if !assignment
                        .open_blocking
                        .iter()
                        .any(|f| f.fingerprint == finding.fingerprint)
                    {
                        assignment.open_blocking.push(finding.clone());
                    }
                }
            }
            open_dispute(
                mission,
                assignment_id,
                DisputeReason::AdvisorEscalation,
                Some(review_id),
                String::new(),
                now_ms,
                out,
            );
        }
        AdvisorVerdict::AuthorizationConcern => {
            // The Lead weighs it: a genuine boundary becomes a human request;
            // a technical matter gets a technical decision.
            open_dispute(
                mission,
                assignment_id,
                DisputeReason::AuthorizationConcern,
                Some(review_id),
                String::new(),
                now_ms,
                out,
            );
        }
        AdvisorVerdict::Unavailable => unreachable!("handled before dispatching on kind"),
    }
}

/// The Advisor approved the work as it was at `digest`. If that is not what
/// was verified, the files changed in between and are verified again first.
fn finish_approved(
    mission: &mut Mission,
    assignment_id: u64,
    digest: &str,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let mut changed = false;
    if let Some(assignment) = mission.assignment_mut(assignment_id) {
        assignment.approved_digest = Some(digest.to_owned());
        changed = !digest.is_empty()
            && assignment
                .verified_digest
                .as_deref()
                .is_some_and(|verified| !verified.is_empty() && verified != digest);
        if changed {
            assignment.status = AssignmentStatus::Claimed;
        }
    }
    if changed && policy.verification_required && !policy.verification_commands.is_empty() {
        mission.note(
            "The files changed between verification and review; verifying what was approved before finishing.",
        );
        start_verification(mission, assignment_id, policy, now_ms, out);
        return;
    }
    finish_assignment(mission, assignment_id, policy, now_ms, out);
}

fn audit_returned(
    mission: &mut Mission,
    mut result: AdvisorResult,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    // A concern stated only in prose is still a concern.
    if matches!(
        result.verdict,
        AdvisorVerdict::AuthorizationConcern | AdvisorVerdict::Escalate
    ) && !result
        .findings
        .iter()
        .any(|(severity, _)| *severity == FindingSeverity::Blocking)
        && !result.summary.trim().is_empty()
    {
        let concern = format!("{}: {}", result.verdict.as_str(), result.summary.trim());
        result.findings.push((FindingSeverity::Blocking, concern));
    }
    mission.metrics.audits += 1;
    mission.assignments_since_audit = 0;
    mission.last_audit_at_ms = Some(now_ms);
    let (review_id, blocking) =
        record_review(mission, None, ReviewPurpose::Audit, 1, &result, now_ms);
    let non_blocking = result
        .findings
        .iter()
        .filter(|(severity, _)| *severity != FindingSeverity::Blocking)
        .count();
    if blocking.is_empty() {
        mission.note(format!(
            "Independent audit found no blocking defects ({non_blocking} non-blocking or optional findings recorded)."
        ));
        begin_next(mission, policy, now_ms, out);
        return;
    }
    mission.note(format!(
        "Independent audit found {} blocking and {non_blocking} other findings; the Coder resolves the blocking ones before the parent mission continues.",
        blocking.len()
    ));
    let instructions = format!(
        "Resolve every blocking finding from independent audit review #{review_id}. Each one, with the Advisor's words:\n{}\n\nNon-blocking findings from the same audit are recorded in the mission and may be addressed when they serve the work, but they do not gate this assignment.",
        blocking
            .iter()
            .map(|f| format!("- [blocking] {}", f.text))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let id = open_temporary(
        mission,
        TemporaryKind::AuditFindings,
        AssignmentOrigin::Audit { review_id },
        format!("Resolve {} blocking audit findings", blocking.len()),
        instructions,
        now_ms,
    );
    if let Some(assignment) = mission.assignment_mut(id) {
        assignment.open_blocking = blocking
            .into_iter()
            .map(|mut f| {
                f.assignment_id = Some(id);
                f
            })
            .collect();
    }
    let ids: Vec<u64> = mission
        .assignment(id)
        .map(|a| a.open_blocking.iter().map(|f| f.id).collect())
        .unwrap_or_default();
    for finding in &mut mission.findings {
        if ids.contains(&finding.id) {
            finding.assignment_id = Some(id);
        }
    }
    issue(
        mission,
        DispatchKind::CoderWork {
            assignment_id: id,
            resumed: false,
        },
        now_ms,
        out,
    );
}

// ---------------------------------------------------------------------------
// Disputes and the Engineering Lead

fn open_dispute(
    mission: &mut Mission,
    assignment_id: u64,
    reason: DisputeReason,
    review_id: Option<u64>,
    coder_position: String,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let advisor_position = review_id
        .and_then(|id| mission.review(id))
        .map(|review| review.summary.clone())
        .unwrap_or_default();
    let fingerprints: Vec<String> = mission
        .assignment(assignment_id)
        .map(|a| {
            a.open_blocking
                .iter()
                .map(|f| f.fingerprint.clone())
                .collect()
        })
        .unwrap_or_default();
    let coder_position = if coder_position.is_empty() {
        mission
            .assignment(assignment_id)
            .map(|a| a.last_summary.clone())
            .unwrap_or_default()
    } else {
        coder_position
    };
    // A dispute the Lead wanted evidence for is still the same dispute when
    // the evidence did not settle it, and keeps count of its rounds.
    let open = mission
        .disputes
        .iter_mut()
        .find(|d| d.assignment_id == assignment_id && d.status == DisputeStatus::Open);
    let id = if let Some(dispute) = open {
        dispute.reason = reason;
        dispute.review_id = review_id;
        dispute.advisor_position = advisor_position;
        dispute.coder_position = coder_position;
        dispute.finding_fingerprints = fingerprints;
        dispute.id
    } else {
        let id = mission.allocate_id();
        mission.disputes.push(Dispute {
            id,
            assignment_id,
            reason,
            review_id,
            advisor_position,
            coder_position,
            finding_fingerprints: fingerprints,
            evidence_rounds: 0,
            status: DisputeStatus::Open,
            decision_id: None,
            opened_at_ms: now_ms,
            closed_at_ms: None,
        });
        mission.metrics.disputes += 1;
        id
    };
    if let Some(assignment) = mission.assignment_mut(assignment_id) {
        assignment.status = AssignmentStatus::Disputed;
    }
    mission.note(format!(
        "Technical dispute #{id} ({}) goes to the Engineering Lead.",
        reason.title()
    ));
    issue(
        mission,
        DispatchKind::LeadDecide {
            trigger: DecisionTrigger::Dispute { dispute_id: id },
        },
        now_ms,
        out,
    );
}

fn lead_returned(
    mission: &mut Mission,
    result: LeadResult,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    if stale(mission, &result.dispatch_id) {
        mission.note(format!(
            "Ignored an Engineering Lead result for dispatch {} that is no longer in flight.",
            result.dispatch_id
        ));
        return;
    }
    let dispatch = mission.inflight.take().expect("checked above");
    record_usage(mission, Role::Lead, &result.usage);
    mission.metrics.productive_ms += now_ms.saturating_sub(dispatch.started_at_ms).max(0) as u64;
    let DispatchKind::LeadDecide { trigger } = dispatch.kind.clone() else {
        mission.inflight = Some(dispatch);
        return;
    };
    let dispute_id = match &trigger {
        DecisionTrigger::Dispute { dispute_id } => Some(*dispute_id),
        _ => None,
    };
    // A Lead that keeps asking for evidence is not deciding. Past the bound
    // the result is not a decision at all.
    let evidence_exhausted = dispute_id
        .and_then(|id| mission.dispute(id))
        .is_some_and(|d| d.evidence_rounds >= policy.max_evidence_rounds);
    let verdict = if result.verdict == LeadVerdict::GatherAdditionalEvidence && evidence_exhausted {
        LeadVerdict::Unavailable
    } else {
        result.verdict
    };
    if verdict == LeadVerdict::Unavailable {
        mission.inflight = Some(dispatch.clone());
        role_failed(
            mission,
            &dispatch.id,
            Role::Lead,
            FailureClass::Unknown,
            "the Engineering Lead returned no valid decision",
            None,
            policy,
            now_ms,
            out,
        );
        return;
    }
    role_succeeded(mission, Role::Lead);
    mission.metrics.lead_decisions += 1;
    let assignment_id = trigger_assignment(mission, &trigger);
    let decision_id = mission.allocate_id();
    mission.decisions.push(LeadDecision {
        id: decision_id,
        trigger: Some(trigger.clone()),
        assignment_id,
        verdict,
        rationale: clip(result.rationale.trim(), 4_000),
        directives: result
            .directives
            .iter()
            .map(|d| clip(d.trim(), 2_000))
            .filter(|d| !d.is_empty())
            .collect(),
        advisor_verifies: result
            .advisor_verifies
            .unwrap_or(policy.verify_lead_decisions),
        lead_provider: result.provider.clone(),
        lead_model: result.model.clone(),
        created_at_ms: now_ms,
        journal_seq: result.journal_seq,
    });
    if let Some(id) = assignment_id
        && let Some(assignment) = mission.assignment_mut(id)
    {
        assignment.decisions.push(decision_id);
        assignment.turns_at_last_decision = assignment.coder_turns;
        assignment.idle_turns = 0;
        assignment.coder_disagreement = None;
    }
    mission.note(format!(
        "Engineering Lead decision #{decision_id}: {}",
        verdict.title()
    ));

    // Close the dispute unless the Lead wants evidence first.
    if let Some(dispute_id) = dispute_id
        && let Some(dispute) = mission.dispute_mut(dispute_id)
    {
        if verdict == LeadVerdict::GatherAdditionalEvidence {
            dispute.evidence_rounds += 1;
        } else {
            dispute.status = if verdict == LeadVerdict::RequestHumanAuthorization {
                DisputeStatus::EscalatedToHuman
            } else {
                DisputeStatus::Resolved
            };
            dispute.decision_id = Some(decision_id);
            dispute.closed_at_ms = Some(now_ms);
            if dispute.status == DisputeStatus::Resolved {
                mission.metrics.disputes_resolved_autonomously += 1;
            }
        }
    }

    match verdict {
        LeadVerdict::ContinueCurrentApproach => {
            // The Coder's approach stands. Blocking findings in dispute are
            // overruled; the assignment proceeds as if approved.
            if let Some(id) = assignment_id {
                let overruled: Vec<u64> = mission
                    .assignment_mut(id)
                    .map(|a| {
                        let ids = a.open_blocking.iter().map(|f| f.id).collect();
                        a.open_blocking.clear();
                        ids
                    })
                    .unwrap_or_default();
                for finding in &mut mission.findings {
                    if overruled.contains(&finding.id) {
                        finding.status = FindingStatus::Overruled;
                    }
                }
                match trigger {
                    DecisionTrigger::Dispute { .. } => {
                        // Verified work that the Lead upheld is complete.
                        // Work edited since it was verified is verified first.
                        let verified = mission.assignment(id).is_some_and(|a| {
                            a.verified_digest.as_ref().is_some_and(|verified| {
                                a.last_digest.is_empty() || *verified == a.last_digest
                            })
                        });
                        if verified || !policy.verification_required {
                            if let Some(a) = mission.assignment_mut(id) {
                                a.approved_digest = a.verified_digest.clone();
                            }
                            finish_assignment(mission, id, policy, now_ms, out);
                        } else if !policy.verification_commands.is_empty() {
                            if let Some(a) = mission.assignment_mut(id) {
                                a.status = AssignmentStatus::Claimed;
                                a.verification_failures = 0;
                                // The Lead upheld this very implementation.
                                a.approved_digest =
                                    Some(a.last_digest.clone()).filter(|d| !d.is_empty());
                            }
                            start_verification(mission, id, policy, now_ms, out);
                        } else {
                            issue(
                                mission,
                                DispatchKind::CoderDecision {
                                    assignment_id: id,
                                    decision_id,
                                },
                                now_ms,
                                out,
                            );
                        }
                    }
                    DecisionTrigger::VerificationFailure { .. } => {
                        let verification_id = mission
                            .verifications
                            .iter()
                            .rev()
                            .find(|v| v.assignment_id == id)
                            .map(|v| v.id)
                            .unwrap_or_default();
                        if let Some(a) = mission.assignment_mut(id) {
                            a.verification_failures = 0;
                        }
                        issue(
                            mission,
                            DispatchKind::CoderFixVerification {
                                assignment_id: id,
                                verification_id,
                            },
                            now_ms,
                            out,
                        );
                    }
                    _ => issue(
                        mission,
                        DispatchKind::CoderDecision {
                            assignment_id: id,
                            decision_id,
                        },
                        now_ms,
                        out,
                    ),
                }
            } else {
                begin_next(mission, policy, now_ms, out);
            }
        }
        LeadVerdict::AdoptAlternativeApproach
        | LeadVerdict::PerformCorrectiveWork
        | LeadVerdict::ResolveTechnicalDispute
        | LeadVerdict::GatherAdditionalEvidence => match assignment_id {
            Some(id) => {
                if let Some(a) = mission.assignment_mut(id) {
                    a.status = AssignmentStatus::InProgress;
                    a.verification_failures = 0;
                    if verdict != LeadVerdict::GatherAdditionalEvidence {
                        // The decision supersedes the open objections: they
                        // are addressed by the directed work.
                        for finding in &mut a.open_blocking {
                            finding.status = FindingStatus::Resolved;
                        }
                        let resolved: Vec<u64> = a.open_blocking.iter().map(|f| f.id).collect();
                        a.open_blocking.clear();
                        if !resolved.is_empty() {
                            mission.metrics.advisor_objections_resolved += 1;
                        }
                        for finding in &mut mission.findings {
                            if resolved.contains(&finding.id) {
                                finding.status = FindingStatus::Resolved;
                            }
                        }
                    }
                }
                issue(
                    mission,
                    DispatchKind::CoderDecision {
                        assignment_id: id,
                        decision_id,
                    },
                    now_ms,
                    out,
                );
            }
            None => begin_next(mission, policy, now_ms, out),
        },
        LeadVerdict::RepeatVerification => match assignment_id {
            Some(id) if !policy.verification_commands.is_empty() => {
                if let Some(a) = mission.assignment_mut(id) {
                    a.verification_failures = 0;
                    a.status = AssignmentStatus::Claimed;
                }
                start_verification(mission, id, policy, now_ms, out);
            }
            Some(id) => {
                let verification_id = mission
                    .verifications
                    .iter()
                    .rev()
                    .find(|v| v.assignment_id == id)
                    .map(|v| v.id)
                    .unwrap_or_default();
                if let Some(a) = mission.assignment_mut(id) {
                    a.verification_failures = 0;
                }
                issue(
                    mission,
                    DispatchKind::CoderFixVerification {
                        assignment_id: id,
                        verification_id,
                    },
                    now_ms,
                    out,
                );
            }
            None => begin_next(mission, policy, now_ms, out),
        },
        LeadVerdict::RecoverOperationalFailure => {
            mission.metrics.recovery_attempts += 1;
            mission.metrics.session_rotations += 1;
            out.push(Action::RotateSession {
                role: Role::Coder,
                reason: format!("Engineering Lead decision #{decision_id}: recover"),
            });
            match assignment_id {
                Some(id) => issue(
                    mission,
                    DispatchKind::CoderDecision {
                        assignment_id: id,
                        decision_id,
                    },
                    now_ms,
                    out,
                ),
                None => begin_next(mission, policy, now_ms, out),
            }
        }
        LeadVerdict::RequestHumanAuthorization => {
            let kind = result
                .human_kind
                .unwrap_or(HumanRequestKind::SafetyOrAuthorizationConcern);
            let mut request = HumanRequest {
                kind,
                summary: if result.rationale.trim().is_empty() {
                    format!(
                        "The Engineering Lead requests a human decision ({}).",
                        trigger_title(&trigger)
                    )
                } else {
                    clip(result.rationale.trim(), 2_000)
                },
                attempted: attempted_summary(mission, assignment_id),
                options: result.directives.clone(),
                assignment_id,
                decision_id: Some(decision_id),
                ..HumanRequest::default()
            };
            if request.options.is_empty() {
                request.options = vec![
                    "approve: authorize and continue".to_owned(),
                    "deny: do not authorize; the team continues within current boundaries"
                        .to_owned(),
                ];
            }
            request_human(mission, request, now_ms, out);
        }
        LeadVerdict::Stop => {
            let request = HumanRequest {
                kind: HumanRequestKind::UnrecoverableCondition,
                summary: if result.rationale.trim().is_empty() {
                    "The Engineering Lead judged the condition unrecoverable.".to_owned()
                } else {
                    clip(result.rationale.trim(), 2_000)
                },
                attempted: attempted_summary(mission, assignment_id),
                options: vec![
                    "approve: retry from the current state".to_owned(),
                    "abandon: end the mission".to_owned(),
                ],
                assignment_id,
                decision_id: Some(decision_id),
                ..HumanRequest::default()
            };
            request_human(mission, request, now_ms, out);
        }
        LeadVerdict::Unavailable => unreachable!("handled above"),
    }
}

fn trigger_title(trigger: &DecisionTrigger) -> String {
    match trigger {
        DecisionTrigger::Dispute { dispute_id } => format!("dispute #{dispute_id}"),
        DecisionTrigger::Stall { .. } => "stalled work".to_owned(),
        DecisionTrigger::VerificationFailure { .. } => "repeated verification failure".to_owned(),
        DecisionTrigger::BlockedClaim { .. } => "Coder blocked claim".to_owned(),
        DecisionTrigger::RecoveryExhausted { .. } => "exhausted recovery".to_owned(),
        DecisionTrigger::AuditDispute { .. } => "audit dispute".to_owned(),
    }
}

/// What the team already tried, for a human request.
fn attempted_summary(mission: &Mission, assignment_id: Option<u64>) -> Vec<String> {
    let mut attempted = Vec::new();
    if let Some(assignment) = assignment_id.and_then(|id| mission.assignment(id)) {
        attempted.push(format!(
            "Coder: {} turns, {} review rounds, {} verification failures on \"{}\"",
            assignment.coder_turns,
            assignment.review_rounds,
            assignment.verification_failures,
            clip(&assignment.title, 80)
        ));
        for decision_id in &assignment.decisions {
            if let Some(decision) = mission.decision(*decision_id) {
                attempted.push(format!(
                    "Engineering Lead decision #{}: {}",
                    decision.id,
                    decision.verdict.title()
                ));
            }
        }
    }
    for attempt in mission.recovery.iter().filter(|a| !a.resolved) {
        attempted.push(format!(
            "Recovery \"{}\" tried {} times",
            clip(&attempt.description, 80),
            attempt.attempts
        ));
    }
    attempted
}

// ---------------------------------------------------------------------------
// Provider failures and recovery

#[allow(clippy::too_many_arguments)]
fn role_failed(
    mission: &mut Mission,
    dispatch_id: &str,
    role: Role,
    class: FailureClass,
    detail: &str,
    retry_after_ms: Option<u64>,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    if stale(mission, dispatch_id) {
        mission.note(format!(
            "Ignored a {} failure for dispatch {dispatch_id} that is no longer in flight.",
            role.title()
        ));
        return;
    }
    if mission.paused_by_operator {
        // Stopped by the pause, or failed while paused: the same dispatch is
        // tried again when the operator resumes.
        out.push(Action::Wait);
        return;
    }
    let mut dispatch = mission.inflight.take().expect("checked above");
    mission.accounting.usage_mut(role).failed_calls += 1;
    mission.metrics.recovery_attempts += 1;
    mission.phase = Phase::Recovering;
    mission.recovery_note = Some(format!("{}: {}", role.title(), clip(detail, 200)));
    let transient = matches!(class, FailureClass::Transient | FailureClass::Unknown);
    let retries_so_far = mission.roles.retries.get(&role).copied().unwrap_or(0);
    if transient && retries_so_far < policy.max_dispatch_retries {
        let retries = retries_so_far + 1;
        mission.roles.retries.insert(role, retries);
        let backoff = retry_after_ms.unwrap_or(policy.retry_backoff_ms << (retries - 1).min(6));
        dispatch.attempts += 1;
        mission.inflight = Some(dispatch.clone());
        mission.note(format!(
            "{} failed ({}); retrying in {} s (attempt {}/{}).",
            role.title(),
            clip(detail, 120),
            backoff / 1000,
            retries,
            policy.max_dispatch_retries
        ));
        out.push(Action::RetryDispatch {
            dispatch,
            after_ms: backoff,
        });
        return;
    }
    // Retries are spent, or the failure is not transient: the next
    // authorized fallback for this role, if any.
    mission.roles.retries.insert(role, 0);
    let configured = policy.fallbacks.get(&role).copied().unwrap_or(0);
    let index = mission.roles.fallback_index.entry(role).or_default();
    if *index < configured {
        *index += 1;
        let index = *index;
        mission.metrics.fallback_switches += 1;
        recovery_attempt(
            mission,
            &format!("fallback:{}:{index}", role.as_str()),
            &format!("{} switched to fallback {index}", role.title()),
            now_ms,
        );
        mission.note(format!(
            "{} is unavailable ({}); switching to authorized fallback {index}.",
            role.title(),
            clip(detail, 120)
        ));
        out.push(Action::UseFallback { role, index });
        dispatch.attempts = 0;
        dispatch.started_at_ms = now_ms;
        mission.inflight = Some(dispatch.clone());
        mission.phase = phase_for(&dispatch.kind);
        out.push(Action::Dispatch(dispatch));
        return;
    }
    // Nothing authorized is left. This is a real infrastructure blocker.
    mission.inflight = Some(dispatch);
    let kind = match class {
        FailureClass::Authentication => HumanRequestKind::MissingCredentials,
        _ => HumanRequestKind::UnavailableInfrastructure,
    };
    let request = HumanRequest {
        kind,
        summary: format!(
            "The {} model is unavailable and no authorized fallback remains ({}). Mission state is preserved; the work resumes when the role is available again.",
            role.title(),
            clip(detail, 300)
        ),
        attempted: {
            let mut attempted = vec![format!(
                "{} retried {} times with backoff",
                role.title(),
                policy.max_dispatch_retries
            )];
            if configured > 0 {
                attempted.push(format!("{configured} configured fallback(s) tried"));
            }
            attempted
        },
        options: vec![
            "approve: retry the configured models from the primary".to_owned(),
            "configure another model or fallback for the role, then approve".to_owned(),
        ],
        assignment_id: mission.current_assignment,
        ..HumanRequest::default()
    };
    request_human(mission, request, now_ms, out);
}

/// A role answered: failures before this one are history, so later ones get
/// the whole retry allowance.
fn role_succeeded(mission: &mut Mission, role: Role) {
    mission.roles.retries.remove(&role);
    mission.recovery_note = None;
}

fn phase_for(kind: &DispatchKind) -> Phase {
    match kind.role() {
        Role::Coder => Phase::Working,
        Role::Advisor => Phase::Reviewing,
        Role::Lead => Phase::ResolvingDispute,
    }
}

/// Counts an attempt at one kind of recovery and returns how many times it
/// has now been tried.
fn recovery_attempt(
    mission: &mut Mission,
    fingerprint: &str,
    description: &str,
    now_ms: i64,
) -> u32 {
    if let Some(attempt) = mission
        .recovery
        .iter_mut()
        .find(|a| a.fingerprint == fingerprint)
    {
        attempt.attempts += 1;
        attempt.last_at_ms = now_ms;
        attempt.resolved = false;
        return attempt.attempts;
    }
    mission.recovery.push(RecoveryAttempt {
        fingerprint: fingerprint.to_owned(),
        description: description.to_owned(),
        attempts: 1,
        last_at_ms: now_ms,
        resolved: false,
    });
    1
}

fn job_finished(
    mission: &mut Mission,
    job_id: &str,
    succeeded: bool,
    detail: &str,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    let was_waiting = mission.waiting_for_jobs.iter().any(|id| id == job_id);
    mission.waiting_for_jobs.retain(|id| id != job_id);
    mission.note(format!(
        "Background job {job_id} {}{}",
        if succeeded { "finished" } else { "failed" },
        if detail.is_empty() {
            String::new()
        } else {
            format!(": {}", clip(detail, 160))
        }
    ));
    // Only a job the mission was held up by moves it on. One that ends while
    // verification runs, or while the human is asked, changes nothing.
    if !was_waiting
        || !mission.waiting_for_jobs.is_empty()
        || mission.inflight.is_some()
        || matches!(mission.phase, Phase::Verifying | Phase::AwaitingHuman)
    {
        out.push(Action::Wait);
        return;
    }
    match mission
        .current_assignment
        .filter(|id| mission.assignment(*id).is_some_and(|a| a.status.is_open()))
    {
        Some(id) => continue_assignment(mission, id, now_ms, out),
        None => begin_next(mission, policy, now_ms, out),
    }
}

#[allow(clippy::too_many_arguments)]
fn checkpoint_finished(
    mission: &mut Mission,
    assignment_id: u64,
    ok: bool,
    commit_sha: String,
    short_sha: String,
    message: String,
    detail: &str,
    needs_remediation: bool,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    mission.pending_checkpoint = None;
    if ok {
        if let Some(attempt) = mission
            .recovery
            .iter_mut()
            .find(|a| a.fingerprint == "checkpoint")
        {
            attempt.resolved = true;
            attempt.attempts = 0;
        }
        if commit_sha.is_empty()
            || mission
                .checkpoints
                .iter()
                .any(|c| c.commit_sha == commit_sha)
        {
            mission.note("Nothing new to commit; no checkpoint was needed.");
            begin_next(mission, policy, now_ms, out);
            return;
        }
        let verification_id = mission
            .assignment(assignment_id)
            .and_then(|a| a.verified_by);
        mission.checkpoints.push(Checkpoint {
            commit_sha,
            short_sha: short_sha.clone(),
            message,
            assignment_id: Some(assignment_id),
            verification_id,
            published: false,
            created_at_ms: now_ms,
        });
        mission.metrics.checkpoints += 1;
        mission.note(format!("Local checkpoint {short_sha} created."));
        begin_next(mission, policy, now_ms, out);
        return;
    }
    let attempts = recovery_attempt(mission, "checkpoint", "local Git checkpoint", now_ms);
    mission.note(format!(
        "Local checkpoint not created ({}); engineering continues and the next checkpoint includes this work.",
        clip(detail, 200)
    ));
    if needs_remediation && attempts <= policy.max_identical_recovery_attempts {
        let id = open_temporary(
            mission,
            TemporaryKind::CheckpointRemediation,
            AssignmentOrigin::Operator,
            "Make the worktree committable".to_owned(),
            format!(
                "A local Git checkpoint of verified work could not be created: {}\n\nRemove secret material from the worktree or separate human-authored changes from agent changes so the checkpoint can be made. Do not rewrite history. Do not commit credentials.",
                detail.trim()
            ),
            now_ms,
        );
        issue(
            mission,
            DispatchKind::CoderWork {
                assignment_id: id,
                resumed: false,
            },
            now_ms,
            out,
        );
        return;
    }
    begin_next(mission, policy, now_ms, out);
}

// ---------------------------------------------------------------------------
// Restart, operator commands and human decisions

fn restart(mission: &mut Mission, policy: &Policy, now_ms: i64, out: &mut Vec<Action>) {
    if mission.paused_by_operator || mission.phase == Phase::AwaitingHuman {
        out.push(Action::Wait);
        return;
    }
    if mission.inflight.is_some() {
        mission.note("Restarted with work in flight; resuming the same dispatch.");
    }
    carry_on(mission, true, policy, now_ms, out);
}

/// Goes on from wherever the record says the mission is. `interrupted` is
/// passed to [`resume_inflight`].
fn carry_on(
    mission: &mut Mission,
    interrupted: bool,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    if mission.phase == Phase::AwaitingHuman {
        out.push(Action::Wait);
        return;
    }
    if mission.phase == Phase::Verifying {
        // A verification that never finished must run again; the result it
        // might have had is unknown, and unknown is not passed.
        if let Some((id, assignment_id, commands)) = mission
            .verifications
            .iter()
            .rev()
            .find(|v| v.finished_at_ms.is_none())
            .map(|v| (v.id, v.assignment_id, v.commands.clone()))
        {
            if commands.is_empty() {
                if let Some(v) = mission.verification_mut(id) {
                    v.finished_at_ms = Some(now_ms);
                    v.detail = "interrupted by a restart".to_owned();
                }
                start_verification(mission, assignment_id, policy, now_ms, out);
            } else {
                out.push(Action::RunVerification {
                    verification_id: id,
                    assignment_id,
                    commands,
                });
            }
            return;
        }
    }
    if mission.inflight.is_some() {
        resume_inflight(mission, interrupted, policy, now_ms, out);
        return;
    }
    begin_next(mission, policy, now_ms, out);
}

fn operator(
    mission: &mut Mission,
    command: OperatorCommand,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    match command {
        OperatorCommand::Pause { note } => {
            mission.paused_by_operator = true;
            mission.pause_note = (!note.trim().is_empty()).then(|| note.trim().to_owned());
            mission.note("Paused by the operator. In-flight work stops; nothing is lost.");
            out.push(Action::Wait);
        }
        OperatorCommand::Resume => {
            if !mission.paused_by_operator {
                // Whatever is in flight keeps running; sending it again would
                // pay for the same work twice.
                mission.note("The mission is not paused; nothing to resume.");
                out.push(Action::Wait);
                return;
            }
            mission.paused_by_operator = false;
            mission.pause_note = None;
            mission.note("Resumed by the operator.");
            carry_on(mission, false, policy, now_ms, out);
        }
        OperatorCommand::Abandon { note } => {
            mission.phase = Phase::Abandoned;
            mission.inflight = None;
            mission.pause_note = (!note.trim().is_empty()).then(|| note.trim().to_owned());
            mission.note("Mission abandoned by the operator.");
            out.push(Action::Ended(Phase::Abandoned));
        }
        OperatorCommand::Decide {
            request_id,
            decision,
        } => human_decided(mission, request_id, decision, policy, now_ms, out),
    }
}

fn request_human(
    mission: &mut Mission,
    mut request: HumanRequest,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    request.id = mission.allocate_id();
    request.created_at_ms = now_ms;
    mission.metrics.human_requests += 1;
    mission.phase = Phase::AwaitingHuman;
    mission.note(format!(
        "Human decision required ({}): {}",
        request.kind.title(),
        clip(&request.summary, 200)
    ));
    mission.human_request = Some(request.clone());
    out.push(Action::RequestHuman(request));
}

fn human_decided(
    mission: &mut Mission,
    request_id: u64,
    decision: HumanDecision,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    // Checked before it is taken: a mistyped id must not lose the request.
    let Some(mut request) = mission.human_request.take_if(|r| r.id == request_id) else {
        mission.note(format!("No outstanding human request #{request_id}."));
        out.push(Action::Wait);
        return;
    };
    request.decision = Some(decision.clone());
    request.decided_at_ms = Some(now_ms);
    let kind = request.kind;
    let assignment_id = request.assignment_id;
    mission.metrics.human_decisions += 1;
    mission.resolved_human_requests.push(request.clone());
    mission.phase = Phase::Working;
    mission.recovery_note = None;
    match decision {
        HumanDecision::Abandon { .. } => {
            mission.phase = Phase::Abandoned;
            mission.inflight = None;
            out.push(Action::Ended(Phase::Abandoned));
        }
        HumanDecision::Approve { note } => {
            match kind {
                HumanRequestKind::ScopeExpansion
                | HumanRequestKind::ExternalAction
                | HumanRequestKind::DestructiveAction => {
                    mission.authorization.approved_actions.insert(
                        format!("request-{request_id}"),
                        if note.trim().is_empty() {
                            request.summary.clone()
                        } else {
                            note.trim().to_owned()
                        },
                    );
                    mission.authorization.revision += 1;
                }
                HumanRequestKind::UnavailableInfrastructure
                | HumanRequestKind::MissingCredentials => {
                    mission.roles.fallback_index.clear();
                    mission.roles.retries.clear();
                }
                _ => {}
            }
            // The human authorized; the Coder hears it and continues.
            direct_coder_after_human(mission, assignment_id, request_id, policy, now_ms, out);
        }
        HumanDecision::Deny { note } => {
            if matches!(kind, HumanRequestKind::ScopeExpansion) {
                mission.authorization.rejected_expansions.insert(
                    format!("request-{request_id}"),
                    if note.trim().is_empty() {
                        request.summary.clone()
                    } else {
                        note.trim().to_owned()
                    },
                );
                mission.authorization.revision += 1;
            }
            if matches!(kind, HumanRequestKind::UnrecoverableCondition) {
                mission.phase = Phase::Abandoned;
                mission.inflight = None;
                out.push(Action::Ended(Phase::Abandoned));
                return;
            }
            direct_coder_after_human(mission, assignment_id, request_id, policy, now_ms, out);
        }
        HumanDecision::Direct { .. } => {
            direct_coder_after_human(mission, assignment_id, request_id, policy, now_ms, out);
        }
    }
}

fn direct_coder_after_human(
    mission: &mut Mission,
    assignment_id: Option<u64>,
    request_id: u64,
    policy: &Policy,
    now_ms: i64,
    out: &mut Vec<Action>,
) {
    // Whatever was in flight when the human was asked is superseded by the
    // human's word.
    let interrupted = mission.inflight.take();
    match assignment_id.filter(|id| mission.assignment(*id).is_some_and(|a| a.status.is_open())) {
        Some(id) => {
            if let Some(a) = mission.assignment_mut(id) {
                a.status = AssignmentStatus::InProgress;
                a.verification_failures = 0;
                a.idle_turns = 0;
            }
            mission.current_assignment = Some(id);
            issue(
                mission,
                DispatchKind::CoderHumanDirection {
                    assignment_id: id,
                    request_id,
                },
                now_ms,
                out,
            );
        }
        None => match interrupted {
            Some(dispatch) if !matches!(dispatch.kind, DispatchKind::LeadDecide { .. }) => {
                let dispatch_kind = dispatch.kind.clone();
                mission.inflight = Some(dispatch);
                if mission.paused_by_operator {
                    mission.phase = phase_for(&dispatch_kind);
                    out.push(Action::Wait);
                } else {
                    resume_inflight(mission, false, policy, now_ms, out);
                }
            }
            _ => begin_next(mission, policy, now_ms, out),
        },
    }
}

// ---------------------------------------------------------------------------
// Budgets and accounting

fn record_usage(mission: &mut Mission, role: Role, delta: &UsageDelta) {
    let usage = mission.accounting.usage_mut(role);
    usage.calls += delta.calls.max(1);
    usage.input_tokens += delta.input_tokens;
    usage.output_tokens += delta.output_tokens;
    // A subscription's calls are priced by the catalog too, but nobody is
    // billed for them, so they never count against a metered budget.
    if !delta.subscription && delta.metered_cost_usd.is_finite() && delta.metered_cost_usd > 0.0 {
        usage.metered_cost_usd += delta.metered_cost_usd;
    }
    usage.subscription = delta.subscription;
}

/// Whether dispatching `role` would exceed an authorized limit. Only the
/// human can raise one. A limit of $0 authorizes no metered spending at all:
/// the runtime refuses models that may incur charges, and a team on
/// subscriptions or coding-agent logins runs freely under it.
fn budget_block(mission: &Mission, role: Role) -> Option<HumanRequest> {
    let budget = &mission.authorization.budget;
    let total = mission.accounting.total_metered_usd();
    if let Some(max) = budget.max_spend_usd
        && total >= max
        && (max > 0.0 || total > 0.0)
    {
        return Some(HumanRequest {
            kind: HumanRequestKind::BudgetExhausted,
            summary: format!(
                "The authorized metered budget of ${max:.2} is spent (${total:.4} recorded). The mission is paused safely; raise the budget to continue."
            ),
            attempted: vec![
                "Accounting is complete through the last recorded dispatch.".to_owned(),
            ],
            options: vec![
                "raise the budget in the team configuration, then approve".to_owned(),
                "abandon the mission".to_owned(),
            ],
            assignment_id: mission.current_assignment,
            ..HumanRequest::default()
        });
    }
    let limits = budget.roles.get(&role)?;
    let usage = mission
        .accounting
        .roles
        .get(&role)
        .cloned()
        .unwrap_or_default();
    if let Some(max_calls) = limits.max_calls
        && usage.calls >= max_calls
    {
        return Some(HumanRequest {
            kind: HumanRequestKind::BudgetExhausted,
            summary: format!(
                "The {} has used its authorized {max_calls} calls. The mission is paused safely; raise the limit to continue.",
                role.title()
            ),
            attempted: Vec::new(),
            options: vec!["raise the limit, then approve".to_owned()],
            assignment_id: mission.current_assignment,
            ..HumanRequest::default()
        });
    }
    if let Some(max_spend) = limits.max_spend_usd
        && usage.metered_cost_usd >= max_spend
        && (max_spend > 0.0 || usage.metered_cost_usd > 0.0)
    {
        return Some(HumanRequest {
            kind: HumanRequestKind::BudgetExhausted,
            summary: format!(
                "The {} has spent its authorized ${max_spend:.2} (${:.4} recorded). The mission is paused safely.",
                role.title(),
                usage.metered_cost_usd
            ),
            attempted: Vec::new(),
            options: vec!["raise the limit, then approve".to_owned()],
            assignment_id: mission.current_assignment,
            ..HumanRequest::default()
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission::{Roadmap, RoadmapPhase, RoleLimits};

    fn mission() -> Mission {
        let mut mission = Mission::new("/w", "# Build the widget\nDo it well.", 1_000);
        mission.authorization.git_mode = crate::mission::GitMode::Manual;
        mission
    }

    fn policy() -> Policy {
        Policy {
            audit_every_assignments: 0,
            ..Policy::default()
        }
    }

    /// Builds the input from the mission's current state, then steps it.
    fn go(
        m: &mut Mission,
        make: impl FnOnce(&Mission) -> Input,
        p: &Policy,
        now: i64,
    ) -> Vec<Action> {
        let input = make(m);
        step(m, input, p, now)
    }

    fn inflight(mission: &Mission) -> Dispatch {
        mission.inflight.clone().expect("a dispatch in flight")
    }

    fn dispatched_role(actions: &[Action]) -> Option<Role> {
        actions.iter().find_map(|a| match a {
            Action::Dispatch(d) => Some(d.kind.role()),
            _ => None,
        })
    }

    fn turn(mission: &Mission, claim: Option<CompletionClaim>, digest: &str) -> CoderTurn {
        CoderTurn {
            dispatch_id: inflight(mission).id,
            summary: "did work".into(),
            claim,
            acted: true,
            files_changed: 1,
            evidence: TurnEvidence {
                fresh_passing: true,
                failed: false,
                detail: "cargo test: ok".into(),
            },
            digest: digest.into(),
            ..CoderTurn::default()
        }
    }

    fn advice(
        mission: &Mission,
        verdict: AdvisorVerdict,
        findings: &[(FindingSeverity, &str)],
        digest: &str,
    ) -> AdvisorResult {
        AdvisorResult {
            dispatch_id: inflight(mission).id,
            verdict,
            summary: "review".into(),
            findings: findings
                .iter()
                .map(|(s, t)| (*s, (*t).to_owned()))
                .collect(),
            provider: "p".into(),
            model: "m".into(),
            digest: digest.into(),
            ..AdvisorResult::default()
        }
    }

    fn decision(mission: &Mission, verdict: LeadVerdict, directives: &[&str]) -> LeadResult {
        LeadResult {
            dispatch_id: inflight(mission).id,
            verdict,
            rationale: "because".into(),
            directives: directives.iter().map(|d| (*d).to_owned()).collect(),
            provider: "lead".into(),
            model: "lm".into(),
            ..LeadResult::default()
        }
    }

    #[test]
    fn start_creates_the_objective_assignment_and_dispatches_the_coder() {
        let mut m = mission();
        let actions = go(&mut m, |_| Input::Start, &policy(), 1_001);
        assert_eq!(dispatched_role(&actions), Some(Role::Coder));
        assert_eq!(m.phase, Phase::Working);
        assert_eq!(m.assignments.len(), 1);
        assert_eq!(m.current().unwrap().status, AssignmentStatus::InProgress);
        assert_eq!(m.current().unwrap().instructions, m.objective);
    }

    #[test]
    fn advisor_revise_never_pauses_and_repeated_objection_goes_to_the_lead() {
        // Production failure: objection #99 paused the GoshDOS mission and was
        // "preserved" across resumes. Here the Advisor raises the same
        // blocking objection twice.
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        assert_eq!(
            m.phase,
            Phase::Reviewing,
            "verified by fresh evidence, now reviewing"
        );
        let a = go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Revise,
                    &[(
                        FindingSeverity::Blocking,
                        "The parser panics on empty input.",
                    )],
                    "d1",
                ))
            },
            &p,
            3,
        );
        assert_eq!(
            dispatched_role(&a),
            Some(Role::Coder),
            "revise goes back to the Coder"
        );
        assert_eq!(m.phase, Phase::Working);
        assert!(!m.paused_by_operator);
        assert!(m.human_request.is_none());
        assert!(matches!(
            inflight(&m).kind,
            DispatchKind::CoderRevise { .. }
        ));
        // The Coder revises and claims again; the Advisor repeats itself.
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d2")),
            &p,
            4,
        );
        let a = go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Revise,
                    &[(
                        FindingSeverity::Blocking,
                        "the parser PANICS on empty input",
                    )],
                    "d2",
                ))
            },
            &p,
            5,
        );
        assert_eq!(
            dispatched_role(&a),
            Some(Role::Lead),
            "identical objection is a dispute"
        );
        assert_eq!(m.phase, Phase::ResolvingDispute);
        assert_eq!(m.disputes.len(), 1);
        assert_eq!(m.disputes[0].reason, DisputeReason::RepeatedObjection);
        assert_eq!(m.metrics.human_requests, 0);
    }

    #[test]
    fn lead_decision_is_binding_coder_follows_and_advisor_verifies() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Escalate,
                    &[(FindingSeverity::Blocking, "Use a lock-free queue instead.")],
                    "d1",
                ))
            },
            &p,
            3,
        );
        assert_eq!(m.phase, Phase::ResolvingDispute);
        let a = go(
            &mut m,
            |m| {
                Input::LeadReturned(decision(
                    m,
                    LeadVerdict::PerformCorrectiveWork,
                    &["Keep the mutex; add a bounded channel for the hot path."],
                ))
            },
            &p,
            4,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert!(matches!(
            inflight(&m).kind,
            DispatchKind::CoderDecision { .. }
        ));
        assert_eq!(m.disputes[0].status, DisputeStatus::Resolved);
        assert_eq!(m.metrics.disputes_resolved_autonomously, 1);
        // The Coder carries it out; verification by fresh evidence; the
        // Advisor verifies the decision's outcome.
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d2")),
            &p,
            5,
        );
        assert_eq!(m.phase, Phase::Reviewing);
        assert!(matches!(
            inflight(&m).kind,
            DispatchKind::AdvisorReview {
                purpose: ReviewPurpose::DecisionVerification,
                ..
            }
        ));
        let a = go(
            &mut m,
            |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d2")),
            &p,
            6,
        );
        assert!(matches!(a.last(), Some(Action::Completed)));
        assert_eq!(m.phase, Phase::Completed);
        assert_eq!(m.metrics.human_requests, 0);
    }

    #[test]
    fn lead_continue_overrules_the_objection_and_completes_verified_work() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Escalate,
                    &[(FindingSeverity::Blocking, "Should use tabs.")],
                    "d1",
                ))
            },
            &p,
            3,
        );
        let a = go(
            &mut m,
            |m| Input::LeadReturned(decision(m, LeadVerdict::ContinueCurrentApproach, &[])),
            &p,
            4,
        );
        assert!(matches!(a.last(), Some(Action::Completed)));
        assert_eq!(
            m.findings
                .iter()
                .filter(|f| f.status == FindingStatus::Overruled)
                .count(),
            1
        );
    }

    #[test]
    fn non_blocking_findings_never_block_completion() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        let a = go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Revise,
                    &[
                        (FindingSeverity::NonBlocking, "Rename `x` to `count`."),
                        (FindingSeverity::Optional, "Consider a builder."),
                    ],
                    "d1",
                ))
            },
            &p,
            3,
        );
        assert!(matches!(a.last(), Some(Action::Completed)));
        assert_eq!(m.open_non_blocking_findings().count(), 2);
        assert_eq!(m.metrics.disputes, 0);
    }

    #[test]
    fn blocked_claim_goes_to_the_lead_not_the_human() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let a = go(
            &mut m,
            |m| {
                Input::CoderTurnEnded(turn(
                    m,
                    Some(CompletionClaim::Blocked {
                        reason: "Should I commit this?".into(),
                    }),
                    "d1",
                ))
            },
            &p,
            2,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Lead));
        assert!(m.human_request.is_none());
        let a = go(
            &mut m,
            |m| {
                Input::LeadReturned(decision(
                    m,
                    LeadVerdict::ContinueCurrentApproach,
                    &["Committing is authorized by git.mode; continue."],
                ))
            },
            &p,
            3,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert_eq!(m.metrics.human_requests, 0);
    }

    #[test]
    fn temporary_assignment_returns_to_the_parent() {
        let mut m = mission();
        m.roadmap = Some(Roadmap {
            documents: Vec::new(),
            phases: vec![
                RoadmapPhase {
                    id: "p1".into(),
                    title: "Phase 1".into(),
                    ..RoadmapPhase::default()
                },
                RoadmapPhase {
                    id: "p2".into(),
                    title: "Phase 2".into(),
                    ..RoadmapPhase::default()
                },
            ],
        });
        let p = Policy {
            audit_every_assignments: 1,
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        let parent = m.current_assignment.unwrap();
        // Finish phase 1.
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        go(
            &mut m,
            |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d1")),
            &p,
            3,
        );
        // An audit is due before phase 2 starts.
        assert!(matches!(inflight(&m).kind, DispatchKind::AdvisorAudit));
        let a = go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Revise,
                    &[
                        (
                            FindingSeverity::Blocking,
                            "Unchecked arithmetic in the allocator.",
                        ),
                        (FindingSeverity::NonBlocking, "Stale README section."),
                    ],
                    "d1",
                ))
            },
            &p,
            4,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        let fix = m.current().unwrap();
        assert!(fix.is_temporary());
        assert_ne!(fix.id, parent);
        assert_eq!(fix.open_blocking.len(), 1);
        assert_eq!(m.open_non_blocking_findings().count(), 1);
        // The fix completes and is approved; the parent mission continues
        // with phase 2, not a replacement mission.
        let fix_id = fix.id;
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d2")),
            &p,
            5,
        );
        go(
            &mut m,
            |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d2")),
            &p,
            6,
        );
        assert_eq!(m.assignment(fix_id).unwrap().status, AssignmentStatus::Done);
        let current = m.current().unwrap();
        assert!(!current.is_temporary());
        assert_eq!(current.title, "Phase 2");
        assert_eq!(
            m.roadmap.as_ref().unwrap().phases[0].status,
            RoadmapPhaseStatus::Completed
        );
        assert_eq!(m.id, m.id.clone(), "identity unchanged");
    }

    #[test]
    fn a_reported_phase_completion_reaches_the_roadmap_only_when_the_work_is_approved() {
        let mut m = mission();
        m.roadmap = Some(Roadmap {
            documents: Vec::new(),
            phases: vec![
                RoadmapPhase {
                    id: "p1".into(),
                    title: "Phase 1".into(),
                    ..RoadmapPhase::default()
                },
                RoadmapPhase {
                    id: "p2".into(),
                    title: "Phase 2".into(),
                    ..RoadmapPhase::default()
                },
                RoadmapPhase {
                    id: "p3".into(),
                    title: "Phase 3".into(),
                    ..RoadmapPhase::default()
                },
            ],
        });
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        // The Coder says phase 1 and phase 2 are done but does not claim
        // completion yet: the roadmap must not move on its word.
        go(
            &mut m,
            |m| {
                let mut t = turn(m, None, "d1");
                t.phase_completions = vec!["p1".into(), "p2".into()];
                Input::CoderTurnEnded(t)
            },
            &p,
            2,
        );
        let phases = &m.roadmap.as_ref().unwrap().phases;
        assert_eq!(phases[0].status, RoadmapPhaseStatus::InProgress);
        assert_eq!(phases[1].status, RoadmapPhaseStatus::Pending);
        // Claimed, verified, approved: both reported phases are done and the
        // next assignment is phase 3.
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d2")),
            &p,
            3,
        );
        go(
            &mut m,
            |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d2")),
            &p,
            4,
        );
        let phases = &m.roadmap.as_ref().unwrap().phases;
        assert_eq!(phases[0].status, RoadmapPhaseStatus::Completed);
        assert_eq!(phases[1].status, RoadmapPhaseStatus::Completed);
        assert_eq!(phases[2].status, RoadmapPhaseStatus::InProgress);
        assert_eq!(m.current().unwrap().title, "Phase 3");
    }

    #[test]
    fn mission_completes_when_the_roadmap_is_settled() {
        let mut m = mission();
        m.roadmap = Some(Roadmap {
            documents: Vec::new(),
            phases: vec![RoadmapPhase {
                id: "p1".into(),
                title: "Only phase".into(),
                ..RoadmapPhase::default()
            }],
        });
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        let a = go(
            &mut m,
            |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d1")),
            &p,
            3,
        );
        assert!(matches!(a.last(), Some(Action::Completed)));
        assert_eq!(m.phase, Phase::Completed);
    }

    #[test]
    fn managed_verification_runs_before_review_and_failures_loop_then_lead() {
        let mut m = mission();
        let p = Policy {
            verification_commands: vec!["cargo test".into()],
            max_verification_failures: 2,
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        let a = go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        let Some(Action::RunVerification {
            verification_id, ..
        }) = a.first()
        else {
            panic!("expected verification, got {a:?}");
        };
        assert_eq!(m.phase, Phase::Verifying);
        let a = go(
            &mut m,
            |_| {
                Input::VerificationFinished(VerificationResult {
                    verification_id: *verification_id,
                    outcome: VerificationOutcome::Failed,
                    exit_codes: vec![101],
                    detail: "2 tests failed".into(),
                    digest: "d1".into(),
                    source: None,
                })
            },
            &p,
            3,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert!(matches!(
            inflight(&m).kind,
            DispatchKind::CoderFixVerification { .. }
        ));
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d2")),
            &p,
            4,
        );
        let vid = m.verifications.last().unwrap().id;
        let a = go(
            &mut m,
            |_| {
                Input::VerificationFinished(VerificationResult {
                    verification_id: vid,
                    outcome: VerificationOutcome::Unverifiable,
                    detail: "exit status unknown".into(),
                    digest: "d2".into(),
                    ..VerificationResult::default()
                })
            },
            &p,
            5,
        );
        assert_eq!(
            dispatched_role(&a),
            Some(Role::Lead),
            "second failure reaches the bound"
        );
        assert_eq!(m.metrics.human_requests, 0);
        // The Lead directs a repeat; it passes; the Advisor reviews.
        let a = go(
            &mut m,
            |m| Input::LeadReturned(decision(m, LeadVerdict::RepeatVerification, &[])),
            &p,
            6,
        );
        assert!(matches!(a.first(), Some(Action::RunVerification { .. })));
        let vid = m.verifications.last().unwrap().id;
        let a = go(
            &mut m,
            |_| {
                Input::VerificationFinished(VerificationResult {
                    verification_id: vid,
                    outcome: VerificationOutcome::Passed,
                    digest: "d2".into(),
                    ..VerificationResult::default()
                })
            },
            &p,
            7,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Advisor));
    }

    #[test]
    fn transient_failure_retries_then_fallback_then_infrastructure_request() {
        let mut m = mission();
        let mut p = Policy {
            max_dispatch_retries: 1,
            ..policy()
        };
        p.fallbacks.insert(Role::Coder, 1);
        go(&mut m, |_| Input::Start, &p, 1);
        let id = inflight(&m).id;
        let a = go(
            &mut m,
            |_| Input::RoleFailed {
                dispatch_id: id.clone(),
                role: Role::Coder,
                class: FailureClass::Transient,
                detail: "429".into(),
                retry_after_ms: Some(2_000),
            },
            &p,
            2,
        );
        assert!(matches!(
            a.first(),
            Some(Action::RetryDispatch {
                after_ms: 2_000,
                ..
            })
        ));
        assert_eq!(m.phase, Phase::Recovering);
        let a = go(
            &mut m,
            |_| Input::RoleFailed {
                dispatch_id: id.clone(),
                role: Role::Coder,
                class: FailureClass::Transient,
                detail: "429 again".into(),
                retry_after_ms: None,
            },
            &p,
            3,
        );
        assert!(matches!(
            a.first(),
            Some(Action::UseFallback {
                role: Role::Coder,
                index: 1
            })
        ));
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert_eq!(m.phase, Phase::Working);
        let a = go(
            &mut m,
            |_| Input::RoleFailed {
                dispatch_id: id,
                role: Role::Coder,
                class: FailureClass::Exhausted,
                detail: "plan limit reached".into(),
                retry_after_ms: None,
            },
            &p,
            4,
        );
        assert!(
            matches!(a.first(), Some(Action::RequestHuman(r)) if r.kind == HumanRequestKind::UnavailableInfrastructure)
        );
        assert_eq!(m.phase, Phase::AwaitingHuman);
        // The human fixes the account and approves: the primary is retried
        // and the same mission and assignment continue.
        let request_id = m.human_request.as_ref().unwrap().id;
        let a = go(
            &mut m,
            |_| {
                Input::Operator(OperatorCommand::Decide {
                    request_id,
                    decision: HumanDecision::Approve {
                        note: String::new(),
                    },
                })
            },
            &p,
            5,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert_eq!(m.roles.fallback_index.get(&Role::Coder), None);
        assert_eq!(m.assignments.len(), 1);
    }

    #[test]
    fn budget_exhaustion_pauses_for_the_human_before_dispatching() {
        let mut m = mission();
        m.authorization.budget.roles.insert(
            Role::Coder,
            RoleLimits {
                max_calls: Some(1),
                max_spend_usd: None,
            },
        );
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let a = go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, None, "d1")),
            &p,
            2,
        );
        assert!(
            matches!(a.first(), Some(Action::RequestHuman(r)) if r.kind == HumanRequestKind::BudgetExhausted)
        );
        assert_eq!(m.phase, Phase::AwaitingHuman);
        assert!(m.inflight.is_none());
    }

    #[test]
    fn a_zero_metered_budget_does_not_block_an_unmetered_team() {
        let mut m = mission();
        m.authorization.budget.max_spend_usd = Some(0.0);
        let p = policy();
        let a = go(&mut m, |_| Input::Start, &p, 1);
        assert!(
            matches!(a.first(), Some(Action::Dispatch(_))),
            "a $0 budget with nothing metered must dispatch"
        );
        assert_ne!(m.phase, Phase::AwaitingHuman);
        // Anything metered recorded against a $0 budget is for the human.
        m.accounting.usage_mut(Role::Coder).metered_cost_usd = 0.01;
        let a = go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, None, "d1")),
            &p,
            2,
        );
        assert!(
            matches!(a.first(), Some(Action::RequestHuman(r)) if r.kind == HumanRequestKind::BudgetExhausted)
        );
        assert_eq!(m.phase, Phase::AwaitingHuman);
    }

    #[test]
    fn restart_with_inflight_work_resumes_the_same_dispatch_and_identity() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let before = inflight(&m);
        let id = m.id.clone();
        let a = go(&mut m, |_| Input::Restart, &p, 2);
        let Some(Action::Dispatch(after)) = a.first() else {
            panic!("expected dispatch, got {a:?}");
        };
        assert_eq!(after.id, before.id);
        assert_eq!(after.restarts, 1);
        assert_eq!(after.attempts, 0, "a restart is not a provider retry");
        assert!(
            matches!(after.kind, DispatchKind::CoderWork { resumed: false, .. }),
            "no turn happened yet, so the Coder begins rather than continues"
        );
        assert_eq!(m.id, id);
        // A stale result for an older dispatch is ignored.
        let a = go(
            &mut m,
            |_| {
                Input::CoderTurnEnded(CoderTurn {
                    dispatch_id: "dispatch-does-not-exist".into(),
                    ..CoderTurn::default()
                })
            },
            &p,
            3,
        );
        assert_eq!(a, vec![Action::Wait]);
        assert!(m.inflight.is_some());
    }

    #[test]
    fn restart_during_verification_reruns_it_rather_than_assuming() {
        let mut m = mission();
        let p = Policy {
            verification_commands: vec!["make test".into()],
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        assert_eq!(m.phase, Phase::Verifying);
        let a = go(&mut m, |_| Input::Restart, &p, 3);
        assert!(matches!(a.first(), Some(Action::RunVerification { .. })));
    }

    #[test]
    fn idle_turns_and_turn_bound_bring_in_the_lead_once_per_decision() {
        let mut m = mission();
        let p = Policy {
            max_idle_turns: 2,
            max_coder_turns_per_assignment: 3,
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        let mut idle = turn(&m, None, "d1");
        idle.acted = false;
        idle.files_changed = 0;
        go(&mut m, |_| Input::CoderTurnEnded(idle.clone()), &p, 2);
        assert_eq!(
            dispatched_role(&[inflight(&m)].map(Action::Dispatch)),
            Some(Role::Coder)
        );
        idle.dispatch_id = inflight(&m).id;
        let a = go(&mut m, |_| Input::CoderTurnEnded(idle), &p, 3);
        assert_eq!(dispatched_role(&a), Some(Role::Lead));
        let a = go(
            &mut m,
            |m| {
                Input::LeadReturned(decision(
                    m,
                    LeadVerdict::AdoptAlternativeApproach,
                    &["Start with the parser tests."],
                ))
            },
            &p,
            4,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        // Turns after the decision count from the decision.
        for i in 0..2 {
            let t = turn(&m, None, "d2");
            let a = go(&mut m, |_| Input::CoderTurnEnded(t), &p, 5 + i);
            assert_eq!(
                dispatched_role(&a),
                Some(Role::Coder),
                "turn {i} after decision"
            );
        }
        let t = turn(&m, None, "d2");
        let a = go(&mut m, |_| Input::CoderTurnEnded(t), &p, 9);
        assert_eq!(dispatched_role(&a), Some(Role::Lead), "bound reached again");
    }

    #[test]
    fn coder_waits_for_its_own_running_job_then_continues() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let mut t = turn(&m, None, "d1");
        t.running_jobs = vec!["bg-1".into()];
        let a = go(&mut m, |_| Input::CoderTurnEnded(t), &p, 2);
        assert_eq!(a, vec![Action::Wait]);
        assert!(m.inflight.is_none());
        let a = go(&mut m, |_| Input::Restart, &p, 3);
        assert_eq!(a, vec![Action::Wait], "a restart keeps waiting for the job");
        let a = go(
            &mut m,
            |_| Input::JobFinished {
                job_id: "bg-1".into(),
                succeeded: true,
                detail: "ok".into(),
            },
            &p,
            4,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
    }

    #[test]
    fn context_exhaustion_rotates_the_session_and_resumes_the_same_assignment() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let assignment = m.current_assignment.unwrap();
        let mut t = turn(&m, None, "d1");
        t.failure = Some(TurnFailure {
            class: FailureClass::Transient,
            context_exhausted: true,
            detail: "context window full".into(),
        });
        let a = go(&mut m, |_| Input::CoderTurnEnded(t), &p, 2);
        assert!(matches!(
            a.first(),
            Some(Action::RotateSession {
                role: Role::Coder,
                ..
            })
        ));
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert_eq!(m.current_assignment, Some(assignment));
        assert_eq!(m.metrics.session_rotations, 1);
    }

    #[test]
    fn lead_asking_for_evidence_twice_is_not_a_decision() {
        let mut m = mission();
        let mut p = policy();
        p.fallbacks.insert(Role::Lead, 0);
        p.max_dispatch_retries = 0;
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Escalate,
                    &[(FindingSeverity::Blocking, "Wrong algorithm.")],
                    "d1",
                ))
            },
            &p,
            3,
        );
        let a = go(
            &mut m,
            |m| {
                Input::LeadReturned(decision(
                    m,
                    LeadVerdict::GatherAdditionalEvidence,
                    &["Benchmark both."],
                ))
            },
            &p,
            4,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert_eq!(m.disputes[0].status, DisputeStatus::Open);
        assert_eq!(m.disputes[0].evidence_rounds, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d2")),
            &p,
            5,
        );
        // Verified; the Advisor reviews the decision outcome; it still objects
        // and escalates; the dispute reopens with the Lead.
        go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Escalate,
                    &[(FindingSeverity::Blocking, "Wrong algorithm.")],
                    "d2",
                ))
            },
            &p,
            6,
        );
        assert_eq!(
            dispatched_role(&[inflight(&m)].map(Action::Dispatch)),
            Some(Role::Lead)
        );
        // It is the same dispute, so this is the second request for evidence
        // on it.
        assert_eq!(m.disputes.len(), 1);
        let a = go(
            &mut m,
            |m| Input::LeadReturned(decision(m, LeadVerdict::GatherAdditionalEvidence, &[])),
            &p,
            7,
        );
        assert!(
            matches!(a.first(), Some(Action::RequestHuman(r)) if r.kind == HumanRequestKind::UnavailableInfrastructure),
            "no valid decision and no fallback is an infrastructure blocker, got {a:?}"
        );
    }

    #[test]
    fn operator_pause_holds_and_resume_reissues_the_dispatch() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let before = inflight(&m).id;
        let a = go(
            &mut m,
            |_| {
                Input::Operator(OperatorCommand::Pause {
                    note: "lunch".into(),
                })
            },
            &p,
            2,
        );
        assert_eq!(a, vec![Action::Wait]);
        assert_eq!(
            m.phase,
            Phase::Working,
            "the phase is kept; pause is a flag"
        );
        let a = go(&mut m, |_| Input::Restart, &p, 3);
        assert_eq!(a, vec![Action::Wait]);
        let a = go(&mut m, |_| Input::Operator(OperatorCommand::Resume), &p, 4);
        let Some(Action::Dispatch(d)) = a.first() else {
            panic!("{a:?}");
        };
        assert_eq!(d.id, before);
    }

    fn pause(m: &mut Mission, p: &Policy, now: i64) -> Vec<Action> {
        step(
            m,
            Input::Operator(OperatorCommand::Pause {
                note: String::new(),
            }),
            p,
            now,
        )
    }

    fn resume(m: &mut Mission, p: &Policy, now: i64) -> Vec<Action> {
        step(m, Input::Operator(OperatorCommand::Resume), p, now)
    }

    fn passed(m: &Mission, digest: &str) -> Input {
        Input::VerificationFinished(VerificationResult {
            verification_id: m.verifications.last().unwrap().id,
            outcome: VerificationOutcome::Passed,
            digest: digest.into(),
            ..VerificationResult::default()
        })
    }

    #[test]
    fn a_paused_mission_records_the_next_step_but_dispatches_nothing() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        pause(&mut m, &p, 2);
        // The turn that was running finishes with a claim.
        let a = go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            3,
        );
        assert_eq!(a, vec![Action::Wait], "no paid review while paused");
        assert_eq!(inflight(&m).kind.role(), Role::Advisor);
        // The review is sent on resume, once; resuming again sends nothing.
        let a = resume(&mut m, &p, 4);
        assert_eq!(dispatched_role(&a), Some(Role::Advisor));
        assert_eq!(resume(&mut m, &p, 5), vec![Action::Wait]);
    }

    #[test]
    fn pausing_never_costs_the_role_a_failure() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let id = inflight(&m).id;
        for round in 0..10 {
            pause(&mut m, &p, 10 + round * 3);
            let mut t = turn(&m, None, "");
            t.failure = Some(TurnFailure {
                class: FailureClass::Unknown,
                context_exhausted: false,
                detail: "aborted".into(),
            });
            let a = step(&mut m, Input::CoderTurnEnded(t), &p, 11 + round * 3);
            assert_eq!(a, vec![Action::Wait]);
            let a = resume(&mut m, &p, 12 + round * 3);
            assert_eq!(dispatched_role(&a), Some(Role::Coder));
        }
        assert_eq!(inflight(&m).id, id);
        assert_eq!(m.metrics.recovery_attempts, 0);
        assert!(m.roles.retries.is_empty());
    }

    #[test]
    fn resuming_during_verification_reruns_it_and_old_evidence_does_not_count() {
        let mut m = mission();
        let p = Policy {
            verification_commands: vec!["make test".into()],
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        go(&mut m, |m| passed(m, "d1"), &p, 3);
        go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Revise,
                    &[(FindingSeverity::Blocking, "missing bounds check")],
                    "d1",
                ))
            },
            &p,
            4,
        );
        let a = go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d2")),
            &p,
            5,
        );
        assert!(matches!(a.first(), Some(Action::RunVerification { .. })));
        assert_eq!(
            m.current().unwrap().verified_digest,
            None,
            "d1 passed, d2 has not"
        );
        pause(&mut m, &p, 6);
        let a = resume(&mut m, &p, 7);
        assert!(
            matches!(a.first(), Some(Action::RunVerification { .. })),
            "{a:?}"
        );
    }

    #[test]
    fn a_wrong_request_id_keeps_the_request() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| {
                Input::CoderTurnEnded(turn(
                    m,
                    Some(CompletionClaim::Blocked {
                        reason: "needs a key".into(),
                    }),
                    "d1",
                ))
            },
            &p,
            2,
        );
        go(
            &mut m,
            |m| Input::LeadReturned(decision(m, LeadVerdict::RequestHumanAuthorization, &[])),
            &p,
            3,
        );
        let id = m.human_request.as_ref().unwrap().id;
        let decide = |request_id| {
            Input::Operator(OperatorCommand::Decide {
                request_id,
                decision: HumanDecision::Approve {
                    note: String::new(),
                },
            })
        };
        assert_eq!(step(&mut m, decide(id + 100), &p, 4), vec![Action::Wait]);
        assert_eq!(m.human_request.as_ref().map(|r| r.id), Some(id));
        assert_eq!(m.phase, Phase::AwaitingHuman);
        let a = step(&mut m, decide(id), &p, 5);
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
    }

    #[test]
    fn a_success_restores_the_whole_retry_allowance() {
        let mut m = mission();
        let p = Policy {
            max_dispatch_retries: 1,
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        for now in 0..5 {
            let id = inflight(&m).id;
            let a = go(
                &mut m,
                |_| Input::RoleFailed {
                    dispatch_id: id,
                    role: Role::Coder,
                    class: FailureClass::Transient,
                    detail: "503".into(),
                    retry_after_ms: None,
                },
                &p,
                10 + now,
            );
            assert!(matches!(a.first(), Some(Action::RetryDispatch { .. })));
            go(
                &mut m,
                |m| Input::CoderTurnEnded(turn(m, None, "d1")),
                &p,
                20 + now,
            );
        }
        assert_eq!(m.metrics.human_requests, 0);
    }

    #[test]
    fn a_job_ending_during_verification_does_not_send_the_coder() {
        let mut m = mission();
        let p = Policy {
            verification_commands: vec!["make test".into()],
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        let a = go(
            &mut m,
            |_| Input::JobFinished {
                job_id: "bg-9".into(),
                succeeded: true,
                detail: String::new(),
            },
            &p,
            3,
        );
        assert_eq!(a, vec![Action::Wait]);
        assert_eq!(m.phase, Phase::Verifying);
    }

    #[test]
    fn files_changed_between_verification_and_review_are_verified_again() {
        let mut m = mission();
        let p = Policy {
            verification_commands: vec!["make test".into()],
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        go(&mut m, |m| passed(m, "d1"), &p, 3);
        let a = go(
            &mut m,
            |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d2")),
            &p,
            4,
        );
        assert!(
            matches!(a.first(), Some(Action::RunVerification { .. })),
            "{a:?}"
        );
        let a = go(&mut m, |m| passed(m, "d2"), &p, 5);
        assert_eq!(a, vec![Action::Completed], "d2 is verified and approved");
    }

    #[test]
    fn the_lead_upholding_unverified_edits_verifies_them_first() {
        let mut m = mission();
        let p = Policy {
            verification_commands: vec!["make test".into()],
            ..policy()
        };
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        go(&mut m, |m| passed(m, "d1"), &p, 3);
        go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Revise,
                    &[(FindingSeverity::Blocking, "wrong algorithm")],
                    "d1",
                ))
            },
            &p,
            4,
        );
        // The Coder edits, then disagrees instead of claiming.
        let mut t = turn(&m, None, "d2");
        t.disagreement = Some("the algorithm is right".into());
        go(&mut m, |_| Input::CoderTurnEnded(t), &p, 5);
        let a = go(
            &mut m,
            |m| Input::LeadReturned(decision(m, LeadVerdict::ContinueCurrentApproach, &[])),
            &p,
            6,
        );
        assert!(
            matches!(a.first(), Some(Action::RunVerification { .. })),
            "{a:?}"
        );
        let a = go(&mut m, |m| passed(m, "d2"), &p, 7);
        assert_eq!(a, vec![Action::Completed]);
    }

    #[test]
    fn proceed_with_a_blocking_finding_is_a_revision() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        let a = go(
            &mut m,
            |m| {
                Input::AdvisorReturned(advice(
                    m,
                    AdvisorVerdict::Proceed,
                    &[(FindingSeverity::Blocking, "loses data on error")],
                    "d1",
                ))
            },
            &p,
            3,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert!(matches!(
            inflight(&m).kind,
            DispatchKind::CoderRevise { .. }
        ));
    }

    #[test]
    fn endless_lead_decisions_on_one_assignment_reach_the_human() {
        let mut m = mission();
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        let mut now = 2;
        while m.phase != Phase::AwaitingHuman {
            assert!(now < 200, "never reached the human");
            go(
                &mut m,
                |m| {
                    Input::CoderTurnEnded(turn(
                        m,
                        Some(CompletionClaim::Blocked {
                            reason: "still stuck".into(),
                        }),
                        "d1",
                    ))
                },
                &p,
                now,
            );
            if m.phase == Phase::AwaitingHuman {
                break;
            }
            go(
                &mut m,
                |m| Input::LeadReturned(decision(m, LeadVerdict::PerformCorrectiveWork, &["x"])),
                &p,
                now + 1,
            );
            now += 2;
        }
        assert_eq!(m.decisions.len(), MAX_DECISIONS_PER_ASSIGNMENT);
        let id = m.human_request.as_ref().unwrap().id;
        let a = go(
            &mut m,
            |_| {
                Input::Operator(OperatorCommand::Decide {
                    request_id: id,
                    decision: HumanDecision::Approve {
                        note: String::new(),
                    },
                })
            },
            &p,
            now + 5,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
    }

    #[test]
    fn a_checkpoint_interrupted_by_a_pause_or_restart_is_still_made() {
        let mut m = mission();
        m.authorization.git_mode = crate::mission::GitMode::LocalCheckpoints;
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        let approval = Input::AdvisorReturned(advice(&m, AdvisorVerdict::Proceed, &[], "d1"));
        pause(&mut m, &p, 3);
        assert_eq!(step(&mut m, approval, &p, 4), vec![Action::Wait]);
        let a = resume(&mut m, &p, 5);
        assert!(
            matches!(a.first(), Some(Action::Checkpoint { .. })),
            "{a:?}"
        );
        // The process dies before the result arrives.
        let a = go(&mut m, |_| Input::Restart, &p, 6);
        let Some(Action::Checkpoint { assignment_id, .. }) = a.first() else {
            panic!("{a:?}");
        };
        let a = go(
            &mut m,
            |_| Input::CheckpointFinished {
                assignment_id: *assignment_id,
                ok: true,
                commit_sha: "abc".into(),
                short_sha: "abc".into(),
                message: "feat".into(),
                detail: String::new(),
                needs_remediation: false,
            },
            &p,
            7,
        );
        assert_eq!(a, vec![Action::Completed]);
        assert_eq!(m.checkpoints.len(), 1);
    }

    #[test]
    fn subscription_calls_never_consume_the_metered_budget() {
        let mut m = mission();
        record_usage(
            &mut m,
            Role::Advisor,
            &UsageDelta {
                calls: 1,
                metered_cost_usd: 3.0,
                subscription: true,
                ..UsageDelta::default()
            },
        );
        assert_eq!(m.accounting.total_metered_usd(), 0.0);
    }

    #[test]
    fn checkpoint_is_requested_after_verified_completion_and_failure_does_not_block() {
        let mut m = mission();
        m.authorization.git_mode = crate::mission::GitMode::LocalCheckpoints;
        m.roadmap = Some(Roadmap {
            documents: Vec::new(),
            phases: vec![
                RoadmapPhase {
                    id: "p1".into(),
                    title: "One".into(),
                    ..RoadmapPhase::default()
                },
                RoadmapPhase {
                    id: "p2".into(),
                    title: "Two".into(),
                    ..RoadmapPhase::default()
                },
            ],
        });
        let p = policy();
        go(&mut m, |_| Input::Start, &p, 1);
        go(
            &mut m,
            |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d1")),
            &p,
            2,
        );
        let a = go(
            &mut m,
            |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d1")),
            &p,
            3,
        );
        let Some(Action::Checkpoint { assignment_id, .. }) = a.first() else {
            panic!("{a:?}");
        };
        let a = go(
            &mut m,
            |_| Input::CheckpointFinished {
                assignment_id: *assignment_id,
                ok: false,
                commit_sha: String::new(),
                short_sha: String::new(),
                message: String::new(),
                detail: "nothing to commit".into(),
                needs_remediation: false,
            },
            &p,
            4,
        );
        assert_eq!(dispatched_role(&a), Some(Role::Coder));
        assert_eq!(m.current().unwrap().title, "Two");
        assert_eq!(m.metrics.human_requests, 0);
    }

    #[test]
    fn whole_scenario_asks_the_human_for_nothing_routine() {
        // A long run of routine events: reviews, revisions, a dispute, a
        // stall, a transient failure, a restart. No human request.
        let mut m = mission();
        m.roadmap = Some(Roadmap {
            documents: Vec::new(),
            phases: (1..=3)
                .map(|i| RoadmapPhase {
                    id: format!("p{i}"),
                    title: format!("Phase {i}"),
                    ..RoadmapPhase::default()
                })
                .collect(),
        });
        let mut p = policy();
        p.fallbacks.insert(Role::Advisor, 1);
        let mut now = 1;
        go(&mut m, |_| Input::Start, &p, now);
        for phase in 0..3 {
            now += 1;
            let mut t = turn(&m, None, "x");
            t.acted = true;
            go(&mut m, |_| Input::CoderTurnEnded(t), &p, now);
            if phase == 1 {
                now += 1;
                let id = inflight(&m).id;
                go(
                    &mut m,
                    |_| Input::RoleFailed {
                        dispatch_id: id,
                        role: Role::Coder,
                        class: FailureClass::Transient,
                        detail: "503".into(),
                        retry_after_ms: Some(10),
                    },
                    &p,
                    now,
                );
                now += 1;
                go(&mut m, |_| Input::Restart, &p, now);
            }
            now += 1;
            go(
                &mut m,
                |m| {
                    Input::CoderTurnEnded(turn(
                        m,
                        Some(CompletionClaim::Complete),
                        &format!("d{phase}"),
                    ))
                },
                &p,
                now,
            );
            if phase == 0 {
                now += 1;
                go(
                    &mut m,
                    |m| {
                        Input::AdvisorReturned(advice(
                            m,
                            AdvisorVerdict::Revise,
                            &[(FindingSeverity::Blocking, "Missing error path.")],
                            "d0",
                        ))
                    },
                    &p,
                    now,
                );
                now += 1;
                go(
                    &mut m,
                    |m| Input::CoderTurnEnded(turn(m, Some(CompletionClaim::Complete), "d0b")),
                    &p,
                    now,
                );
            }
            if phase == 2 {
                now += 1;
                let id = inflight(&m).id;
                go(
                    &mut m,
                    |_| Input::RoleFailed {
                        dispatch_id: id,
                        role: Role::Advisor,
                        class: FailureClass::Unavailable,
                        detail: "model retired".into(),
                        retry_after_ms: None,
                    },
                    &p,
                    now,
                );
            }
            now += 1;
            go(
                &mut m,
                |m| Input::AdvisorReturned(advice(m, AdvisorVerdict::Proceed, &[], "d")),
                &p,
                now,
            );
        }
        assert_eq!(m.phase, Phase::Completed, "{:?}", m.pending_notices);
        assert_eq!(m.metrics.human_requests, 0);
        assert_eq!(m.metrics.assignments_completed, 3);
        assert_eq!(m.metrics.advisor_objections_resolved, 1);
        assert_eq!(m.metrics.fallback_switches, 1);
    }
}
