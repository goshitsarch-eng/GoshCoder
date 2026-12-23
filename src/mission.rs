//! The authoritative record of one engineering mission.
//!
//! A mission is what the human project owner authorized: an objective, its
//! boundaries, a budget and three models. Everything the engineering team does
//! hangs off it as assignments, reviews, disputes, decisions, verification
//! records, jobs, checkpoints and accounting. The record is plain data: the
//! deterministic controller in [`crate::orchestrator`] changes it, the store in
//! [`crate::mission_store`] persists it, and no model ever writes to it
//! directly.
//!
//! Identity is the `id`, a UUID v7 minted when the mission is created. It
//! survives restarts, session rotation, compaction, model replacement,
//! provider interruptions, consultations, disputes, audits and temporary
//! assignments. Provider session ids are recorded as history, never used as
//! identity.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The schema this module writes. Older records are migrated, never rejected
/// silently.
pub const SCHEMA_VERSION: u32 = 3;

// ---------------------------------------------------------------------------
// Roles

/// The three engineering roles. There is no fourth.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Coder,
    Advisor,
    Lead,
}

impl Role {
    pub const ALL: [Self; 3] = [Self::Coder, Self::Advisor, Self::Lead];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Coder => "coder",
            Self::Advisor => "advisor",
            Self::Lead => "lead",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Coder => "Coder",
            Self::Advisor => "Advisor",
            Self::Lead => "Engineering Lead",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "coder" | "executor" | "primary" => Some(Self::Coder),
            "advisor" | "reviewer" => Some(Self::Advisor),
            "lead" | "engineering-lead" | "engineering_lead" | "arbitrator" => Some(Self::Lead),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Lifecycle

/// The lifecycle, as small as it can be. An operator pause is a flag on the
/// mission so a paused mission keeps its real phase.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// The Coder is working on the current assignment, or is about to be.
    #[default]
    Working,
    /// The Advisor is reviewing the Coder's completed work.
    Reviewing,
    /// A technical disagreement is with the Engineering Lead.
    ResolvingDispute,
    /// Mandatory verification is running under GoshCoder's monitoring.
    Verifying,
    /// An operational failure is being recovered deterministically.
    Recovering,
    /// A decision that belongs to the human is outstanding.
    AwaitingHuman,
    /// The mission is done and verified.
    Completed,
    /// The engine could not continue and no human decision can repair it.
    Failed,
    /// The human ended the mission before completion.
    Abandoned,
}

impl Phase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Reviewing => "reviewing",
            Self::ResolvingDispute => "resolving-dispute",
            Self::Verifying => "verifying",
            Self::Recovering => "recovering",
            Self::AwaitingHuman => "awaiting-human",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Abandoned => "abandoned",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::Reviewing => "Reviewing",
            Self::ResolvingDispute => "Resolving dispute",
            Self::Verifying => "Verifying",
            Self::Recovering => "Recovering",
            Self::AwaitingHuman => "Awaiting human authorization",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Abandoned => "Abandoned",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Abandoned)
    }
}

// ---------------------------------------------------------------------------
// Authorization

/// How far the team may go beyond the literal roadmap on its own.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopePolicy {
    /// Only the stated objective; anything else is a human decision.
    StrictTaskScope,
    /// The authorized roadmap phases, in any order, with prerequisite work.
    #[default]
    ApprovedRoadmapProgression,
    /// The roadmap plus bounded improvements: defects, tests, docs,
    /// performance, compatibility and refactoring that serve the roadmap.
    ApprovedRoadmapWithBoundedImprovements,
    /// Everything the team judges in scope, asking only before material
    /// expansion.
    AskBeforeMaterialExpansion,
}

impl ScopePolicy {
    pub const ALL: [Self; 4] = [
        Self::StrictTaskScope,
        Self::ApprovedRoadmapProgression,
        Self::ApprovedRoadmapWithBoundedImprovements,
        Self::AskBeforeMaterialExpansion,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StrictTaskScope => "strict-task-scope",
            Self::ApprovedRoadmapProgression => "approved-roadmap-progression",
            Self::ApprovedRoadmapWithBoundedImprovements => {
                "approved-roadmap-with-bounded-improvements"
            }
            Self::AskBeforeMaterialExpansion => "ask-before-material-expansion",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let normalized = text.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        Self::ALL
            .into_iter()
            .find(|policy| policy.as_str() == normalized)
    }

    /// Whether corrective and improvement work the team finds necessary is
    /// authorized without asking.
    pub const fn allows_bounded_improvements(self) -> bool {
        matches!(
            self,
            Self::ApprovedRoadmapWithBoundedImprovements | Self::AskBeforeMaterialExpansion
        )
    }
}

/// What Git the team may do on its own.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitMode {
    /// The team never runs Git; the human commits.
    #[default]
    Manual,
    /// Verified work is committed locally; nothing is pushed.
    LocalCheckpoints,
    /// Verified work is committed locally and published to the explicitly
    /// authorized remote and branch.
    VerifiedPublish,
}

impl GitMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::LocalCheckpoints => "local-checkpoints",
            Self::VerifiedPublish => "verified-publish",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "manual" | "off" => Some(Self::Manual),
            "local-checkpoints" | "local" | "checkpoints" => Some(Self::LocalCheckpoints),
            "verified-publish" | "publish" => Some(Self::VerifiedPublish),
            _ => None,
        }
    }

    pub const fn commits_locally(self) -> bool {
        !matches!(self, Self::Manual)
    }
}

/// Spending the human authorized. `None` means no limit of that kind.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BudgetLimits {
    /// Metered spend across every role, in US dollars.
    pub max_spend_usd: Option<f64>,
    /// Per-role limits; a role absent here has only the shared limit.
    pub roles: BTreeMap<Role, RoleLimits>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleLimits {
    pub max_calls: Option<u64>,
    pub max_spend_usd: Option<f64>,
}

/// The boundaries the human set. The engine enforces them; the Lead cannot
/// move them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Authorization {
    pub scope_policy: ScopePolicy,
    /// Things the team must never do, in the human's words.
    pub exclusions: Vec<String>,
    /// Directories the team may change, relative to the workspace; empty
    /// means the whole workspace.
    pub workspace_boundaries: Vec<String>,
    pub git_mode: GitMode,
    /// Repositories (by `git_auto` repository id) authorized for publication.
    pub git_publication_repo_ids: Vec<String>,
    pub budget: BudgetLimits,
    /// The team's configured budget when `budget` last followed it, so a
    /// change in the configuration is adopted and a limit given when the
    /// mission was started is otherwise kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_budget: Option<BudgetLimits>,
    /// One-off actions the human approved, keyed by a short description.
    pub approved_actions: BTreeMap<String, String>,
    /// Expansions the human rejected, so they are never asked again.
    pub rejected_expansions: BTreeMap<String, String>,
    /// Bumped on every change, so briefs can say which authorization they
    /// were built from.
    pub revision: u32,
}

// ---------------------------------------------------------------------------
// Roadmap

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoadmapPhaseStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Deferred,
}

impl RoadmapPhaseStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in-progress",
            Self::Completed => "completed",
            Self::Deferred => "deferred",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoadmapPhase {
    pub id: String,
    pub title: String,
    pub objectives: Vec<String>,
    pub status: RoadmapPhaseStatus,
    /// The assignment that completed it, when one did.
    pub completed_by_assignment: Option<u64>,
}

/// The authorized roadmap: the document it came from, pinned by digest, and
/// its phases.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Roadmap {
    pub documents: Vec<RoadmapDocument>,
    pub phases: Vec<RoadmapPhase>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoadmapDocument {
    pub path: String,
    pub sha256: String,
    pub authorized_at_ms: i64,
    /// What the document requires, progress marks left out: as authorized, or
    /// as changed since with the owner's or the Lead's word for it. `None` in
    /// records from before 3.0.2 until the next Coder turn starts.
    pub requirements: Option<String>,
    /// Fingerprint of the requirements as first recorded, so putting them
    /// back is never taken for a change.
    pub authorized_requirements: String,
    /// Requirements the Coder wrote in answer to a review and nobody has
    /// ruled for. The work does not finish while this is set.
    pub held: Option<String>,
    /// The Coder dispatch the document was last looked at for, before it ran.
    pub seen_before: String,
}

/// The document's requirements as a turn left them, when they are not the
/// recorded ones.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DocumentText {
    pub path: String,
    pub requirements: String,
}

/// What a Coder turn did to the requirements in a roadmap document.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RequirementChange {
    pub path: String,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

impl RequirementChange {
    /// Lines kept of either kind; the document itself has the rest.
    const LINES: usize = 40;

    pub fn between(path: &str, before: &str, after: &str) -> Self {
        let only_in = |text: &str, other: &str| {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for line in other.lines().map(str::trim) {
                *counts.entry(line).or_default() += 1;
            }
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .filter(|line| match counts.get_mut(line) {
                    Some(left) if *left > 0 => {
                        *left -= 1;
                        false
                    }
                    _ => true,
                })
                .take(Self::LINES)
                .map(|line| clip(line, 400))
                .collect::<Vec<_>>()
        };
        Self {
            path: path.to_owned(),
            removed: only_in(before, after),
            added: only_in(after, before),
        }
    }

    /// The change as a brief shows it.
    pub fn describe(&self) -> String {
        let mut text = format!("`{}`:", self.path);
        if self.removed.is_empty() && self.added.is_empty() {
            text.push_str(" the same lines, in another order");
        }
        for line in &self.removed {
            text.push_str(&format!("\n- was: {line}"));
        }
        for line in &self.added {
            text.push_str(&format!("\n- now: {line}"));
        }
        text
    }
}

impl Roadmap {
    pub fn next_pending(&self) -> Option<&RoadmapPhase> {
        self.phases
            .iter()
            .find(|phase| phase.status == RoadmapPhaseStatus::InProgress)
            .or_else(|| {
                self.phases
                    .iter()
                    .find(|phase| phase.status == RoadmapPhaseStatus::Pending)
            })
    }

    pub fn all_settled(&self) -> bool {
        self.phases.iter().all(|phase| {
            matches!(
                phase.status,
                RoadmapPhaseStatus::Completed | RoadmapPhaseStatus::Deferred
            )
        })
    }

    pub fn completed_count(&self) -> usize {
        self.phases
            .iter()
            .filter(|phase| phase.status == RoadmapPhaseStatus::Completed)
            .count()
    }
}

// ---------------------------------------------------------------------------
// Assignments

/// What kind of temporary work an assignment is. Temporary assignments never
/// replace the parent mission; the engine returns to it when they finish.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TemporaryKind {
    AuditFindings,
    Regression,
    ArchitectureReview,
    Performance,
    Compatibility,
    ReleasePreparation,
    Verification,
    /// Directed by an Engineering Lead decision.
    LeadDirected,
    /// A local checkpoint could not be made (secret material, ambiguous
    /// ownership) and the worktree needs tidying first.
    CheckpointRemediation,
}

impl TemporaryKind {
    pub const fn title(self) -> &'static str {
        match self {
            Self::AuditFindings => "Audit findings",
            Self::Regression => "Regression investigation",
            Self::ArchitectureReview => "Architecture review",
            Self::Performance => "Performance",
            Self::Compatibility => "Compatibility",
            Self::ReleasePreparation => "Release preparation",
            Self::Verification => "Additional verification",
            Self::LeadDirected => "Directed by the Engineering Lead",
            Self::CheckpointRemediation => "Checkpoint remediation",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum AssignmentKind {
    /// Progress on the authorized mission itself.
    Parent,
    /// Bounded work that interrupts the parent and returns to it.
    Temporary { temporary: TemporaryKind },
}

impl AssignmentKind {
    pub const fn is_temporary(self) -> bool {
        matches!(self, Self::Temporary { .. })
    }
}

/// Where an assignment came from, so briefs can say so.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "origin")]
pub enum AssignmentOrigin {
    Objective,
    RoadmapPhase { phase_id: String },
    AdvisorReview { review_id: u64 },
    Audit { review_id: u64 },
    LeadDecision { decision_id: u64 },
    Operator,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AssignmentStatus {
    #[default]
    Pending,
    InProgress,
    /// The Coder claimed completion; verification or review is pending.
    Claimed,
    /// Sent back by the Advisor with findings.
    Revising,
    /// With the Engineering Lead.
    Disputed,
    Done,
    Abandoned,
}

impl AssignmentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in-progress",
            Self::Claimed => "claimed",
            Self::Revising => "revising",
            Self::Disputed => "disputed",
            Self::Done => "done",
            Self::Abandoned => "abandoned",
        }
    }

    pub const fn is_open(self) -> bool {
        !matches!(self, Self::Done | Self::Abandoned)
    }
}

/// What the Coder said when its turn ended, as far as the engine reads it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "claim")]
pub enum CompletionClaim {
    /// The assignment is done.
    Complete,
    /// The Coder says it cannot continue. The engine investigates; this is
    /// never, by itself, a pause.
    Blocked { reason: String },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Assignment {
    pub id: u64,
    pub kind: Option<AssignmentKind>,
    pub origin: Option<AssignmentOrigin>,
    pub title: String,
    pub instructions: String,
    pub status: AssignmentStatus,
    pub created_at_ms: i64,
    pub started_at_ms: Option<i64>,
    pub completed_at_ms: Option<i64>,
    /// Coder turns spent on it, across all sessions.
    pub coder_turns: u32,
    /// Turns in a row that ended without the Coder doing anything.
    pub idle_turns: u32,
    /// Advisor rounds so far (0 before the first review).
    pub review_rounds: u32,
    /// Consecutive mandatory verification failures since the last pass.
    pub verification_failures: u32,
    /// Review ids, oldest first.
    pub reviews: Vec<u64>,
    /// Blocking findings still open against this assignment.
    pub open_blocking: Vec<Finding>,
    /// Lead decisions that bind this assignment, oldest first.
    pub decisions: Vec<u64>,
    /// `coder_turns` when the Lead last decided about this assignment, so the
    /// stall bound counts turns since that decision rather than from the
    /// start.
    pub turns_at_last_decision: u32,
    /// The verification record that passed for the current implementation.
    pub verified_by: Option<u64>,
    /// The implementation digest the last passed verification was bound to.
    pub verified_digest: Option<String>,
    /// The implementation digest the last Advisor `proceed` was given for.
    pub approved_digest: Option<String>,
    /// The implementation digest after the Coder's last turn, so a decision
    /// that the work stands is only taken for work that was verified.
    pub last_digest: String,
    pub last_claim: Option<CompletionClaim>,
    /// What the Coder last reported, in its own words (clipped).
    pub last_summary: String,
    /// Whether the Coder said, in a structured way, that it disagrees with
    /// the outstanding review.
    pub coder_disagreement: Option<String>,
    /// Roadmap phase ids the Coder reported complete while working on it.
    pub reported_phase_completions: Vec<String>,
    /// Turns in a row that left the files and the evidence as they were and
    /// ended without a claim, however busy they were.
    pub unchanged_turns: u32,
    /// Checks that had failed and not passed since when the Coder's last turn
    /// ended, so a restart does not forget them. `None` in records from
    /// before 3.0.2; [`Mission::standing_failures`] reads those from the
    /// verification records instead.
    pub open_failures: Option<Vec<VerificationBlocker>>,
    /// Failures the Advisor set aside in a review, each with its reason.
    pub settled_failures: Vec<SettledFailure>,
    /// What the last turn's evidence came to, to tell whether anything moved.
    pub last_evidence: String,
    /// File-changing calls so far, for a workspace whose files have no digest.
    pub last_changes: u32,
    /// How often a pass was withdrawn because the files were no longer those
    /// it was about.
    pub stale_evidence: u32,
    /// Roadmap requirements the Coder reworded in this assignment before any
    /// review, for the Advisor to judge.
    pub requirement_changes: Vec<RequirementChange>,
}

impl Assignment {
    /// Whether a review has set aside this very failure.
    pub fn has_set_aside(&self, failure: &VerificationBlocker) -> bool {
        failure.can_be_set_aside()
            && self.settled_failures.iter().any(|settled| {
                settled.check == failure.check && settled.last_run_at_ms == failure.last_run_at_ms
            })
    }

    /// Whether the assignment exists to resolve this finding, as opposed to
    /// the finding being about work done on it.
    pub fn was_opened_for(&self, finding: &Finding) -> bool {
        !self.reviews.contains(&finding.review_id)
    }

    /// The review the Coder is answering: the last one of this work, or the
    /// one the assignment came from.
    pub fn answers_review(&self) -> Option<u64> {
        self.reviews.last().copied().or(match self.origin {
            Some(
                AssignmentOrigin::Audit { review_id }
                | AssignmentOrigin::AdvisorReview { review_id },
            ) => Some(review_id),
            _ => None,
        })
    }

    /// The files the assignment was finished on: those verified, or approved
    /// where verification is not required.
    pub fn finished_digest(&self) -> Option<&str> {
        self.verified_digest
            .as_deref()
            .or(self.approved_digest.as_deref())
    }

    pub fn kind(&self) -> AssignmentKind {
        self.kind.unwrap_or(AssignmentKind::Parent)
    }

    pub fn is_temporary(&self) -> bool {
        self.kind().is_temporary()
    }
}

// ---------------------------------------------------------------------------
// Findings and reviews

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingSeverity {
    /// A defect the assignment cannot complete with.
    Blocking,
    /// Worth fixing, does not gate completion.
    #[default]
    NonBlocking,
    /// A preference or idea; recorded, never a gate.
    Optional,
}

impl FindingSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocking => "blocking",
            Self::NonBlocking => "non-blocking",
            Self::Optional => "optional",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text
            .trim()
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase()
            .replace([' ', '_'], "-")
            .as_str()
        {
            "blocking" | "blocker" | "critical" | "high" | "must" | "must-fix" => {
                Some(Self::Blocking)
            }
            "non-blocking" | "nonblocking" | "medium" | "low" | "should" | "minor" => {
                Some(Self::NonBlocking)
            }
            "optional" | "nit" | "suggestion" | "recommendation" | "could" | "info" => {
                Some(Self::Optional)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingStatus {
    #[default]
    Open,
    Resolved,
    /// The Engineering Lead decided against it.
    Overruled,
    Deferred,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Finding {
    pub id: u64,
    pub severity: FindingSeverity,
    pub text: String,
    /// Stable hash of the normalized text, so the same objection raised twice
    /// is recognized as the same objection.
    pub fingerprint: String,
    pub review_id: u64,
    pub assignment_id: Option<u64>,
    pub status: FindingStatus,
    pub created_at_ms: i64,
}

/// What the Advisor concluded. The engine decides what follows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdvisorVerdict {
    Proceed,
    Revise,
    /// The Advisor wants the Engineering Lead to settle a technical
    /// disagreement.
    Escalate,
    /// The Advisor believes the work crosses a human authorization boundary.
    AuthorizationConcern,
    /// No usable review arrived.
    #[default]
    Unavailable,
}

impl AdvisorVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proceed => "proceed",
            Self::Revise => "revise",
            Self::Escalate => "escalate",
            Self::AuthorizationConcern => "authorization-concern",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Why the Advisor was consulted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewPurpose {
    /// The Coder claimed an assignment complete.
    #[default]
    Completion,
    /// A revision after findings.
    Revision,
    /// Verifying that a Lead decision was carried out.
    DecisionVerification,
    /// A periodic independent audit of the workspace.
    Audit,
    /// The Coder asked for judgment mid-work.
    Consultation,
    /// The candidate as it stands, on the Engineering Lead's or the
    /// controller's request and whatever its verification says. It diagnoses;
    /// it never approves, completes or commits anything.
    Diagnostic,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Review {
    pub id: u64,
    pub assignment_id: Option<u64>,
    pub purpose: ReviewPurpose,
    pub round: u32,
    pub verdict: AdvisorVerdict,
    pub summary: String,
    pub finding_ids: Vec<u64>,
    pub reviewer_provider: String,
    pub reviewer_model: String,
    /// The implementation digest the review looked at.
    pub implementation_digest: Option<String>,
    pub created_at_ms: i64,
    /// Where the full text is in the journal.
    pub journal_seq: Option<u64>,
}

// ---------------------------------------------------------------------------
// Disputes and Engineering Lead decisions

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisputeReason {
    /// The same blocking objection came back after a revision.
    RepeatedObjection,
    /// Revision rounds ran out without agreement.
    #[default]
    StalledRevisions,
    /// The Advisor asked for the Lead.
    AdvisorEscalation,
    /// The Coder said it disagrees with the review.
    CoderDisagreement,
    /// The Advisor raised an authorization concern the Lead must weigh.
    AuthorizationConcern,
    /// The Coder answered a review by rewording what the roadmap requires.
    RequirementChange,
}

impl DisputeReason {
    pub const fn title(self) -> &'static str {
        match self {
            Self::RepeatedObjection => "repeated objection after revision",
            Self::StalledRevisions => "revision rounds exhausted",
            Self::AdvisorEscalation => "Advisor escalated",
            Self::CoderDisagreement => "Coder disagrees with the review",
            Self::AuthorizationConcern => "Advisor raised an authorization concern",
            Self::RequirementChange => "authorized requirements reworded after a review",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisputeStatus {
    #[default]
    Open,
    Resolved,
    EscalatedToHuman,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Dispute {
    pub id: u64,
    pub assignment_id: u64,
    pub reason: DisputeReason,
    pub review_id: Option<u64>,
    pub advisor_position: String,
    pub coder_position: String,
    /// Fingerprints of the blocking findings in dispute.
    pub finding_fingerprints: Vec<String>,
    /// What was reworded, for [`DisputeReason::RequirementChange`].
    pub requirement_changes: Vec<RequirementChange>,
    /// How many times the Lead asked for more evidence on it.
    pub evidence_rounds: u32,
    pub status: DisputeStatus,
    pub decision_id: Option<u64>,
    pub opened_at_ms: i64,
    pub closed_at_ms: Option<i64>,
}

/// Why the Engineering Lead was consulted.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "trigger")]
pub enum DecisionTrigger {
    Dispute {
        dispute_id: u64,
    },
    /// The Coder made no progress for several turns or exceeded the turn
    /// bound for one assignment.
    Stall {
        assignment_id: u64,
    },
    /// Mandatory verification kept failing.
    VerificationFailure {
        assignment_id: u64,
    },
    /// The Coder declared itself blocked.
    BlockedClaim {
        assignment_id: u64,
        reason: String,
    },
    /// Deterministic recovery ran out of distinct things to try.
    RecoveryExhausted {
        fingerprint: String,
    },
    /// An audit produced blocking findings whose severity or approach the
    /// Coder and Advisor could not agree on.
    AuditDispute {
        review_id: u64,
    },
}

/// What the Engineering Lead decided. Binding within authorization; the engine
/// validates that it stays there.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeadVerdict {
    #[serde(rename = "continue")]
    ContinueCurrentApproach,
    #[serde(rename = "alternative")]
    AdoptAlternativeApproach,
    #[serde(rename = "corrective-work")]
    PerformCorrectiveWork,
    #[serde(rename = "gather-evidence")]
    GatherAdditionalEvidence,
    #[serde(rename = "repeat-verification")]
    RepeatVerification,
    #[serde(rename = "resolve-dispute")]
    ResolveTechnicalDispute,
    /// Have the Advisor review the candidate as it is, with no Coder turn
    /// first and whatever its verification says.
    #[serde(rename = "advisor-review")]
    RequestAdvisorReview,
    /// Continue in a fresh Coder session.
    #[serde(rename = "recover")]
    RecoverOperationalFailure,
    #[serde(rename = "request-human")]
    RequestHumanAuthorization,
    #[serde(rename = "stop")]
    Stop,
    /// No usable decision arrived.
    #[default]
    #[serde(rename = "unavailable")]
    Unavailable,
}

impl LeadVerdict {
    pub const ALL: [Self; 10] = [
        Self::ContinueCurrentApproach,
        Self::AdoptAlternativeApproach,
        Self::PerformCorrectiveWork,
        Self::GatherAdditionalEvidence,
        Self::RepeatVerification,
        Self::ResolveTechnicalDispute,
        Self::RequestAdvisorReview,
        Self::RecoverOperationalFailure,
        Self::RequestHumanAuthorization,
        Self::Stop,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContinueCurrentApproach => "continue",
            Self::AdoptAlternativeApproach => "alternative",
            Self::PerformCorrectiveWork => "corrective-work",
            Self::GatherAdditionalEvidence => "gather-evidence",
            Self::RepeatVerification => "repeat-verification",
            Self::ResolveTechnicalDispute => "resolve-dispute",
            Self::RequestAdvisorReview => "advisor-review",
            Self::RecoverOperationalFailure => "recover",
            Self::RequestHumanAuthorization => "request-human",
            Self::Stop => "stop",
            Self::Unavailable => "unavailable",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::ContinueCurrentApproach => "Continue current approach",
            Self::AdoptAlternativeApproach => "Adopt alternative approach",
            Self::PerformCorrectiveWork => "Perform corrective work",
            Self::GatherAdditionalEvidence => "Gather additional evidence",
            Self::RepeatVerification => "Repeat verification",
            Self::ResolveTechnicalDispute => "Resolve technical dispute",
            Self::RequestAdvisorReview => "Dispatch independent Advisor review",
            Self::RecoverOperationalFailure => "Recover in a fresh Coder session",
            Self::RequestHumanAuthorization => "Request human authorization",
            Self::Stop => "Stop: unrecoverable condition",
            Self::Unavailable => "Unavailable",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let normalized = text
            .trim()
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase()
            .replace([' ', '_'], "-");
        match normalized.as_str() {
            "continue" | "continue-current-approach" | "continue-current" | "uphold-coder" => {
                Some(Self::ContinueCurrentApproach)
            }
            "alternative" | "adopt-alternative" | "adopt-alternative-approach" => {
                Some(Self::AdoptAlternativeApproach)
            }
            "corrective-work"
            | "perform-corrective-work"
            | "corrective"
            | "coder-correction"
            | "uphold-advisor" => Some(Self::PerformCorrectiveWork),
            "gather-evidence"
            | "gather-additional-evidence"
            | "more-evidence"
            | "additional-evidence" => Some(Self::GatherAdditionalEvidence),
            "repeat-verification"
            | "fresh-verification"
            | "request-verification"
            | "reverify"
            | "re-verify"
            | "verify-again" => Some(Self::RepeatVerification),
            "resolve-dispute" | "resolve-technical-dispute" | "resolve" => {
                Some(Self::ResolveTechnicalDispute)
            }
            "advisor-review"
            | "request-advisor-review"
            | "dispatch-advisor-review"
            | "dispatch-advisor"
            | "independent-review"
            | "independent-advisor-review"
            | "dispatch-independent-review"
            | "request-independent-review"
            | "diagnostic-review" => Some(Self::RequestAdvisorReview),
            "recover"
            | "recover-operational-failure"
            | "recovery"
            | "rotate-session"
            | "rotate-coder-session" => Some(Self::RecoverOperationalFailure),
            "request-human" | "request-human-authorization" | "escalate-to-human" | "human" => {
                Some(Self::RequestHumanAuthorization)
            }
            "stop" | "unrecoverable" | "halt" => Some(Self::Stop),
            _ => None,
        }
    }

    /// Whether the decision sends the Coder back to work with directives.
    pub const fn directs_coder(self) -> bool {
        matches!(
            self,
            Self::ContinueCurrentApproach
                | Self::AdoptAlternativeApproach
                | Self::PerformCorrectiveWork
                | Self::GatherAdditionalEvidence
                | Self::ResolveTechnicalDispute
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LeadDecision {
    pub id: u64,
    pub trigger: Option<DecisionTrigger>,
    pub assignment_id: Option<u64>,
    pub verdict: LeadVerdict,
    pub rationale: String,
    /// What whoever carries it out is to do, one directive per entry: the
    /// Coder, or for `advisor-review` the Advisor.
    pub directives: Vec<String>,
    /// Whether the Advisor must verify the outcome.
    pub advisor_verifies: bool,
    /// What the controller did instead, when the same action had already been
    /// carried out on the same evidence and changed nothing.
    pub carried_out_as: Option<LeadVerdict>,
    pub lead_provider: String,
    pub lead_model: String,
    pub created_at_ms: i64,
    pub journal_seq: Option<u64>,
}

// ---------------------------------------------------------------------------
// Verification

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VerificationOutcome {
    Passed,
    Failed,
    /// Nothing trustworthy says whether it passed. Never counts as passed.
    #[default]
    Unverifiable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "source")]
pub enum EvidenceSource {
    /// A job GoshCoder launched and watched to its exit.
    MonitoredJob { job_id: String },
    /// A command the Coder ran in the foreground with a reliable exit status.
    ForegroundTool,
    /// The Advisor independently reran or inspected the result.
    AdvisorConfirmed { review_id: u64 },
}

/// Why verification did not come to a pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlockerKind {
    /// The check's last run failed, on the files as they are now.
    Failed,
    /// Its last run failed, files have changed since, and it has not passed.
    FailedEarlier,
    /// The shell could not run the command line at all.
    NotStarted,
    /// Required, and not run because one before it did not pass.
    NotRun,
    /// Started, with no result yet.
    Pending,
    /// It ran and nothing trustworthy says how it ended.
    Unobservable,
    /// It passed, and the files changed while it ran.
    FilesChanged,
    /// No check has reliably passed on the files as they are now.
    #[default]
    NoFreshPass,
}

/// One exact reason verification did not pass.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VerificationBlocker {
    pub kind: BlockerKind,
    /// The check, under the name its runs are followed by. Empty for
    /// [`BlockerKind::NoFreshPass`].
    pub check: String,
    /// File-changing calls since its last run.
    pub changes_since: u64,
    /// When it last ran; with the name, what tells one failure from another.
    pub last_run_at_ms: i64,
    pub detail: String,
}

impl VerificationBlocker {
    pub const fn is_failure(&self) -> bool {
        matches!(
            self.kind,
            BlockerKind::Failed | BlockerKind::FailedEarlier | BlockerKind::NotStarted
        )
    }

    /// Whether an independent review may set it aside. A check that fails on
    /// the files as they are now has to pass; nobody can wave it through.
    pub const fn can_be_set_aside(&self) -> bool {
        matches!(
            self.kind,
            BlockerKind::FailedEarlier | BlockerKind::NotStarted
        )
    }

    pub fn describe(&self) -> String {
        let check = &self.check;
        let mut text = match self.kind {
            BlockerKind::Failed => {
                format!("`{check}`: FAILED on its last run, on the files as they are now")
            }
            BlockerKind::FailedEarlier => format!(
                "`{check}`: FAILED on its last run, before the last {} file change(s), and has not passed since",
                self.changes_since.max(1)
            ),
            BlockerKind::NotStarted => format!(
                "`{check}`: the shell could not run the command line (a program was not found), so the run tested nothing"
            ),
            BlockerKind::NotRun => {
                format!("`{check}`: required, not run because an earlier command did not pass")
            }
            BlockerKind::Pending => format!("`{check}`: started and has no result yet"),
            BlockerKind::Unobservable => format!("`{check}`: ended with no trustworthy result"),
            BlockerKind::FilesChanged => format!(
                "`{check}`: passed, but files in the worktree changed while it ran, so it is not known to pass on the files as they are now. Stop whatever is still writing; if the check itself writes files, have Git ignore them or make it write the same each time"
            ),
            BlockerKind::NoFreshPass => {
                "no check has reliably passed on the files as they are now".to_owned()
            }
        };
        if !self.detail.is_empty() {
            text.push_str(": ");
            text.push_str(&self.detail);
        }
        text
    }
}

/// A failure an Advisor review set aside, and why.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SettledFailure {
    pub check: String,
    /// The run that failed. A later failure of the same check is a new one.
    pub last_run_at_ms: i64,
    pub review_id: u64,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VerificationRecord {
    pub id: u64,
    pub assignment_id: u64,
    pub commands: Vec<String>,
    pub outcome: VerificationOutcome,
    pub source: Option<EvidenceSource>,
    pub exit_codes: Vec<i32>,
    /// What the verified tree looked like, so edits afterwards are detected.
    pub implementation_digest: String,
    pub detail: String,
    /// Every reason it did not pass, complete, whatever `detail` had room for.
    pub blockers: Vec<VerificationBlocker>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    /// When its pass stopped counting because the files had changed.
    pub outdated_at_ms: Option<i64>,
}

// ---------------------------------------------------------------------------
// Human requests

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HumanRequestKind {
    ScopeExpansion,
    AdditionalExpenditure,
    ExternalAction,
    DestructiveAction,
    MissingCredentials,
    #[default]
    UnavailableInfrastructure,
    SafetyOrAuthorizationConcern,
    UnrecoverableCondition,
    /// The authorized budget is spent.
    BudgetExhausted,
}

impl HumanRequestKind {
    pub const fn title(self) -> &'static str {
        match self {
            Self::ScopeExpansion => "Scope expansion",
            Self::AdditionalExpenditure => "Additional expenditure",
            Self::ExternalAction => "External action",
            Self::DestructiveAction => "Destructive action",
            Self::MissingCredentials => "Missing credentials",
            Self::UnavailableInfrastructure => "Unavailable infrastructure",
            Self::SafetyOrAuthorizationConcern => "Safety or authorization concern",
            Self::UnrecoverableCondition => "Unrecoverable condition",
            Self::BudgetExhausted => "Budget exhausted",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "decision")]
pub enum HumanDecision {
    Approve {
        note: String,
    },
    Deny {
        note: String,
    },
    /// Free-form direction the engine forwards to the Coder.
    Direct {
        instructions: String,
    },
    /// Abandon the mission.
    Abandon {
        note: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HumanRequest {
    pub id: u64,
    pub kind: HumanRequestKind,
    pub summary: String,
    /// What the team already tried, so the human is not asked to do the
    /// team's work.
    pub attempted: Vec<String>,
    pub options: Vec<String>,
    pub assignment_id: Option<u64>,
    pub decision_id: Option<u64>,
    pub created_at_ms: i64,
    pub decision: Option<HumanDecision>,
    pub decided_at_ms: Option<i64>,
}

// ---------------------------------------------------------------------------
// Sessions, jobs, checkpoints, accounting, recovery

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SessionRecord {
    pub role: Option<Role>,
    pub provider: String,
    pub model: String,
    pub session_id: String,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub end_reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Checkpoint {
    pub commit_sha: String,
    pub short_sha: String,
    pub message: String,
    pub assignment_id: Option<u64>,
    pub verification_id: Option<u64>,
    pub published: bool,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleUsage {
    pub calls: u64,
    pub failed_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub metered_cost_usd: f64,
    /// Whether the role runs on a subscription or coding-agent login rather
    /// than a metered key.
    pub subscription: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Accounting {
    pub roles: BTreeMap<Role, RoleUsage>,
    /// Calls spent on recovery that did not advance the mission.
    pub unproductive_recovery_calls: u64,
    /// Messages in the Coder transcript already counted, per session id, so
    /// restarts never double count.
    pub coder_watermarks: BTreeMap<String, usize>,
}

impl Accounting {
    pub fn total_metered_usd(&self) -> f64 {
        // Folded from +0.0: `Iterator::sum` on floats starts from -0.0 and
        // would print an empty ledger as "$-0.0000".
        self.roles
            .values()
            .fold(0.0, |total, usage| total + usage.metered_cost_usd)
    }

    pub fn total_calls(&self) -> u64 {
        self.roles.values().map(|usage| usage.calls).sum()
    }

    pub fn usage_mut(&mut self, role: Role) -> &mut RoleUsage {
        self.roles.entry(role).or_default()
    }
}

/// One kind of operational failure and how often the same recovery was
/// tried. Identical attempts are bounded; the Lead is asked when they run
/// out.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RecoveryAttempt {
    pub fingerprint: String,
    pub description: String,
    pub attempts: u32,
    pub last_at_ms: i64,
    pub resolved: bool,
}

/// Which fallback each role is currently on. `0` is the configured primary.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoleAssignmentState {
    pub fallback_index: BTreeMap<Role, usize>,
    /// Retries of the current target since its last success.
    pub retries: BTreeMap<Role, u32>,
}

/// Acceptance metrics the engine keeps as it goes, so the final report is a
/// readout rather than a reconstruction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Metrics {
    pub coder_turns: u64,
    pub assignments_completed: u64,
    pub temporary_assignments_completed: u64,
    pub advisor_reviews: u64,
    pub advisor_objections: u64,
    pub advisor_objections_resolved: u64,
    pub audits: u64,
    pub disputes: u64,
    pub disputes_resolved_autonomously: u64,
    pub lead_decisions: u64,
    pub human_requests: u64,
    pub human_decisions: u64,
    pub recovery_attempts: u64,
    pub recovery_successes: u64,
    pub session_rotations: u64,
    pub fallback_switches: u64,
    pub verification_runs: u64,
    pub verification_failures: u64,
    pub checkpoints: u64,
    /// Milliseconds in which a role was actively working or reviewing.
    pub productive_ms: u64,
}

// ---------------------------------------------------------------------------
// In-flight dispatch

/// What a dispatch asks a role to do. The runtime turns it into a brief; the
/// controller only needs the shape.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "work")]
pub enum DispatchKind {
    /// Work on the assignment (first turn or a continuation).
    CoderWork {
        assignment_id: u64,
        resumed: bool,
    },
    /// Address the Advisor's findings.
    CoderRevise {
        assignment_id: u64,
        review_id: u64,
    },
    /// Carry out a Lead decision.
    CoderDecision {
        assignment_id: u64,
        decision_id: u64,
    },
    /// Investigate and fix a failed verification.
    CoderFixVerification {
        assignment_id: u64,
        verification_id: u64,
    },
    /// Act on what the human decided.
    CoderHumanDirection {
        assignment_id: u64,
        request_id: u64,
    },
    /// Review a claimed completion or revision.
    AdvisorReview {
        assignment_id: u64,
        round: u32,
        purpose: ReviewPurpose,
    },
    /// Independent audit of the workspace.
    AdvisorAudit,
    LeadDecide {
        trigger: DecisionTrigger,
    },
}

impl DispatchKind {
    pub const fn role(&self) -> Role {
        match self {
            Self::CoderWork { .. }
            | Self::CoderRevise { .. }
            | Self::CoderDecision { .. }
            | Self::CoderFixVerification { .. }
            | Self::CoderHumanDirection { .. } => Role::Coder,
            Self::AdvisorReview { .. } | Self::AdvisorAudit => Role::Advisor,
            Self::LeadDecide { .. } => Role::Lead,
        }
    }

    pub fn assignment_id(&self) -> Option<u64> {
        match self {
            Self::CoderWork { assignment_id, .. }
            | Self::CoderRevise { assignment_id, .. }
            | Self::CoderDecision { assignment_id, .. }
            | Self::CoderFixVerification { assignment_id, .. }
            | Self::CoderHumanDirection { assignment_id, .. }
            | Self::AdvisorReview { assignment_id, .. } => Some(*assignment_id),
            Self::AdvisorAudit | Self::LeadDecide { .. } => None,
        }
    }
}

/// A dispatch whose result has not arrived. Persisted so a restart knows what
/// it was waiting for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dispatch {
    pub id: String,
    pub kind: DispatchKind,
    pub started_at_ms: i64,
    /// How many times this exact dispatch was retried after a provider
    /// failure.
    pub attempts: u32,
    /// How many times a restart found it in flight and re-issued it.
    #[serde(default)]
    pub restarts: u32,
}

// ---------------------------------------------------------------------------
// The mission

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Mission {
    pub schema_version: u32,
    pub id: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub workspace_root: String,
    pub title: String,
    /// The complete objective as the human gave it. Never truncated.
    pub objective: String,
    pub roadmap: Option<Roadmap>,
    pub authorization: Authorization,
    pub phase: Phase,
    pub paused_by_operator: bool,
    pub pause_note: Option<String>,
    /// Why the phase is `Recovering`, when it is.
    pub recovery_note: Option<String>,
    pub assignments: Vec<Assignment>,
    pub current_assignment: Option<u64>,
    /// The parent assignment a temporary one interrupted; restored when the
    /// temporary one finishes.
    pub interrupted_parent: Option<u64>,
    pub findings: Vec<Finding>,
    pub reviews: Vec<Review>,
    pub disputes: Vec<Dispute>,
    pub decisions: Vec<LeadDecision>,
    pub verifications: Vec<VerificationRecord>,
    pub jobs: Vec<crate::background::BackgroundJobRecord>,
    pub checkpoints: Vec<Checkpoint>,
    /// Git provenance and checkpoint state (which paths the team changed, the
    /// last checkpoint), kept by `git_auto`.
    pub git: crate::git_auto::GitAutomationState,
    pub sessions: Vec<SessionRecord>,
    pub accounting: Accounting,
    pub human_request: Option<HumanRequest>,
    pub resolved_human_requests: Vec<HumanRequest>,
    pub recovery: Vec<RecoveryAttempt>,
    pub roles: RoleAssignmentState,
    pub metrics: Metrics,
    /// Completed assignments since the last audit, for the audit cadence.
    pub assignments_since_audit: u32,
    pub last_audit_at_ms: Option<i64>,
    /// The Coder's progress notebook (a Ralph task file), relative to the
    /// workspace, when one is kept.
    pub progress_file: Option<String>,
    /// Iterations recorded in the notebook before this engine took over, so
    /// migrated missions keep their count.
    pub inherited_iterations: u64,
    pub inflight: Option<Dispatch>,
    /// The finished assignment whose checkpoint is still to be made. Cleared
    /// when the checkpoint's result arrives, so neither a pause nor a restart
    /// in between loses it.
    pub pending_checkpoint: Option<u64>,
    /// Monitored jobs the Coder left running; the next Coder turn waits for
    /// them instead of being asked to wait in prose.
    pub waiting_for_jobs: Vec<String>,
    /// Journal entries already written for this record.
    pub journal_seq: u64,
    /// Next id for assignments, reviews, findings, disputes, decisions,
    /// verifications and human requests, shared so ids are unique across
    /// them.
    pub next_id: u64,
    /// Notes the engine wants shown once, drained by the interface.
    pub pending_notices: Vec<String>,
    /// Obsolete fields carried over from a migrated 2.x record, kept so no
    /// information is lost.
    pub archived_legacy: Option<serde_json::Value>,
}

impl Default for Mission {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            id: String::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
            workspace_root: String::new(),
            title: String::new(),
            objective: String::new(),
            roadmap: None,
            authorization: Authorization::default(),
            phase: Phase::Working,
            paused_by_operator: false,
            pause_note: None,
            recovery_note: None,
            assignments: Vec::new(),
            current_assignment: None,
            interrupted_parent: None,
            findings: Vec::new(),
            reviews: Vec::new(),
            disputes: Vec::new(),
            decisions: Vec::new(),
            verifications: Vec::new(),
            jobs: Vec::new(),
            checkpoints: Vec::new(),
            git: crate::git_auto::GitAutomationState::default(),
            sessions: Vec::new(),
            accounting: Accounting::default(),
            human_request: None,
            resolved_human_requests: Vec::new(),
            recovery: Vec::new(),
            roles: RoleAssignmentState::default(),
            metrics: Metrics::default(),
            assignments_since_audit: 0,
            last_audit_at_ms: None,
            progress_file: None,
            inherited_iterations: 0,
            inflight: None,
            pending_checkpoint: None,
            waiting_for_jobs: Vec::new(),
            journal_seq: 0,
            next_id: 1,
            pending_notices: Vec::new(),
            archived_legacy: None,
        }
    }
}

impl Mission {
    /// A new mission with a fresh permanent identity.
    pub fn new(
        workspace_root: impl Into<String>,
        objective: impl Into<String>,
        now_ms: i64,
    ) -> Self {
        let objective = objective.into();
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            workspace_root: workspace_root.into(),
            title: title_of(&objective),
            objective,
            ..Self::default()
        }
    }

    pub fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn assignment(&self, id: u64) -> Option<&Assignment> {
        self.assignments
            .iter()
            .find(|assignment| assignment.id == id)
    }

    pub fn assignment_mut(&mut self, id: u64) -> Option<&mut Assignment> {
        self.assignments
            .iter_mut()
            .find(|assignment| assignment.id == id)
    }

    pub fn current(&self) -> Option<&Assignment> {
        self.current_assignment.and_then(|id| self.assignment(id))
    }

    pub fn current_mut(&mut self) -> Option<&mut Assignment> {
        let id = self.current_assignment?;
        self.assignment_mut(id)
    }

    pub fn review(&self, id: u64) -> Option<&Review> {
        self.reviews.iter().find(|review| review.id == id)
    }

    pub fn dispute(&self, id: u64) -> Option<&Dispute> {
        self.disputes.iter().find(|dispute| dispute.id == id)
    }

    pub fn dispute_mut(&mut self, id: u64) -> Option<&mut Dispute> {
        self.disputes.iter_mut().find(|dispute| dispute.id == id)
    }

    pub fn decision(&self, id: u64) -> Option<&LeadDecision> {
        self.decisions.iter().find(|decision| decision.id == id)
    }

    pub fn verification(&self, id: u64) -> Option<&VerificationRecord> {
        self.verifications
            .iter()
            .find(|verification| verification.id == id)
    }

    pub fn verification_mut(&mut self, id: u64) -> Option<&mut VerificationRecord> {
        self.verifications
            .iter_mut()
            .find(|verification| verification.id == id)
    }

    /// The newest verification record of an assignment.
    pub fn last_verification(&self, assignment_id: u64) -> Option<&VerificationRecord> {
        self.verifications
            .iter()
            .rev()
            .find(|verification| verification.assignment_id == assignment_id)
    }

    /// Checks of an assignment that failed, have not passed since, and were
    /// not set aside by a review. In this order they are `C1`, `C2`, … to the
    /// Advisor.
    pub fn standing_failures(&self, assignment_id: u64) -> Vec<VerificationBlocker> {
        let Some(assignment) = self.assignment(assignment_id) else {
            return Vec::new();
        };
        let failures = match &assignment.open_failures {
            Some(open) => open.clone(),
            None => self.failures_recorded_before_3_0_2(assignment_id),
        };
        failures
            .into_iter()
            .filter(|failure| failure.is_failure() && !assignment.has_set_aside(failure))
            .collect()
    }

    /// Every reason a verification did not pass. A record from before 3.0.2
    /// names none; for the newest one they are read from the reports.
    pub fn blockers_of(&self, record: &VerificationRecord) -> Vec<VerificationBlocker> {
        if !record.blockers.is_empty() || record.outcome == VerificationOutcome::Passed {
            return record.blockers.clone();
        }
        if self
            .last_verification(record.assignment_id)
            .is_some_and(|last| last.id == record.id)
        {
            self.standing_failures(record.assignment_id)
        } else {
            Vec::new()
        }
    }

    /// 3.0.0 and 3.0.1 kept only the text of the check report, and only its
    /// first 16 lines: a failure that had scrolled off was held against the
    /// work and named nowhere. The last time each check is mentioned says how
    /// it stands.
    fn failures_recorded_before_3_0_2(&self, assignment_id: u64) -> Vec<VerificationBlocker> {
        let mut failed: BTreeMap<String, VerificationBlocker> = BTreeMap::new();
        for record in self.verifications.iter().filter(|record| {
            record.assignment_id == assignment_id
                && record.source == Some(EvidenceSource::ForegroundTool)
        }) {
            for line in record.detail.lines() {
                let Some((check, status)) = line
                    .strip_prefix('`')
                    .and_then(|rest| rest.rsplit_once("`: "))
                else {
                    continue;
                };
                if !status.starts_with("FAILED") {
                    failed.remove(check);
                    continue;
                }
                let changes_since = status
                    .split_once("STALE (")
                    .and_then(|(_, rest)| rest.split(' ').next()?.parse().ok())
                    .unwrap_or_default();
                failed.insert(
                    check.to_owned(),
                    VerificationBlocker {
                        kind: if changes_since > 0 {
                            BlockerKind::FailedEarlier
                        } else {
                            BlockerKind::Failed
                        },
                        check: check.to_owned(),
                        changes_since,
                        last_run_at_ms: record.finished_at_ms.unwrap_or(record.started_at_ms),
                        detail: String::new(),
                    },
                );
            }
        }
        failed.into_values().collect()
    }

    pub fn finding(&self, id: u64) -> Option<&Finding> {
        self.findings.iter().find(|finding| finding.id == id)
    }

    /// The parent assignment the mission is (or will return to) working on.
    pub fn parent_assignment(&self) -> Option<&Assignment> {
        self.interrupted_parent
            .and_then(|id| self.assignment(id))
            .or_else(|| {
                self.current()
                    .filter(|assignment| !assignment.is_temporary())
            })
            .or_else(|| {
                self.assignments
                    .iter()
                    .rev()
                    .find(|assignment| !assignment.is_temporary() && assignment.status.is_open())
            })
    }

    pub fn open_dispute(&self) -> Option<&Dispute> {
        self.disputes
            .iter()
            .rev()
            .find(|dispute| dispute.status == DisputeStatus::Open)
    }

    /// Open findings that do not block, for briefs and the sidebar.
    pub fn open_non_blocking_findings(&self) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(|finding| {
            finding.status == FindingStatus::Open && finding.severity != FindingSeverity::Blocking
        })
    }

    pub fn open_blocking_count(&self) -> usize {
        self.assignments
            .iter()
            .filter(|assignment| assignment.status.is_open())
            .map(|assignment| assignment.open_blocking.len())
            .sum()
    }

    /// Coder iterations so far, including those inherited from a migrated
    /// record.
    pub fn iterations(&self) -> u64 {
        self.inherited_iterations + self.metrics.coder_turns
    }

    pub fn is_active(&self) -> bool {
        !self.phase.is_terminal() && !self.paused_by_operator
    }

    pub fn note(&mut self, text: impl Into<String>) {
        self.pending_notices.push(text.into());
    }

    pub fn touch(&mut self, now_ms: i64) {
        self.updated_at_ms = now_ms;
    }
}

/// A one-line title for an objective: its first heading or sentence.
pub fn title_of(objective: &str) -> String {
    let first = objective
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Engineering mission");
    let cleaned = first.trim_start_matches('#').trim();
    clip(cleaned, 96)
}

/// Clips text to `limit` characters on a character boundary, marking the cut.
pub fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// A stable fingerprint of normalized text: lowercase, whitespace collapsed,
/// punctuation dropped, so the same objection phrased with different spacing
/// or capitalization is recognized as the same.
pub fn fingerprint(text: &str) -> String {
    let normalized: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let digest = Sha256::digest(normalized.as_bytes());
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// A fingerprint of the text exactly as it is.
pub fn fingerprint_exact(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_empty_ledger_totals_a_positive_zero() {
        let total = crate::mission::Accounting::default().total_metered_usd();
        assert_eq!(total, 0.0);
        assert!(total.is_sign_positive());
        assert_eq!(format!("${total:.4}"), "$0.0000");
    }

    use super::*;

    #[test]
    fn failures_of_a_3_0_1_record_are_read_from_its_reports() {
        // 3.0.1 wrote no list of failures, and its last report has no room
        // for the one that holds the work up.
        let record = |id: u64, detail: &str| {
            serde_json::json!({
                "id": id, "assignmentId": 24, "source": {"source": "foreground-tool"},
                "outcome": "failed", "detail": detail,
                "startedAtMs": id * 10, "finishedAtMs": id * 10
            })
        };
        let mut json = serde_json::to_value(Mission::new("/w", "Build it.", 1)).unwrap();
        json["assignments"] = serde_json::json!([{"id": 24, "title": "Fix the reset"}]);
        json["verifications"] = serde_json::json!([
            record(
                30,
                "`make test`: FAILED 1 in a row; current\n`cc && ./probe`: FAILED 1 in a row; STALE (2 file changes since it ran)"
            ),
            record(
                41,
                "`make test`: passed; current\n`make lint`: passed; current"
            ),
        ]);
        let mission: Mission = serde_json::from_value(json).unwrap();
        let standing = mission.standing_failures(24);
        assert_eq!(standing.len(), 1, "{standing:?}");
        assert_eq!(standing[0].check, "cc && ./probe");
        assert_eq!(standing[0].kind, BlockerKind::FailedEarlier);
        assert_eq!(standing[0].changes_since, 2);
        assert_eq!(standing[0].last_run_at_ms, 300);
        let last = mission.last_verification(24).unwrap();
        assert_eq!(mission.blockers_of(last), standing, "named for the newest");
        assert!(mission.blockers_of(&mission.verifications[0]).is_empty());
    }

    #[test]
    fn every_action_the_lead_can_name_reads_back_as_itself() {
        for verdict in LeadVerdict::ALL {
            assert_eq!(LeadVerdict::parse(verdict.as_str()), Some(verdict));
            let json = serde_json::to_value(verdict).unwrap();
            assert_eq!(json, verdict.as_str());
        }
        for (name, verdict) in [
            ("request advisor review", LeadVerdict::RequestAdvisorReview),
            ("fresh-verification", LeadVerdict::RepeatVerification),
            ("rotate-session", LeadVerdict::RecoverOperationalFailure),
            ("coder-correction", LeadVerdict::PerformCorrectiveWork),
        ] {
            assert_eq!(LeadVerdict::parse(name), Some(verdict), "{name}");
        }
    }

    #[test]
    fn fingerprint_ignores_case_spacing_and_punctuation() {
        assert_eq!(
            fingerprint("The parser PANICS on empty input."),
            fingerprint("the   parser panics on empty input")
        );
        assert_ne!(
            fingerprint("The parser panics on empty input."),
            fingerprint("The parser panics on long input.")
        );
    }

    #[test]
    fn title_takes_first_heading_without_hashes() {
        assert_eq!(
            title_of("\n\n# GoshDOS — Autonomous Engineering Mission\n## more"),
            "GoshDOS — Autonomous Engineering Mission"
        );
        assert_eq!(title_of(""), "Engineering mission");
    }

    #[test]
    fn new_mission_has_permanent_identity_and_full_objective() {
        let objective = "x".repeat(100_000);
        let mission = Mission::new("/w", objective.clone(), 5);
        assert_eq!(mission.objective.len(), 100_000);
        assert!(uuid::Uuid::parse_str(&mission.id).is_ok());
        assert_eq!(mission.schema_version, SCHEMA_VERSION);
        assert_eq!(mission.phase, Phase::Working);
    }

    #[test]
    fn mission_round_trips_through_json_with_defaults() {
        let mut mission = Mission::new("/w", "Build it", 1);
        let id = mission.allocate_id();
        mission.assignments.push(Assignment {
            id,
            kind: Some(AssignmentKind::Temporary {
                temporary: TemporaryKind::AuditFindings,
            }),
            origin: Some(AssignmentOrigin::Audit { review_id: 3 }),
            title: "Fix".into(),
            ..Assignment::default()
        });
        let json = serde_json::to_string(&mission).unwrap();
        let back: Mission = serde_json::from_str(&json).unwrap();
        assert_eq!(back, mission);
        // A record from a future minor change with fields missing still loads.
        let sparse: Mission = serde_json::from_str(r#"{"id":"m","objective":"o"}"#).unwrap();
        assert_eq!(sparse.id, "m");
        assert_eq!(sparse.next_id, 1);
    }

    #[test]
    fn lead_verdict_parses_every_documented_spelling() {
        for verdict in LeadVerdict::ALL {
            assert_eq!(LeadVerdict::parse(verdict.as_str()), Some(verdict));
        }
        assert_eq!(
            LeadVerdict::parse("Decision: **Perform corrective work**"),
            None,
            "a whole line is not a verdict; callers extract the value first"
        );
        assert_eq!(
            LeadVerdict::parse("perform corrective work"),
            Some(LeadVerdict::PerformCorrectiveWork)
        );
    }

    #[test]
    fn roadmap_progression_helpers() {
        let mut roadmap = Roadmap {
            documents: Vec::new(),
            phases: vec![
                RoadmapPhase {
                    id: "a".into(),
                    status: RoadmapPhaseStatus::Completed,
                    ..RoadmapPhase::default()
                },
                RoadmapPhase {
                    id: "b".into(),
                    ..RoadmapPhase::default()
                },
                RoadmapPhase {
                    id: "c".into(),
                    status: RoadmapPhaseStatus::Deferred,
                    ..RoadmapPhase::default()
                },
            ],
        };
        assert_eq!(roadmap.next_pending().map(|p| p.id.as_str()), Some("b"));
        assert!(!roadmap.all_settled());
        roadmap.phases[1].status = RoadmapPhaseStatus::Completed;
        assert!(roadmap.all_settled());
        assert_eq!(roadmap.completed_count(), 2);
    }
}
