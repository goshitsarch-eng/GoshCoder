//! Authoritative, persistent mission scope and roadmap authorization (GoshCoder 2.4.0).
//!
//! Distinguishes authorized progression through a user-approved engineering roadmap
//! (including related corrective work, verification fixes, audit hardening, and Ralph
//! continuation) from genuine scope expansion (unrelated features, architectural
//! replacement, cross-repository edits, new external services, budget increases, or
//! expanded Git publication permissions).
//!
//! Architectural invariants:
//! - Mission authorization lives in workspace-local authoritative `PersistedAutoState`
//!   and survives Ralph iterations, context compaction, fresh sessions, profile
//!   transitions, independent audits, hardening cycles, provider failover, advisor
//!   replacement, and application restarts.
//! - Roadmap documents are pinned by exact SHA-256 AND structural phase/objective
//!   fingerprints so ordinary progress checkbox/status updates remain valid while
//!   material roadmap additions cannot silently self-expand authorization.
//! - Jev may recommend a classification for genuinely ambiguous work, but Rust
//!   deterministically validates every recommendation against authoritative policy,
//!   exclusions, workspace boundaries, roadmap integrity, and budgets. Jev and
//!   models can NEVER independently expand user authorization.
//! - Portable configuration imports can NEVER silently grant mission authorization,
//!   raise autonomy beyond local policy, lift exclusions, or authorize new
//!   repositories, expenditure limits, external services, or Git destinations.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    auto_config::AutoSettings,
    decision::{Answer, DecisionRequest, DecisionResponse, Question},
};

/// Maximum roadmap document size read during pinning or integrity verification (1 MiB).
pub const MAX_ROADMAP_BYTES: usize = 1024 * 1024;
/// Maximum persisted scope decision history entries.
const MAX_DECISION_HISTORY: usize = 50;

/// User-facing scope autonomy policy configurable in `auto.json` (global/project)
/// and overridable per explicit workspace mission authorization.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeAutonomyPolicy {
    /// Complete only the explicitly assigned task/phase; ask before advancing to any new roadmap phase.
    StrictTaskScope,
    /// Progress automatically through explicitly approved roadmap phases and permitted corrective work.
    #[default]
    ApprovedRoadmapProgression,
    /// Progress through approved roadmap phases plus bounded related improvements directly supporting them.
    ApprovedRoadmapWithBoundedImprovements,
    /// Ask the user before any material scope expansion (or unapproved roadmap transition).
    AskBeforeMaterialExpansion,
}

impl ScopeAutonomyPolicy {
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

    pub const fn title(self) -> &'static str {
        match self {
            Self::StrictTaskScope => "Strict task scope",
            Self::ApprovedRoadmapProgression => "Approved roadmap progression",
            Self::ApprovedRoadmapWithBoundedImprovements => {
                "Approved roadmap with bounded related improvements"
            }
            Self::AskBeforeMaterialExpansion => "Ask before any material scope expansion",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::StrictTaskScope => {
                "Complete only the currently assigned task/phase; escalate before starting any next roadmap phase."
            }
            Self::ApprovedRoadmapProgression => {
                "Automatically advance through explicitly authorized roadmap phases and required corrective work without repeated scope prompts."
            }
            Self::ApprovedRoadmapWithBoundedImprovements => {
                "Advance through authorized roadmap phases plus bounded related improvements, tests, and documentation."
            }
            Self::AskBeforeMaterialExpansion => {
                "Progress through explicitly authorized phases/tasks while pausing for approval before any material scope expansion."
            }
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "strict" | "strict-task-scope" | "strict_task_scope" | "task-only" => {
                Some(Self::StrictTaskScope)
            }
            "roadmap"
            | "approved-roadmap"
            | "approved-roadmap-progression"
            | "approved_roadmap_progression" => Some(Self::ApprovedRoadmapProgression),
            "bounded"
            | "roadmap-bounded"
            | "approved-roadmap-with-bounded-improvements"
            | "approved_roadmap_with_bounded_improvements" => {
                Some(Self::ApprovedRoadmapWithBoundedImprovements)
            }
            "ask"
            | "ask-before-expansion"
            | "ask-before-material-expansion"
            | "ask_before_material_expansion" => Some(Self::AskBeforeMaterialExpansion),
            _ => None,
        }
    }

    /// Monotonic permissiveness rank used by portable import guards so an imported
    /// config can NEVER silently broaden local scope autonomy.
    pub const fn permissiveness_rank(self) -> u8 {
        match self {
            Self::StrictTaskScope => 0,
            Self::AskBeforeMaterialExpansion => 1,
            Self::ApprovedRoadmapProgression => 2,
            Self::ApprovedRoadmapWithBoundedImprovements => 3,
        }
    }

    pub const fn allows_automatic_roadmap_progression(self) -> bool {
        matches!(
            self,
            Self::ApprovedRoadmapProgression
                | Self::ApprovedRoadmapWithBoundedImprovements
                | Self::AskBeforeMaterialExpansion
        )
    }

    pub const fn next(self) -> Self {
        match self {
            Self::StrictTaskScope => Self::ApprovedRoadmapProgression,
            Self::ApprovedRoadmapProgression => Self::ApprovedRoadmapWithBoundedImprovements,
            Self::ApprovedRoadmapWithBoundedImprovements => Self::AskBeforeMaterialExpansion,
            Self::AskBeforeMaterialExpansion => Self::StrictTaskScope,
        }
    }

    pub const fn prev(self) -> Self {
        match self {
            Self::StrictTaskScope => Self::AskBeforeMaterialExpansion,
            Self::ApprovedRoadmapProgression => Self::StrictTaskScope,
            Self::ApprovedRoadmapWithBoundedImprovements => Self::ApprovedRoadmapProgression,
            Self::AskBeforeMaterialExpansion => Self::ApprovedRoadmapWithBoundedImprovements,
        }
    }
}

impl fmt::Display for ScopeAutonomyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Behavior when genuine scope expansion is detected.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeExpansionPolicy {
    /// Pause with an actionable clarification prompt offering explicit user decisions.
    #[default]
    AskUser,
    /// Deterministically reject and pause without offering silent continuation.
    Block,
}

impl ScopeExpansionPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AskUser => "ask-user",
            Self::Block => "block",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::AskUser => "Ask user before proceeding",
            Self::Block => "Block expansion automatically",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" | "ask-user" | "ask_user" | "prompt" => Some(Self::AskUser),
            "block" | "reject" | "deny" => Some(Self::Block),
            _ => None,
        }
    }

    pub const fn toggle(self) -> Self {
        match self {
            Self::AskUser => Self::Block,
            Self::Block => Self::AskUser,
        }
    }
}

/// Configuration-layer mission scope defaults persisted in `auto.json` (global/project).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MissionScopeSettings {
    /// Default scope autonomy policy for missions in this scope.
    pub policy: ScopeAutonomyPolicy,
    /// Action when genuine scope expansion is detected.
    pub on_scope_expansion: ScopeExpansionPolicy,
    /// Permit corrective work directly required to satisfy verification, audits, or approved phases.
    pub allow_related_corrective_work: bool,
    /// Permit bounded related improvements (e.g. targeted refactors/tests/docs) when policy allows.
    pub allow_bounded_improvements: bool,
    /// Consult Jev for genuinely ambiguous scope classification (Rust always validates output).
    pub use_jev_for_ambiguous_scope: bool,
    /// Default relative roadmap paths scanned when authorizing a mission roadmap.
    pub default_roadmap_paths: Vec<String>,
    /// Explicit exclusions that must always require user authorization.
    pub default_exclusions: Vec<String>,
}

impl Default for MissionScopeSettings {
    fn default() -> Self {
        Self {
            policy: ScopeAutonomyPolicy::ApprovedRoadmapProgression,
            on_scope_expansion: ScopeExpansionPolicy::AskUser,
            allow_related_corrective_work: true,
            allow_bounded_improvements: false,
            use_jev_for_ambiguous_scope: true,
            default_roadmap_paths: vec![
                "ROADMAP.md".to_owned(),
                "docs/ROADMAP.md".to_owned(),
                "PLAN.md".to_owned(),
            ],
            default_exclusions: Vec::new(),
        }
    }
}

impl MissionScopeSettings {
    pub fn sanitized(&self) -> Self {
        let mut out = self.clone();
        out.default_roadmap_paths = out
            .default_roadmap_paths
            .into_iter()
            .map(|p| normalize_rel_path(&p))
            .filter(|p| !p.is_empty() && !p.starts_with('/') && !path_has_parent_traversal(p))
            .collect();
        dedup_preserve_order(&mut out.default_roadmap_paths);
        out.default_exclusions = out
            .default_exclusions
            .into_iter()
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty())
            .collect();
        dedup_preserve_order(&mut out.default_exclusions);
        // Bounded improvements are only effective under the bounded policy.
        if out.policy != ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements {
            out.allow_bounded_improvements = false;
        }
        out
    }

    /// Returns a safe portable copy suitable for export (strips workspace-local assumptions
    /// and downgrades overly broad autonomy to explicit confirmation on import).
    pub fn portable(&self) -> Self {
        let mut out = self.sanitized();
        if out.policy == ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements {
            out.policy = ScopeAutonomyPolicy::AskBeforeMaterialExpansion;
            out.allow_bounded_improvements = false;
        }
        out
    }
}

/// Categories of corrective work that can be pre-authorized for a mission.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CorrectiveWorkCategory {
    #[default]
    VerificationDefects,
    AuditHardening,
    DocumentationAndTests,
    BuildAndToolingFixes,
    RegressionFixes,
}

impl CorrectiveWorkCategory {
    pub const ALL: [Self; 5] = [
        Self::VerificationDefects,
        Self::AuditHardening,
        Self::DocumentationAndTests,
        Self::BuildAndToolingFixes,
        Self::RegressionFixes,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VerificationDefects => "verification-defects",
            Self::AuditHardening => "audit-hardening",
            Self::DocumentationAndTests => "documentation-and-tests",
            Self::BuildAndToolingFixes => "build-and-tooling-fixes",
            Self::RegressionFixes => "regression-fixes",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::VerificationDefects => "Defects discovered during verification",
            Self::AuditHardening => "Audit hardening & finding resolution",
            Self::DocumentationAndTests => "Documentation and tests for approved features",
            Self::BuildAndToolingFixes => "Build and test-harness fixes",
            Self::RegressionFixes => "Regression fixes in affected subsystems",
        }
    }
}

/// Progression status of a single authorized roadmap phase.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoadmapPhaseStatus {
    #[default]
    AuthorizedPending,
    InProgress,
    Completed,
    Deferred,
}

impl RoadmapPhaseStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthorizedPending => "authorized-pending",
            Self::InProgress => "in-progress",
            Self::Completed => "completed",
            Self::Deferred => "deferred",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::AuthorizedPending => "authorized",
            Self::InProgress => "active",
            Self::Completed => "done",
            Self::Deferred => "deferred",
        }
    }
}

/// Authoritative pinned snapshot of a user-authorized roadmap document.
///
/// Storing `authorized_sha256`, `authorized_canonical_content_sha256`, and
/// `structural_fingerprint` + `authorized_phase_keys` ensures ONLY explicitly
/// allowlisted progress-state toggles (`- [ ]` -> `- [x]`, trailing status badges,
/// or single-line `Status:`/`Progress:` metadata updates) remain valid while ANY
/// added prose, added content under notes/progress headings, deleted requirement or
/// constraint, moved objective, or new phase is deterministically detected and blocked
/// from self-authorizing (R6-04).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthorizedRoadmapDocument {
    /// Workspace-relative POSIX path confined inside workspace root.
    pub path: String,
    /// Exact SHA-256 hex digest at the time the user authorized this document.
    pub authorized_sha256: String,
    /// SHA-256 hex digest over the full progress-allowlist-canonicalized document
    /// (preserves hierarchy, prose, constraints, and ordering; normalizes ONLY
    /// allowlisted progress markers).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub authorized_canonical_content_sha256: String,
    /// SHA-256 hex digest over sorted normalized structural phase/objective keys.
    pub structural_fingerprint: String,
    /// Normalized headings & objective items authorized in this document.
    pub authorized_phase_keys: Vec<String>,
    /// Monotonic document authorization revision incremented only by explicit user approval.
    pub revision: u32,
    /// Unix epoch milliseconds when authorized.
    pub authorized_at_ms: i64,
}

/// Single explicitly authorized roadmap phase.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthorizedRoadmapPhase {
    /// Stable normalized identifier (e.g. `phase-4-native-e1000-networking`).
    pub phase_id: String,
    /// Human-readable phase title.
    pub title: String,
    /// Optional workspace-relative roadmap document path where this phase originated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_document: Option<String>,
    /// Current lifecycle status of this phase.
    pub status: RoadmapPhaseStatus,
    /// Bounded deliverables/checklist objectives authorized within this phase.
    pub objectives: Vec<String>,
}

/// Five-way scope classification shared between deterministic Rust policy and Jev recommendations.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeClassification {
    AuthorizedRoadmapProgression,
    RelatedCorrectiveWork,
    BoundedDiscretionaryImprovement,
    GenuineScopeExpansion,
    #[default]
    InsufficientEvidence,
}

impl ScopeClassification {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthorizedRoadmapProgression => "authorized-roadmap-progression",
            Self::RelatedCorrectiveWork => "related-corrective-work",
            Self::BoundedDiscretionaryImprovement => "bounded-discretionary-improvement",
            Self::GenuineScopeExpansion => "genuine-scope-expansion",
            Self::InsufficientEvidence => "insufficient-evidence",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::AuthorizedRoadmapProgression => "Authorized roadmap progression",
            Self::RelatedCorrectiveWork => "Related corrective work",
            Self::BoundedDiscretionaryImprovement => "Bounded discretionary improvement",
            Self::GenuineScopeExpansion => "Genuine scope expansion",
            Self::InsufficientEvidence => "Insufficient evidence to classify",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "authorized_roadmap_progression" | "authorized-roadmap-progression" => {
                Some(Self::AuthorizedRoadmapProgression)
            }
            "related_corrective_work" | "related-corrective-work" => {
                Some(Self::RelatedCorrectiveWork)
            }
            "bounded_discretionary_improvement" | "bounded-discretionary-improvement" => {
                Some(Self::BoundedDiscretionaryImprovement)
            }
            "genuine_scope_expansion" | "genuine-scope-expansion" => {
                Some(Self::GenuineScopeExpansion)
            }
            "insufficient_evidence" | "insufficient-evidence" => Some(Self::InsufficientEvidence),
            _ => None,
        }
    }
}

/// Explicit user decisions available when GoshCoder pauses for a scope clarification.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScopeDecisionOption {
    ApproveActionOnly,
    ApproveRoadmapPhase,
    ApproveExistingRoadmapProgression,
    RejectExpansion,
    #[default]
    PauseMission,
}

impl ScopeDecisionOption {
    pub const ALL: [Self; 5] = [
        Self::ApproveActionOnly,
        Self::ApproveRoadmapPhase,
        Self::ApproveExistingRoadmapProgression,
        Self::RejectExpansion,
        Self::PauseMission,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApproveActionOnly => "approve-action",
            Self::ApproveRoadmapPhase => "approve-phase",
            Self::ApproveExistingRoadmapProgression => "approve-roadmap",
            Self::RejectExpansion => "reject",
            Self::PauseMission => "pause",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::ApproveActionOnly => "Approve this action only",
            Self::ApproveRoadmapPhase => "Approve this roadmap phase",
            Self::ApproveExistingRoadmapProgression => {
                "Approve progression through the existing roadmap"
            }
            Self::RejectExpansion => "Reject the proposed expansion",
            Self::PauseMission => "Pause the mission",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "approve-action" | "approve_action" | "action" | "once" => {
                Some(Self::ApproveActionOnly)
            }
            "approve-phase" | "approve_phase" | "phase" => Some(Self::ApproveRoadmapPhase),
            "approve-roadmap" | "approve_roadmap" | "roadmap" | "approve-all" => {
                Some(Self::ApproveExistingRoadmapProgression)
            }
            "reject" | "reject-expansion" | "reject_expansion" | "deny" => {
                Some(Self::RejectExpansion)
            }
            "pause" | "pause-mission" | "pause_mission" | "hold" => Some(Self::PauseMission),
            _ => None,
        }
    }
}

/// Actionable pending scope clarification persisted in `PersistedAutoState` across restarts
/// and cancellations until explicitly resolved by the user.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PendingScopeClarification {
    pub request_id: String,
    /// Deterministic SHA-256 fingerprint of the proposed work + target phase (bound to
    /// `reviewed_roadmap_digests` when roadmap drift is present so rev A -> rev B edits
    /// invalidate pending approvals; R8-04).
    pub question_fingerprint: String,
    /// Unbound request fingerprint (`compute_question_fingerprint`) preserved alongside
    /// `question_fingerprint` so `RejectExpansion` blocks repeated identical requests cleanly
    /// even when roadmap drift was present during rejection (R8-04).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_question_fingerprint: String,
    pub proposed_work: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_phase_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_phase_title: Option<String>,
    pub why_outside_scope: String,
    pub existing_authorization_summary: String,
    pub consequences_proceed: String,
    pub consequences_stop: String,
    pub classification: ScopeClassification,
    /// `"deterministic-rust"`, `"jev-validated"`, or `"advisor-escalation"`.
    pub classification_source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detected_roadmap_drift: Vec<String>,
    /// Canonical content SHA-256 of each pinned roadmap document at the exact moment
    /// this clarification was presented to the user (R8-04). `ApproveExistingRoadmapProgression`
    /// verifies on-disk content still matches before repinning!
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reviewed_roadmap_digests: BTreeMap<String, String>,
    pub available_decisions: Vec<ScopeDecisionOption>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisor_consultation_id: Option<u64>,
    pub created_at_ms: i64,
}

/// Immutable audit log entry recording an explicit user scope decision.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ScopeDecisionRecord {
    pub decision_id: String,
    pub request_id: String,
    pub question_fingerprint: String,
    pub proposed_work: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_phase_id: Option<String>,
    pub decision: ScopeDecisionOption,
    pub decided_by: String,
    pub authorization_revision: u32,
    pub decided_at_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// Authoritative workspace-local mission scope and roadmap authorization record.
///
/// Stored on `PersistedAutoState.mission_scope` so it survives Ralph iterations,
/// context compaction, fresh sessions, profile switches, independent audits,
/// hardening cycles, provider failover, advisor replacement, and restarts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MissionAuthorizationRecord {
    pub mission_id: String,
    pub policy: ScopeAutonomyPolicy,
    pub on_scope_expansion: ScopeExpansionPolicy,
    pub approved_objectives: Vec<String>,
    pub roadmap_documents: Vec<AuthorizedRoadmapDocument>,
    pub approved_phases: Vec<AuthorizedRoadmapPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_phase_id: Option<String>,
    pub permitted_corrective_work: Vec<CorrectiveWorkCategory>,
    pub explicit_exclusions: Vec<String>,
    /// Canonical workspace boundaries (defaults to `[workspace_root]`; cross-repo edits
    /// outside these boundaries always require explicit user authorization).
    pub workspace_boundaries: Vec<String>,
    /// Summary references to authorized Git repo IDs (informational cross-reference;
    /// actual publication ALWAYS enforces `settings.git.authorized_repositories`!).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_publication_repo_ids: Vec<String>,
    /// Optional mission expenditure ceiling (effective ceiling is always the stricter
    /// minimum of this cap and `settings.budgets.total_task.max_metered_cost_usd`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_expenditure_usd: Option<f64>,
    /// One-off approved actions (`question_fingerprint` -> description).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub approved_one_off_actions: BTreeMap<String, String>,
    /// Explicitly rejected expansions (`question_fingerprint` -> description).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rejected_expansions: BTreeMap<String, String>,
    /// Monotonic revision incremented ONLY by explicit user authorization/decisions.
    pub authorization_revision: u32,
    /// Monotonic scope epoch incremented whenever the mission is re-authorized or
    /// its autonomy policy is tightened so prior one-off decisions never outlive
    /// the authorization baseline that justified them (R6-04).
    #[serde(default)]
    pub scope_epoch: u32,
    pub authorized_at_ms: i64,
    pub updated_at_ms: i64,
    /// Monotonic generation incremented whenever `pending_clarification` is installed,
    /// replaced, or cleared so concurrent scope decisions and evaluations cannot race (R8-05).
    #[serde(default)]
    pub pending_clarification_generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_clarification: Option<PendingScopeClarification>,
    /// SHA-256 digests of substantive lines already present in workspace `.ralph/*.md`
    /// task files at the exact moment the operator explicitly authorized this mission (2.4.3).
    /// Allows mature existing missions (e.g. GoshDOS with pre-existing iteration logs) to
    /// authorize a roadmap without choking on their own pre-existing history while still
    /// enforcing hard-block signals, explicit exclusions, and full scope validation on every
    /// newly added or modified line.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub authorized_ralph_baseline_line_hashes: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decision_history: Vec<ScopeDecisionRecord>,
}

/// Integrity verification result for a pinned roadmap document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RoadmapIntegrity {
    /// Raw file bytes match the exact SHA-256 captured at user authorization time.
    Unchanged,
    /// Raw file changed, but ONLY progress/checkbox/notes updates occurred — zero new
    /// structural phases or objective items were added.
    ProgressUpdateOnly,
    /// Material additions (new headings, phases, or checklist items) appeared after user
    /// authorization. Roadmap files cannot silently self-expand authorization!
    MaterialExpansionDetected { added_items: Vec<String> },
    /// Pinned roadmap file disappeared, escaped workspace confinement, or exceeded limits.
    MissingOrUnsafe { reason: String },
}

/// High-level hint describing the category of proposed work being evaluated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopeWorkCategory {
    RoadmapPhaseTransition,
    InvestigationToImplementation,
    CorrectiveWork(CorrectiveWorkCategory),
    BoundedImprovement,
    GitAutomation,
    ArchitectureReplacement,
    UnrelatedFeature,
    Unknown,
}

/// Structured input to the deterministic Rust scope evaluator.
#[derive(Clone, Debug, Default)]
pub struct ScopeEvaluationRequest<'a> {
    pub proposed_work: &'a str,
    pub target_phase_id: Option<&'a str>,
    pub category_hint: Option<ScopeWorkCategory>,
    pub touched_paths: &'a [String],
    pub external_services_added: &'a [String],
    pub requests_budget_increase: bool,
    pub requests_git_permission_expansion: bool,
    pub advisor_consultation_id: Option<u64>,
}

/// Deterministic Rust evaluation outcome for proposed work.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScopeEvaluationOutcome {
    /// Deterministically authorized — continue without Jev or user interruption.
    Authorized {
        classification: ScopeClassification,
        matched_phase_id: Option<String>,
        reason: String,
        source: String,
    },
    /// Previously rejected by the user — remain blocked without re-asking.
    RejectedPreviously {
        question_fingerprint: String,
        reason: String,
    },
    /// Genuinely ambiguous — caller may optionally consult Jev (validated by Rust)
    /// before pausing with a `PendingScopeClarification`.
    NeedsClassification {
        question_fingerprint: String,
        reason: String,
        detected_roadmap_drift: Vec<String>,
    },
    /// Hard-blocked or clearly outside authorized scope — pause safely with clarification.
    RequiresUserDecision {
        clarification: Box<PendingScopeClarification>,
    },
    /// Durable persistence of a scope transition or clarification failed (fail closed; R6-05).
    PersistenceError { reason: String },
}

/// Parsed Jev scope classification recommendation (untrusted until validated by Rust!).
#[derive(Clone, Debug, PartialEq)]
pub struct JevScopeRecommendation {
    pub classification: ScopeClassification,
    pub matched_phase_id: Option<String>,
    pub confidence: f64,
    pub rationale: String,
    pub provider: String,
    pub model: String,
}

/// Result of applying an explicit user scope decision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppliedScopeDecision {
    pub decision: ScopeDecisionOption,
    pub should_resume: bool,
    pub summary: String,
    pub authorization_revision: u32,
}

// ---------------------------------------------------------------------------
// Path Normalization, Structural Roadmap Parsing, and Tamper Detection
// ---------------------------------------------------------------------------

pub fn normalize_rel_path(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    while s.ends_with('/') && s.len() > 1 {
        s.pop();
    }
    s
}

pub fn path_has_parent_traversal(path: &str) -> bool {
    path.replace('\\', "/")
        .split('/')
        .any(|seg| seg == ".." || seg.contains('\0'))
}

/// Produces a stable slug identifier for a roadmap phase heading.
pub fn slugify_phase_id(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "phase".to_owned()
    } else {
        out
    }
}

/// Strips checkbox markers and trailing progress annotations while PRESERVING
/// exact case (so changing `src/Foo.rs` to `src/foo.rs` in a case-sensitive
/// workspace triggers roadmap drift rather than qualifying as a progress update; R7-04).
fn normalize_structural_text_case_preserving(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    // Strip markdown checkbox prefixes: `[ ] `, `[x] `, `[X] `, `[-] `
    for prefix in ["[ ]", "[x]", "[X]", "[-]"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start().to_owned();
            break;
        }
    }
    // Strip leading/trailing status emojis/badges
    for badge in [
        "✅",
        "✔",
        "☑",
        "⏳",
        "🔄",
        "[DONE]",
        "[COMPLETED]",
        "[WIP]",
        "[IN PROGRESS]",
    ] {
        s = s.replace(badge, " ");
    }
    // Strip trailing status annotations like `(done)`, `(completed)`, `(in progress)`, `— done`
    loop {
        let lower = s.trim_end().to_ascii_lowercase();
        let trimmed = s.trim_end();
        let stripped = [
            "(done)",
            "(complete)",
            "(completed)",
            "(in progress)",
            "(in-progress)",
            "(verified)",
            "(wip)",
            "(passed)",
            "— done",
            "- done",
            "— completed",
            "- completed",
            "— verified",
            "- verified",
            "— in progress",
            "- in progress",
        ]
        .iter()
        .find_map(|suffix| {
            lower.ends_with(suffix).then(|| {
                trimmed[..trimmed.len() - suffix.len()]
                    .trim_end()
                    .to_owned()
            })
        });
        match stripped {
            Some(next) if next.len() < s.len() => s = next,
            _ => break,
        }
    }
    // Collapse internal whitespace while preserving exact case sensitivity.
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lowercased structural text used for fuzzy token matching (NEVER for case-sensitive
/// roadmap canonicalization!).
fn normalize_structural_text(raw: &str) -> String {
    normalize_structural_text_case_preserving(raw).to_ascii_lowercase()
}

fn is_allowed_status_metadata_value(value: &str) -> bool {
    let norm = value.trim().to_ascii_lowercase();
    if norm.is_empty() || norm.len() > 64 {
        return false;
    }
    let words: Vec<&str> = norm
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '/' && c != '%')
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() || words.len() > 8 {
        return false;
    }
    words.iter().all(|w| {
        matches!(
            *w,
            "pending"
                | "todo"
                | "open"
                | "planned"
                | "authorized"
                | "active"
                | "in"
                | "progress"
                | "in-progress"
                | "wip"
                | "done"
                | "complete"
                | "completed"
                | "verified"
                | "passed"
                | "blocked"
                | "paused"
                | "deferred"
                | "iteration"
                | "phase"
                | "of"
                | "clean"
        ) || w
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '/' | '%' | '-' | '.'))
    })
}

/// Strips ONLY explicitly allowlisted progress-state updates from a single line
/// while preserving heading levels, list indentation/hierarchy, constraints,
/// requirements, prose paragraphs, and exact line ordering (R6-04).
fn canonicalize_roadmap_line_for_progress_only(raw_line: &str, in_code_fence: bool) -> String {
    let trimmed_end = raw_line.trim_end();
    if in_code_fence || trimmed_end.trim().is_empty() {
        return trimmed_end.to_owned();
    }
    let indent_len = trimmed_end.len() - trimmed_end.trim_start().len();
    let indent = &trimmed_end[..indent_len];
    let body = &trimmed_end[indent_len..];

    // 1. Markdown heading: preserve exact `#` level, normalize ONLY trailing status badges.
    let hash_count = body.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hash_count)
        && body
            .as_bytes()
            .get(hash_count)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        let title_raw = body[hash_count..].trim().trim_end_matches('#').trim();
        let norm_title = normalize_structural_text_case_preserving(title_raw);
        return format!("{indent}{} {norm_title}", "#".repeat(hash_count));
    }

    // 2. Checklist or bullet/numbered item: preserve exact indent & list structure,
    //    normalize ONLY checkbox toggle `[ ]`/`[x]`/`[X]`/`[-]` and trailing status badges.
    let bullet_split: Option<(&str, &str)> = if let Some(rest) = body
        .strip_prefix("- ")
        .or_else(|| body.strip_prefix("* "))
        .or_else(|| body.strip_prefix("+ "))
    {
        Some(("-", rest.trim()))
    } else {
        let digits = body.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0
            && matches!(body.as_bytes().get(digits), Some(b'.' | b')'))
            && body
                .as_bytes()
                .get(digits + 1)
                .is_some_and(|b| b.is_ascii_whitespace())
        {
            Some((&body[..=digits], body[digits + 1..].trim()))
        } else {
            None
        }
    };
    if let Some((marker, item_body)) = bullet_split {
        let norm_item = normalize_structural_text_case_preserving(item_body);
        return format!("{indent}{marker} {norm_item}");
    }

    // 3. Explicit single-line `Status: <status-token>` or `Progress: <fraction/status>`
    //    metadata field: ONLY allowlisted short status values are normalized; any
    //    arbitrary requirement prose remains verbatim so edits trigger drift!
    if let Some((label, value)) = body.split_once(':') {
        let label_norm = label.trim().trim_matches('*').trim().to_ascii_lowercase();
        if matches!(label_norm.as_str(), "status" | "progress" | "phase status")
            && is_allowed_status_metadata_value(value)
        {
            return format!("{indent}{label_norm}: <status>");
        }
    }

    // 4. All other lines (prose paragraphs, constraints, exclusions, architecture notes,
    //    anything inside `## Notes` or `## Progress`): keep canonical verbatim text
    //    (collapsing only redundant internal whitespace) so adding prose, adding
    //    items under Notes/Progress, or removing constraints ALWAYS triggers drift!
    format!(
        "{indent}{}",
        body.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

/// Computes the canonical progress-invariant representation of a roadmap document
/// using a strict allowlist of progress-only transformations (R6-04).
pub fn canonicalize_roadmap_for_progress_only(content: &str) -> String {
    let mut out = Vec::new();
    let mut in_code_fence = false;
    for raw_line in content.replace("\r\n", "\n").split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            out.push(trimmed.to_owned());
            in_code_fence = !in_code_fence;
            continue;
        }
        let canon = canonicalize_roadmap_line_for_progress_only(raw_line, in_code_fence);
        if !canon.trim().is_empty() || in_code_fence {
            out.push(canon);
        }
    }
    out.join("\n")
}

/// Parsed structure extracted from a markdown roadmap document.
#[derive(Clone, Debug, Default)]
pub struct ParsedRoadmapStructure {
    pub structural_keys: Vec<String>,
    pub structural_fingerprint: String,
    pub canonical_content_sha256: String,
    pub phases: Vec<AuthorizedRoadmapPhase>,
}

/// Parses headings and checklist/bullet objectives from a markdown roadmap document.
pub fn parse_roadmap_markdown(content: &str, source_doc: Option<&str>) -> ParsedRoadmapStructure {
    let mut keys = BTreeSet::new();
    let mut phases: Vec<AuthorizedRoadmapPhase> = Vec::new();
    let mut in_code_fence = false;
    let mut seen_any_heading = false;
    let mut in_non_phase_notes = false;
    let mut non_phase_notes_level = 0usize;
    let mut used_ids = BTreeSet::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence || trimmed.is_empty() {
            continue;
        }

        // Heading detection (`#`..`######`)
        let hash_count = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hash_count)
            && trimmed
                .as_bytes()
                .get(hash_count)
                .is_some_and(|b| b.is_ascii_whitespace())
        {
            let title_raw = trimmed[hash_count..].trim().trim_end_matches('#').trim();
            let norm = normalize_structural_text(title_raw);
            if norm.is_empty() {
                continue;
            }
            seen_any_heading = true;
            keys.insert(format!("h:{hash_count}:{norm}"));
            let is_non_phase_meta_heading = matches!(
                norm.as_str(),
                "notes"
                    | "progress"
                    | "status"
                    | "changelog"
                    | "history"
                    | "log"
                    | "progress log"
                    | "current status"
                    | "exclusions"
                    | "constraints"
                    | "non-goals"
            );
            if is_non_phase_meta_heading {
                in_non_phase_notes = true;
                non_phase_notes_level = hash_count;
                continue;
            }
            if in_non_phase_notes && hash_count <= non_phase_notes_level {
                in_non_phase_notes = false;
            }
            if in_non_phase_notes {
                continue;
            }
            // Treat level 2/3 headings (or level 1 if named "Phase ...") as roadmap phases.
            let is_phase_heading = hash_count == 2
                || hash_count == 3
                || norm.starts_with("phase ")
                || norm.starts_with("milestone ")
                || norm.starts_with("stage ");
            if is_phase_heading {
                let mut pid = slugify_phase_id(&norm);
                let base = pid.clone();
                let mut suffix = 2u32;
                while !used_ids.insert(pid.clone()) {
                    pid = format!("{base}-{suffix}");
                    suffix += 1;
                }
                let lower_raw = title_raw.to_ascii_lowercase();
                let status = if lower_raw.contains("(done)")
                    || lower_raw.contains("(complete)")
                    || lower_raw.contains("(completed)")
                    || lower_raw.contains("(finished)")
                    || lower_raw.contains("[done]")
                    || lower_raw.contains("[complete]")
                    || lower_raw.contains("[completed]")
                    || lower_raw.contains("[finished]")
                    || title_raw.contains('✅')
                {
                    RoadmapPhaseStatus::Completed
                } else {
                    RoadmapPhaseStatus::AuthorizedPending
                };
                phases.push(AuthorizedRoadmapPhase {
                    phase_id: pid,
                    title: title_raw.to_owned(),
                    source_document: source_doc.map(ToOwned::to_owned),
                    status,
                    objectives: Vec::new(),
                });
            }
            continue;
        }

        // Bullet or numbered checklist item
        let indent_len = raw_line.len() - raw_line.trim_start().len();
        let item_body = if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            Some(rest.trim())
        } else {
            // Numbered item like `1. Foo`
            let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0
                && matches!(trimmed.as_bytes().get(digits), Some(b'.' | b')'))
                && trimmed
                    .as_bytes()
                    .get(digits + 1)
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                Some(trimmed[digits + 1..].trim())
            } else {
                None
            }
        };

        if let Some(body) = item_body {
            let norm = normalize_structural_text(body);
            if norm.is_empty() {
                continue;
            }
            let parent_key = phases
                .last()
                .map(|p| p.phase_id.as_str())
                .unwrap_or("_root");
            keys.insert(format!("i:{parent_key}:{norm}"));
            if in_non_phase_notes {
                continue;
            }
            // R6-23: In a heading-free checklist, each top-level bullet item (indent == 0)
            // synthesizes its own phase, while indented sub-bullets attach to the preceding
            // phase. When headings are present, bullets attach as objectives of the current
            // phase heading.
            let synthesize_per_item = !seen_any_heading && indent_len == 0;
            if !synthesize_per_item && let Some(cur_phase) = phases.last_mut() {
                if cur_phase.objectives.len() < 32 {
                    cur_phase.objectives.push(body.to_owned());
                }
            } else {
                let mut pid = slugify_phase_id(&norm);
                let base = pid.clone();
                let mut suffix = 2u32;
                while !used_ids.insert(pid.clone()) {
                    pid = format!("{base}-{suffix}");
                    suffix += 1;
                }
                let done = body.starts_with("[x]") || body.starts_with("[X]");
                phases.push(AuthorizedRoadmapPhase {
                    phase_id: pid,
                    title: body
                        .trim_start_matches("[ ]")
                        .trim_start_matches("[x]")
                        .trim_start_matches("[X]")
                        .trim()
                        .to_owned(),
                    source_document: source_doc.map(ToOwned::to_owned),
                    status: if done {
                        RoadmapPhaseStatus::Completed
                    } else {
                        RoadmapPhaseStatus::AuthorizedPending
                    },
                    objectives: vec![body.to_owned()],
                });
            }
        }
    }

    // If a heading phase did not carry an explicit `(Complete)` tag but has checklist
    // items (`[x]` / `[ ]`) and EVERY checklist item under it is checked, mark it Completed
    // so `active_phase_id` starts at the first phase with remaining incomplete work.
    for phase in &mut phases {
        if phase.status == RoadmapPhaseStatus::AuthorizedPending && !phase.objectives.is_empty() {
            let mut checked = 0usize;
            let mut unchecked = 0usize;
            for obj in &phase.objectives {
                let t = obj.trim_start();
                if t.starts_with("[x]") || t.starts_with("[X]") {
                    checked += 1;
                } else if t.starts_with("[ ]") {
                    unchecked += 1;
                }
            }
            if checked > 0 && unchecked == 0 {
                phase.status = RoadmapPhaseStatus::Completed;
            }
        }
    }

    let structural_keys: Vec<String> = keys.into_iter().collect();
    let mut hasher = Sha256::new();
    hasher.update(b"goshcoder-roadmap-struct-v2\0");
    for k in &structural_keys {
        hasher.update(k.as_bytes());
        hasher.update([0]);
    }
    let structural_fingerprint = hex_digest(&hasher.finalize());
    let canonical_content = canonicalize_roadmap_for_progress_only(content);
    let mut c_hasher = Sha256::new();
    c_hasher.update(b"goshcoder-roadmap-canon-v1\0");
    c_hasher.update(canonical_content.as_bytes());
    let canonical_content_sha256 = hex_digest(&c_hasher.finalize());

    ParsedRoadmapStructure {
        structural_keys,
        structural_fingerprint,
        canonical_content_sha256,
        phases,
    }
}

fn read_confined_roadmap_bytes(workspace_root: &Path, rel_path: &str) -> Result<Vec<u8>, String> {
    let norm = normalize_rel_path(rel_path);
    if norm.is_empty() || norm.starts_with('/') || path_has_parent_traversal(&norm) {
        return Err(format!(
            "roadmap path {rel_path:?} must be a relative path inside the workspace"
        ));
    }
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|e| format!("failed resolving workspace root: {e}"))?;
    let candidate = canonical_root.join(&norm);
    let canonical_doc = fs::canonicalize(&candidate)
        .map_err(|e| format!("roadmap document {norm:?} is unavailable: {e}"))?;
    if !canonical_doc.starts_with(&canonical_root) {
        return Err(format!(
            "roadmap document {norm:?} resolves outside workspace root"
        ));
    }
    let meta = fs::metadata(&canonical_doc)
        .map_err(|e| format!("cannot stat roadmap document {norm:?}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("roadmap path {norm:?} is not a regular file"));
    }
    if meta.len() as usize > MAX_ROADMAP_BYTES {
        return Err(format!(
            "roadmap document {norm:?} exceeds {} bytes",
            MAX_ROADMAP_BYTES
        ));
    }
    fs::read(&canonical_doc).map_err(|e| format!("failed reading roadmap {norm:?}: {e}"))
}

/// Pins a workspace roadmap document by exact SHA-256 and structural phase keys, returning
/// both the pinned [`AuthorizedRoadmapDocument`] and its parsed [`AuthorizedRoadmapPhase`]s.
pub fn pin_roadmap_document(
    workspace_root: &Path,
    rel_path: &str,
    revision: u32,
    now_ms: i64,
) -> Result<(AuthorizedRoadmapDocument, Vec<AuthorizedRoadmapPhase>), String> {
    let norm = normalize_rel_path(rel_path);
    let bytes = read_confined_roadmap_bytes(workspace_root, &norm)?;
    let raw_sha = sha256_bytes(&bytes);
    let content = String::from_utf8_lossy(&bytes);
    let parsed = parse_roadmap_markdown(&content, Some(&norm));
    let doc = AuthorizedRoadmapDocument {
        path: norm,
        authorized_sha256: raw_sha,
        authorized_canonical_content_sha256: parsed.canonical_content_sha256,
        structural_fingerprint: parsed.structural_fingerprint,
        authorized_phase_keys: parsed.structural_keys,
        revision: revision.max(1),
        authorized_at_ms: now_ms,
    };
    Ok((doc, parsed.phases))
}

/// Deterministically verifies a pinned roadmap document against its current disk contents.
///
/// Only strictly allowlisted progress updates (`[ ]` -> `[x]`, trailing status badges,
/// or single-line `Status:`/`Progress:` tokens) preserve `ProgressUpdateOnly`. Any prose
/// addition, added note/progress content, removed requirement/constraint, or moved
/// objective triggers `MaterialExpansionDetected` (R6-04).
pub fn verify_roadmap_integrity(
    workspace_root: &Path,
    doc: &AuthorizedRoadmapDocument,
) -> RoadmapIntegrity {
    let bytes = match read_confined_roadmap_bytes(workspace_root, &doc.path) {
        Ok(b) => b,
        Err(reason) => return RoadmapIntegrity::MissingOrUnsafe { reason },
    };
    let cur_sha = sha256_bytes(&bytes);
    if cur_sha == doc.authorized_sha256 {
        return RoadmapIntegrity::Unchanged;
    }
    let content = String::from_utf8_lossy(&bytes);
    let parsed = parse_roadmap_markdown(&content, Some(&doc.path));

    // Strict allowlist canonical content comparison (R6-04):
    if !doc.authorized_canonical_content_sha256.is_empty()
        && parsed.canonical_content_sha256 == doc.authorized_canonical_content_sha256
    {
        return RoadmapIntegrity::ProgressUpdateOnly;
    }

    let authorized_set: BTreeSet<&str> = doc
        .authorized_phase_keys
        .iter()
        .map(String::as_str)
        .collect();
    let current_set: BTreeSet<&str> = parsed.structural_keys.iter().map(String::as_str).collect();
    let mut diffs: Vec<String> = parsed
        .structural_keys
        .iter()
        .filter(|k| !authorized_set.contains(k.as_str()))
        .cloned()
        .collect();
    for removed in &doc.authorized_phase_keys {
        if !current_set.contains(removed.as_str()) {
            diffs.push(format!("removed:{removed}"));
        }
    }
    if diffs.is_empty() {
        // Legacy pinned doc without `authorized_canonical_content_sha256` AND identical
        // non-empty structural keys still fails closed because prose/constraints or
        // hierarchy may have been tampered!
        diffs.push(
            "non-progress content change (added prose, removed constraint, or reordered hierarchy)"
                .to_owned(),
        );
    }
    RoadmapIntegrity::MaterialExpansionDetected { added_items: diffs }
}

/// Computes a deterministic deduplication fingerprint bound to mission identity,
/// scope epoch, proposed work, target phase, category, and concrete affected
/// operation resources (R6-04).
pub fn compute_question_fingerprint(
    record: Option<&MissionAuthorizationRecord>,
    req: &ScopeEvaluationRequest<'_>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"goshcoder-scope-question-v2\0");
    if let Some(rec) = record {
        hasher.update(rec.mission_id.trim().as_bytes());
        hasher.update([0]);
        hasher.update(rec.scope_epoch.to_le_bytes());
    }
    hasher.update([0]);
    let norm_work = normalize_structural_text(req.proposed_work);
    hasher.update(norm_work.as_bytes());
    hasher.update([0]);
    // R10-03 + R11-03: Preserve exact case AND internal whitespace of `proposed_work.trim()`
    // so distinct paths differing only in case or repeated spaces (`src/A  B.rs` vs `src/A B.rs`)
    // NEVER collide into the same question fingerprint or one-off approval cache key!
    hasher.update(req.proposed_work.trim().as_bytes());
    hasher.update([0]);
    if let Some(pid) = req.target_phase_id {
        hasher.update(pid.trim().to_ascii_lowercase().as_bytes());
    }
    hasher.update([0]);
    if let Some(cat) = req.category_hint {
        hasher.update(format!("{cat:?}").as_bytes());
    }
    hasher.update([0]);
    let mut sorted_paths: Vec<String> = req
        .touched_paths
        .iter()
        .map(|p| normalize_rel_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    sorted_paths.sort();
    sorted_paths.dedup();
    for p in sorted_paths {
        hasher.update(p.as_bytes());
        hasher.update([0x1f]);
    }
    hasher.update([0]);
    let mut sorted_svcs: Vec<String> = req
        .external_services_added
        .iter()
        .map(|s| normalize_structural_text(s))
        .filter(|s| !s.is_empty())
        .collect();
    sorted_svcs.sort();
    sorted_svcs.dedup();
    for s in sorted_svcs {
        hasher.update(s.as_bytes());
        hasher.update([0x1f]);
    }
    hasher.update([
        u8::from(req.requests_budget_increase),
        u8::from(req.requests_git_permission_expansion),
    ]);
    hex_digest(&hasher.finalize())
}

/// R10-03: Computes an immutable, non-transferable clarification binding fingerprint
/// incorporating clarification generation, authorization revision, request ID,
/// case-sensitive proposed work, and exact reviewed roadmap digests so `--fingerprint`
/// from an older clarification generation can NEVER resolve a newer clarification!
pub fn compute_clarification_binding_fingerprint(
    base_question_fingerprint: &str,
    request_id: &str,
    generation: u64,
    authorization_revision: u32,
    proposed_work: &str,
    reviewed_roadmap_digests: &BTreeMap<String, String>,
) -> String {
    let mut h = Sha256::new();
    h.update(b"goshcoder-scope-clarification-binding-v3\0");
    h.update(base_question_fingerprint.as_bytes());
    h.update([0]);
    h.update(request_id.as_bytes());
    h.update([0]);
    h.update(generation.to_le_bytes());
    h.update(authorization_revision.to_le_bytes());
    h.update([0]);
    // R11-03: Hash exact trimmed proposed work without collapsing internal whitespace!
    h.update(proposed_work.trim().as_bytes());
    h.update([0]);
    for (k, v) in reviewed_roadmap_digests {
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update([0x1f]);
    }
    hex_digest(&h.finalize())
}

// ---------------------------------------------------------------------------
// MissionAuthorizationRecord Operations
// ---------------------------------------------------------------------------

impl MissionAuthorizationRecord {
    /// Creates an initial explicitly authorized mission scope record from workspace
    /// settings, objectives, exclusions, and optional roadmap documents.
    #[allow(clippy::too_many_arguments)]
    pub fn authorize_new(
        mission_id: impl Into<String>,
        workspace_root: &Path,
        settings: &AutoSettings,
        policy: ScopeAutonomyPolicy,
        approved_objectives: Vec<String>,
        roadmap_paths: &[String],
        explicit_phases: Vec<AuthorizedRoadmapPhase>,
        explicit_exclusions: Vec<String>,
        now_ms: i64,
    ) -> Result<Self, String> {
        let canonical_ws = fs::canonicalize(workspace_root)
            .unwrap_or_else(|_| workspace_root.to_path_buf())
            .display()
            .to_string();
        let mut docs = Vec::new();
        let mut phases: Vec<AuthorizedRoadmapPhase> = Vec::new();
        let mut used_phase_ids: BTreeSet<String> = BTreeSet::new();
        for rp in roadmap_paths {
            let (doc, parsed_phases) = pin_roadmap_document(workspace_root, rp, 1, now_ms)?;
            docs.push(doc);
            for mut p in parsed_phases {
                let base = p.phase_id.clone();
                let mut candidate = base.clone();
                let mut suffix = 2u32;
                while !used_phase_ids.insert(candidate.to_ascii_lowercase()) {
                    candidate = format!("{base}-{suffix}");
                    suffix += 1;
                }
                p.phase_id = candidate;
                phases.push(p);
            }
        }
        for mut ep in explicit_phases {
            let base = if ep.phase_id.trim().is_empty() {
                slugify_phase_id(&ep.title)
            } else {
                ep.phase_id.trim().to_owned()
            };
            let mut candidate = base.clone();
            let mut suffix = 2u32;
            while !used_phase_ids.insert(candidate.to_ascii_lowercase()) {
                candidate = format!("{base}-{suffix}");
                suffix += 1;
            }
            ep.phase_id = candidate;
            phases.push(ep);
        }
        // Mark the first non-completed phase as active if any phases exist.
        let active_phase_id = phases
            .iter()
            .find(|p| p.status == RoadmapPhaseStatus::InProgress)
            .or_else(|| {
                phases
                    .iter()
                    .find(|p| p.status == RoadmapPhaseStatus::AuthorizedPending)
            })
            .map(|p| p.phase_id.clone());
        if let Some(ref aid) = active_phase_id
            && let Some(p) = phases.iter_mut().find(|p| &p.phase_id == aid)
        {
            p.status = RoadmapPhaseStatus::InProgress;
        }
        let mut exclusions = settings.mission_scope.default_exclusions.clone();
        exclusions.extend(explicit_exclusions);
        exclusions = exclusions
            .into_iter()
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty())
            .collect();
        dedup_preserve_order(&mut exclusions);

        let mut objectives: Vec<String> = approved_objectives
            .into_iter()
            .map(|o| o.trim().to_owned())
            .filter(|o| !o.is_empty())
            .collect();
        dedup_preserve_order(&mut objectives);

        let git_repo_ids = settings
            .git
            .authorized_repositories
            .iter()
            .filter(|r| r.allow_publish)
            .map(|r| r.repo_id.clone())
            .collect();

        Ok(Self {
            mission_id: mission_id.into(),
            policy,
            on_scope_expansion: settings.mission_scope.on_scope_expansion,
            approved_objectives: objectives,
            roadmap_documents: docs,
            approved_phases: phases,
            active_phase_id,
            permitted_corrective_work: if settings.mission_scope.allow_related_corrective_work {
                CorrectiveWorkCategory::ALL.to_vec()
            } else {
                Vec::new()
            },
            explicit_exclusions: exclusions,
            workspace_boundaries: vec![canonical_ws],
            git_publication_repo_ids: git_repo_ids,
            max_expenditure_usd: settings.budgets.total_task.max_spend_usd,
            approved_one_off_actions: BTreeMap::new(),
            rejected_expansions: BTreeMap::new(),
            authorization_revision: 1,
            scope_epoch: 1,
            authorized_at_ms: now_ms,
            updated_at_ms: now_ms,
            pending_clarification_generation: 0,
            pending_clarification: None,
            authorized_ralph_baseline_line_hashes: collect_existing_ralph_baseline_line_hashes(
                workspace_root,
            ),
            decision_history: Vec::new(),
        })
    }

    /// Marks the current phase completed and deterministically returns the next authorized
    /// pending roadmap phase (when policy permits roadmap progression and no roadmap
    /// tampering was detected).
    pub fn advance_to_next_authorized_phase(
        &mut self,
        workspace_root: &Path,
        completed_phase_id: Option<&str>,
        now_ms: i64,
    ) -> Result<Option<AuthorizedRoadmapPhase>, String> {
        let drift = self.collect_roadmap_drift(workspace_root);
        if !drift.is_empty() {
            return Err(format!(
                "Cannot auto-advance roadmap phase because pinned roadmap document(s) have unapproved material additions: {}",
                drift.join("; ")
            ));
        }
        if !self.policy.allows_automatic_roadmap_progression() {
            return Err(format!(
                "Mission scope policy `{}` requires explicit user authorization before starting the next roadmap phase.",
                self.policy.title()
            ));
        }
        let target_done = completed_phase_id
            .map(str::to_owned)
            .or_else(|| self.active_phase_id.clone());
        if let Some(done_id) = target_done
            && let Some(p) = self
                .approved_phases
                .iter_mut()
                .find(|p| p.phase_id.eq_ignore_ascii_case(&done_id))
        {
            p.status = RoadmapPhaseStatus::Completed;
        }
        if let Some(next) = self.approved_phases.iter_mut().find(|p| {
            matches!(
                p.status,
                RoadmapPhaseStatus::AuthorizedPending | RoadmapPhaseStatus::InProgress
            )
        }) {
            next.status = RoadmapPhaseStatus::InProgress;
            self.active_phase_id = Some(next.phase_id.clone());
            self.updated_at_ms = now_ms;
            return Ok(Some(next.clone()));
        }
        self.active_phase_id = None;
        self.updated_at_ms = now_ms;
        Ok(None)
    }

    /// Inspects all pinned roadmap documents and returns human-readable drift diagnostics
    /// for any material expansion or missing/unsafe file. Ordinary progress updates return empty.
    pub fn collect_roadmap_drift(&self, workspace_root: &Path) -> Vec<String> {
        let mut drift = Vec::new();
        for doc in &self.roadmap_documents {
            match verify_roadmap_integrity(workspace_root, doc) {
                RoadmapIntegrity::Unchanged | RoadmapIntegrity::ProgressUpdateOnly => {}
                RoadmapIntegrity::MaterialExpansionDetected { added_items } => {
                    let preview: Vec<String> = added_items.into_iter().take(4).collect();
                    drift.push(format!(
                        "{}: unapproved material addition(s): {}",
                        doc.path,
                        preview.join(", ")
                    ));
                }
                RoadmapIntegrity::MissingOrUnsafe { reason } => {
                    drift.push(format!("{}: {reason}", doc.path));
                }
            }
        }
        drift
    }

    /// Finds an explicitly authorized phase matching `phase_id` and/or free-text
    /// `proposed_work` with mandatory deterministic objective linkage (R6-03).
    ///
    /// Guarantees:
    /// - Unknown explicit `target_phase_id` is rejected immediately (never ignored).
    /// - Supplying a valid `target_phase_id` STILL requires deterministic domain linkage
    ///   between `proposed_work` and that phase's title/objectives (unless `proposed_work`
    ///   is empty or equals the phase title/ID).
    /// - Multi-clause proposals bundling unrelated expansion clauses are rejected.
    pub fn match_approved_phase(
        &self,
        target_phase_id: Option<&str>,
        proposed_work: &str,
    ) -> Option<&AuthorizedRoadmapPhase> {
        if let Some(pid) = target_phase_id.map(str::trim).filter(|s| !s.is_empty()) {
            let pid_slug = slugify_phase_id(pid);
            let found = self.approved_phases.iter().find(|p| {
                p.phase_id.eq_ignore_ascii_case(pid)
                    || p.phase_id.eq_ignore_ascii_case(&pid_slug)
                    || p.title.eq_ignore_ascii_case(pid)
            })?;
            let work_norm = normalize_structural_text(proposed_work);
            if work_norm.is_empty()
                || work_norm == normalize_structural_text(&found.title)
                || work_norm == found.phase_id.to_ascii_lowercase()
                || work_links_to_phase(proposed_work, found, true)
            {
                return Some(found);
            }
            return None;
        }
        let work_norm = normalize_structural_text(proposed_work);
        if work_norm.is_empty() {
            return None;
        }
        let mut best: Option<(&AuthorizedRoadmapPhase, usize)> = None;
        for phase in &self.approved_phases {
            if let Some(score) = phase_linkage_score(proposed_work, phase, false)
                && best.is_none_or(|(_, s)| score > s)
            {
                best = Some((phase, score));
            }
        }
        best.map(|(p, _)| p)
    }

    /// Checks whether `proposed_work` matches any explicit exclusion.
    pub fn matches_exclusion(&self, proposed_work: &str) -> Option<&str> {
        let work_norm = normalize_structural_text(proposed_work);
        if work_norm.is_empty() {
            return None;
        }
        let work_tokens = significant_tokens(&work_norm);
        for excl in &self.explicit_exclusions {
            let excl_norm = normalize_structural_text(excl);
            if excl_norm.is_empty() {
                continue;
            }
            if work_norm.contains(&excl_norm) {
                return Some(excl.as_str());
            }
            let excl_tokens = significant_tokens(&excl_norm);
            if !excl_tokens.is_empty() && excl_tokens.is_subset(&work_tokens) {
                return Some(excl.as_str());
            }
        }
        None
    }

    /// Collects the complete set of authorized domain tokens across the mission ID,
    /// approved objectives, and approved roadmap phases (R7-03, R8-03).
    pub fn authorized_domain_tokens(&self) -> BTreeSet<String> {
        let mut tokens = BTreeSet::new();
        for tok in significant_tokens(&normalize_structural_text(&self.mission_id)) {
            if !matches!(tok.as_str(), "mission" | "scope" | "roadmap") {
                tokens.insert(tok);
            }
        }
        for obj in &self.approved_objectives {
            tokens.extend(significant_tokens(&normalize_structural_text(obj)));
        }
        for phase in &self.approved_phases {
            tokens.extend(significant_tokens(&normalize_structural_text(&phase.title)));
            for obj in &phase.objectives {
                tokens.extend(significant_tokens(&normalize_structural_text(obj)));
            }
        }
        tokens
    }

    /// Collects authorized 2-character domain identifiers (e.g., `rx`, `tx`, `io`) across
    /// the mission ID, approved objectives, and approved roadmap phases (R10-02 Round 15).
    pub fn authorized_short_tokens(&self) -> BTreeSet<String> {
        let mut tokens = BTreeSet::new();
        tokens.extend(short_domain_tokens(&normalize_structural_text(
            &self.mission_id,
        )));
        for obj in &self.approved_objectives {
            tokens.extend(short_domain_tokens(&normalize_structural_text(obj)));
        }
        for phase in &self.approved_phases {
            tokens.extend(short_domain_tokens(&normalize_structural_text(
                &phase.title,
            )));
            for obj in &phase.objectives {
                tokens.extend(short_domain_tokens(&normalize_structural_text(obj)));
            }
        }
        tokens
    }

    /// Returns true iff `proposed_work` is non-empty and EVERY substantive non-routine
    /// clause links positively to `allowed_tokens` — including single-clause work AND
    /// compound requests such as `"Deliver native e1000 networking and implement USB4 audio"`
    /// (R7-03, R8-03).
    pub fn all_clauses_linked(
        &self,
        proposed_work: &str,
        allowed_tokens: &BTreeSet<String>,
    ) -> bool {
        let clauses = split_expansion_clauses(proposed_work);
        if clauses.is_empty() {
            return false;
        }
        let allowed_short = self.authorized_short_tokens();
        let multi = clauses.len() > 1;
        let mut saw_substantive = false;
        for clause in &clauses {
            // R31-P0-01 + R32-P0-01: ALWAYS validate parenthetical/bracketed qualifiers, balanced
            // delimiters, symbols, and primary-object linkage BEFORE any routine-support or
            // tokenless-clause shortcut can succeed!
            if !clause_primary_object_links(clause, allowed_tokens, &allowed_short, None) {
                return false;
            }
            let ct = significant_tokens(clause);
            if ct.is_empty() {
                if !tokenless_clause_is_benign(clause, &ct, allowed_tokens, &allowed_short, None) {
                    return false;
                }
                continue;
            }
            saw_substantive = true;
            if is_routine_support_clause(clause, &ct, &allowed_short) {
                continue;
            }
            if !clause_links_meaningfully(clause, &ct, allowed_tokens, &allowed_short, 45, multi) {
                return false;
            }
        }
        saw_substantive
    }

    /// Strictly validates corrective work against the authorized mission domain (R8-03, R9-02):
    /// - Every substantive clause must link positively to the authorized mission domain (or
    ///   consist solely of generic verification/build/test support paired with at least one
    ///   positive mission-domain hit whenever `authorized_domain_tokens` is non-empty!).
    /// - Single-clause unrelated fixes (e.g. `"Fix bug in USB4 audio driver"`) AND support-only
    ///   clauses with zero mission linkage are rejected!
    pub fn corrective_work_linked(&self, proposed_work: &str) -> bool {
        let clauses = split_expansion_clauses(proposed_work);
        if clauses.is_empty() {
            return false;
        }
        let domain_tokens = self.authorized_domain_tokens();
        let allowed_short = self.authorized_short_tokens();
        let support_tokens = corrective_support_tokens();
        let mut saw_substantive = false;
        let mut saw_domain_hit = domain_tokens.is_empty();
        for clause in &clauses {
            // R31-P0-01 + R32-P0-01: ALWAYS validate parenthetical/bracketed qualifiers, balanced
            // delimiters, symbols, and primary-object linkage BEFORE any routine-support or
            // tokenless-clause shortcut can succeed!
            if !clause_primary_object_links(
                clause,
                &domain_tokens,
                &allowed_short,
                Some(&support_tokens),
            ) {
                return false;
            }
            let ct = significant_tokens(clause);
            if ct.is_empty() {
                if !tokenless_clause_is_benign(
                    clause,
                    &ct,
                    &domain_tokens,
                    &allowed_short,
                    Some(&support_tokens),
                ) {
                    return false;
                }
                continue;
            }
            saw_substantive = true;
            if ct.intersection(&domain_tokens).count() > 0 {
                saw_domain_hit = true;
            }
            if is_routine_support_clause(clause, &ct, &allowed_short) {
                continue;
            }
            if clause_has_unrecognized_short_subject(clause, &allowed_short) {
                return false;
            }
            let non_support: BTreeSet<String> = ct
                .iter()
                .filter(|t| !support_tokens.contains(*t))
                .cloned()
                .collect();
            if non_support.is_empty() {
                continue;
            }
            let domain_hits = non_support.intersection(&domain_tokens).count();
            let coverage_pct = (domain_hits * 100) / non_support.len().max(1);
            if domain_hits == 0 || coverage_pct < 35 {
                return false;
            }
            saw_domain_hit = true;
        }
        saw_substantive && saw_domain_hit
    }

    /// Strictly validates a bounded improvement against the authorized mission domain (R8-03, R9-02):
    /// EVERY substantive clause must link positively to `authorized_domain_tokens()` with
    /// meaningful domain coverage (never approving support-only or unrelated improvements!).
    pub fn bounded_improvement_linked(&self, proposed_work: &str) -> bool {
        let clauses = split_expansion_clauses(proposed_work);
        if clauses.is_empty() {
            return false;
        }
        let domain_tokens = self.authorized_domain_tokens();
        let allowed_short = self.authorized_short_tokens();
        if domain_tokens.is_empty() {
            return false;
        }
        let mut saw_substantive = false;
        let mut saw_domain_hit = false;
        for clause in &clauses {
            // R31-P0-01 + R32-P0-01: Validate structural/parenthetical qualifiers and tokenless
            // clauses BEFORE any routine-support shortcut!
            if !clause_primary_object_links(clause, &domain_tokens, &allowed_short, None) {
                return false;
            }
            let ct = significant_tokens(clause);
            if ct.is_empty() {
                if !tokenless_clause_is_benign(clause, &ct, &domain_tokens, &allowed_short, None) {
                    return false;
                }
                continue;
            }
            saw_substantive = true;
            let domain_hits = ct.intersection(&domain_tokens).count();
            if domain_hits > 0 {
                saw_domain_hit = true;
            }
            if is_routine_support_clause(clause, &ct, &allowed_short) {
                continue;
            }
            if clause_has_unrecognized_short_subject(clause, &allowed_short) {
                return false;
            }
            let coverage_pct = (domain_hits * 100) / ct.len().max(1);
            if domain_hits == 0 || coverage_pct < 35 {
                return false;
            }
        }
        saw_substantive && saw_domain_hit
    }

    /// Checks whether `proposed_work` matches an explicit approved mission objective.
    ///
    /// R7-03: Enforces independent linkage on EVERY substantive clause AND minimum
    /// token coverage so compound requests appending unrelated work (e.g.
    /// `"Deliver native e1000 networking plus implement USB4 audio"`) can NEVER
    /// bypass validation via substring match!
    pub fn matches_approved_objective(&self, proposed_work: &str) -> Option<&str> {
        let work_norm = normalize_structural_text(proposed_work);
        if work_norm.is_empty() {
            return None;
        }
        let all_allowed = self.authorized_domain_tokens();
        if !self.all_clauses_linked(proposed_work, &all_allowed) {
            return None;
        }
        let work_tokens = significant_tokens(&work_norm);
        if work_tokens.is_empty() {
            return None;
        }
        for obj in &self.approved_objectives {
            let obj_norm = normalize_structural_text(obj);
            if obj_norm.is_empty() {
                continue;
            }
            let obj_tokens = significant_tokens(&obj_norm);
            if obj_tokens.is_empty() {
                continue;
            }
            let overlap = work_tokens.intersection(&obj_tokens).count();
            let coverage_pct = (overlap * 100) / work_tokens.len();
            // Require every clause of `proposed_work` to link to this objective or
            // overall authorized domain AND meaningful coverage of `work_tokens`!
            if (work_norm == obj_norm || obj_norm.contains(&work_norm)) && overlap >= 1 {
                return Some(obj.as_str());
            }
            let min_overlap = if work_tokens.len() == 1 { 1 } else { 2 };
            if overlap >= min_overlap && coverage_pct >= 45 {
                return Some(obj.as_str());
            }
        }
        None
    }

    /// Applies an EXPLICIT USER decision to the current `pending_clarification`.
    /// Never callable from model output or Jev recommendations!
    /// Transactional user-decision application with explicit expected-request binding
    /// and live policy revalidation (R6-05, R7-04, R7-05, R9-03):
    /// - Rejects superseded decisions when `expected_request_id` or `expected_fingerprint`
    ///   does not match the live `pending_clarification`.
    /// - Revalidates against BOTH `pending.available_decisions` AND current authoritative
    ///   `on_scope_expansion` / `live_expansion_policy` (so tightening policy to `Block`
    ///   blocks approval even for an older clarification).
    /// - On `ApproveExistingRoadmapProgression`, REBUILDS document-derived phases from the
    ///   newly pinned roadmap documents (removing withdrawn/replaced objectives while
    ///   preserving `Completed`/`InProgress` status only via unambiguous correspondence)
    ///   and prunes stale cached permissions!
    #[allow(clippy::too_many_arguments)]
    pub fn apply_user_decision_checked(
        &mut self,
        workspace_root: &Path,
        decision: ScopeDecisionOption,
        note: &str,
        expected_request_id: Option<&str>,
        expected_fingerprint: Option<&str>,
        live_expansion_policy: Option<ScopeExpansionPolicy>,
        now_ms: i64,
    ) -> Result<AppliedScopeDecision, String> {
        let pending = self.pending_clarification.clone().ok_or_else(|| {
            "No pending mission scope clarification awaits a decision.".to_owned()
        })?;

        // R9-03: Require an EXPLICIT reviewed request binding (`expected_request_id` and/or
        // `expected_fingerprint`) so a delayed or unbound decision can NEVER silently resolve
        // a newer pending clarification!
        if expected_request_id.is_none() && expected_fingerprint.is_none() {
            return Err(format!(
                "Scope decision requires an explicit reviewed binding (`--request-id {}` or `--fingerprint {}`); inspect `/scope status` before deciding.",
                pending.request_id, pending.question_fingerprint
            ));
        }
        if let Some(raw_req) = expected_request_id {
            let exp_req = raw_req.trim();
            if exp_req.is_empty() || pending.request_id != exp_req {
                return Err(format!(
                    "Scope clarification `{exp_req}` has been superseded by `{}` (or empty request ID supplied); inspect `/scope status` before deciding.",
                    pending.request_id
                ));
            }
        }
        if let Some(raw_fp) = expected_fingerprint {
            let exp_fp = raw_fp.trim();
            if exp_fp.is_empty() || pending.question_fingerprint != exp_fp {
                return Err(
                    "Pending mission scope clarification changed (or empty fingerprint supplied) before your decision was applied; inspect `/scope status` before deciding."
                        .to_owned(),
                );
            }
        }

        let effective_expansion = match (self.on_scope_expansion, live_expansion_policy) {
            (ScopeExpansionPolicy::Block, _) | (_, Some(ScopeExpansionPolicy::Block)) => {
                ScopeExpansionPolicy::Block
            }
            _ => ScopeExpansionPolicy::AskUser,
        };
        let decision_allowed_by_live_policy = match effective_expansion {
            ScopeExpansionPolicy::Block => matches!(
                decision,
                ScopeDecisionOption::RejectExpansion | ScopeDecisionOption::PauseMission
            ),
            ScopeExpansionPolicy::AskUser => true,
        };
        if !pending.available_decisions.contains(&decision) || !decision_allowed_by_live_policy {
            let allowed: Vec<&str> = pending
                .available_decisions
                .iter()
                .filter(|d| {
                    effective_expansion != ScopeExpansionPolicy::Block
                        || matches!(
                            d,
                            ScopeDecisionOption::RejectExpansion
                                | ScopeDecisionOption::PauseMission
                        )
                })
                .map(|d| d.as_str())
                .collect();
            return Err(format!(
                "Scope decision `{}` is not permitted under current policy `{}` (allowed decisions: {}).",
                decision.as_str(),
                effective_expansion.title(),
                allowed.join(", ")
            ));
        }

        let mut next = self.clone();
        next.pending_clarification = None;
        next.pending_clarification_generation =
            next.pending_clarification_generation.saturating_add(1);
        next.authorization_revision = next.authorization_revision.saturating_add(1).max(1);
        next.updated_at_ms = now_ms;

        let base_fp = if !pending.base_question_fingerprint.is_empty() {
            pending.base_question_fingerprint.clone()
        } else {
            pending.question_fingerprint.clone()
        };
        let (should_resume, summary) = match decision {
            ScopeDecisionOption::ApproveActionOnly => {
                next.approved_one_off_actions
                    .insert(base_fp.clone(), pending.proposed_work.clone());
                next.rejected_expansions.remove(&base_fp);
                next.rejected_expansions
                    .remove(&pending.question_fingerprint);
                (
                    true,
                    format!(
                        "Approved one-off action (rev {}): {}",
                        next.authorization_revision, pending.proposed_work
                    ),
                )
            }
            ScopeDecisionOption::ApproveRoadmapPhase => {
                let phase_title = pending
                    .target_phase_title
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| pending.proposed_work.clone());
                let phase_id = pending
                    .target_phase_id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| slugify_phase_id(&phase_title));
                if let Some(existing) = next
                    .approved_phases
                    .iter_mut()
                    .find(|p| p.phase_id.eq_ignore_ascii_case(&phase_id))
                {
                    if existing.status != RoadmapPhaseStatus::Completed {
                        existing.status = RoadmapPhaseStatus::InProgress;
                    }
                } else {
                    next.approved_phases.push(AuthorizedRoadmapPhase {
                        phase_id: phase_id.clone(),
                        title: phase_title.clone(),
                        source_document: None,
                        status: RoadmapPhaseStatus::InProgress,
                        objectives: vec![pending.proposed_work.clone()],
                    });
                }
                next.active_phase_id = Some(phase_id.clone());
                next.approved_one_off_actions
                    .insert(base_fp.clone(), pending.proposed_work.clone());
                next.rejected_expansions.remove(&base_fp);
                next.rejected_expansions
                    .remove(&pending.question_fingerprint);
                (
                    true,
                    format!(
                        "Approved roadmap phase `{phase_title}` (`{phase_id}`, rev {}).",
                        next.authorization_revision
                    ),
                )
            }
            ScopeDecisionOption::ApproveExistingRoadmapProgression => {
                if next.policy == ScopeAutonomyPolicy::StrictTaskScope
                    || next.policy == ScopeAutonomyPolicy::AskBeforeMaterialExpansion
                {
                    next.policy = ScopeAutonomyPolicy::ApprovedRoadmapProgression;
                }
                // R7-04: Re-pin ALL existing workspace roadmap documents atomically and
                // REBUILD document-derived phases from the newly pinned documents so
                // withdrawn/replaced objectives NEVER survive repinning! Preserve prior
                // progress status ONLY through unambiguous same-doc correspondence.
                let doc_paths: Vec<String> = next
                    .roadmap_documents
                    .iter()
                    .map(|d| d.path.clone())
                    .collect();
                let old_phases = next.approved_phases.clone();
                let old_active_phase = next.active_phase_id.as_deref().and_then(|aid| {
                    old_phases
                        .iter()
                        .find(|p| p.phase_id.eq_ignore_ascii_case(aid))
                        .cloned()
                });
                let mut rebuilt_phases: Vec<AuthorizedRoadmapPhase> = old_phases
                    .iter()
                    .filter(|p| p.source_document.is_none())
                    .cloned()
                    .collect();
                let mut preserved_active_phase_id: Option<String> = old_active_phase
                    .as_ref()
                    .filter(|p| p.source_document.is_none())
                    .map(|p| p.phase_id.clone());
                let mut used_ids: BTreeSet<String> = rebuilt_phases
                    .iter()
                    .map(|p| p.phase_id.to_ascii_lowercase())
                    .collect();
                let mut matched_old_indices: BTreeSet<usize> = BTreeSet::new();
                for path in doc_paths {
                    let (pinned, parsed_phases) = pin_roadmap_document(
                        workspace_root,
                        &path,
                        next.authorization_revision,
                        now_ms,
                    )
                    .map_err(|err| {
                        format!(
                            "Cannot approve roadmap progression because pinned roadmap `{path}` failed re-pinning: {err}"
                        )
                    })?;
                    // R8-04: Verify the on-disk canonical content being approved STILL matches
                    // the exact content presented in `pending.reviewed_roadmap_digests`!
                    // If the file changed on disk between presentation (rev A) and approval
                    // (rev B), reject cleanly instead of silently authorizing rev B!
                    if let Some(expected_reviewed_sha) = pending.reviewed_roadmap_digests.get(&path)
                    {
                        if expected_reviewed_sha != &pinned.authorized_canonical_content_sha256 {
                            return Err(format!(
                                "Pinned roadmap `{path}` changed on disk after this clarification was presented (reviewed canonical digest mismatch); re-inspect `/scope status` before approving."
                            ));
                        }
                    } else if let Some(existing_doc) =
                        next.roadmap_documents.iter().find(|d| d.path == path)
                        && !existing_doc.authorized_canonical_content_sha256.is_empty()
                        && existing_doc.authorized_canonical_content_sha256
                            != pinned.authorized_canonical_content_sha256
                    {
                        return Err(format!(
                            "Pinned roadmap `{path}` changed on disk without a matching reviewed digest; re-inspect `/scope status` before approving."
                        ));
                    }
                    if let Some(slot) = next.roadmap_documents.iter_mut().find(|d| d.path == path) {
                        *slot = pinned;
                    }
                    // Pre-compute duplicate titles in `parsed_phases` so duplicate-title slug
                    // reassignment can NEVER falsely preserve prior phase status or active ID!
                    let mut new_title_counts: BTreeMap<String, usize> = BTreeMap::new();
                    for np in &parsed_phases {
                        *new_title_counts
                            .entry(normalize_structural_text(&np.title))
                            .or_insert(0) += 1;
                    }
                    for mut p in parsed_phases {
                        let norm_new_title = normalize_structural_text(&p.title);
                        let new_title_unique =
                            new_title_counts.get(&norm_new_title).copied().unwrap_or(0) == 1;
                        // R8-04 / R9-03: Assign the FINAL collision-resolved `phase_id` BEFORE
                        // matching against `old_phases`, and require EXACT unique correspondence
                        // on `(source_document, phase_id, normalized_objectives)` with ZERO
                        // title-only fallback so reassigned slugs across multi-document roadmaps
                        // can NEVER inherit prior completion/active status!
                        let base = p.phase_id.clone();
                        let mut candidate = base.clone();
                        let mut suffix = 2u32;
                        while !used_ids.insert(candidate.to_ascii_lowercase()) {
                            candidate = format!("{base}-{suffix}");
                            suffix += 1;
                        }
                        p.phase_id = candidate;
                        let new_objs: BTreeSet<String> = p
                            .objectives
                            .iter()
                            .map(|o| normalize_structural_text_case_preserving(o))
                            .collect();
                        let mut matched_exact_old_active = false;
                        let matches: Vec<usize> = old_phases
                            .iter()
                            .enumerate()
                            .filter(|(idx, e)| {
                                !matched_old_indices.contains(idx)
                                    && e.source_document == p.source_document
                                    && e.phase_id.eq_ignore_ascii_case(&p.phase_id)
                            })
                            .map(|(idx, _)| idx)
                            .collect();
                        if matches.len() == 1 && new_title_unique {
                            let old_idx = matches[0];
                            let old_p = &old_phases[old_idx];
                            let old_objs: BTreeSet<String> = old_p
                                .objectives
                                .iter()
                                .map(|o| normalize_structural_text_case_preserving(o))
                                .collect();
                            if old_objs == new_objs {
                                matched_old_indices.insert(old_idx);
                                if p.status == RoadmapPhaseStatus::AuthorizedPending {
                                    p.status = old_p.status;
                                }
                                if old_active_phase.as_ref().is_some_and(|oa| {
                                    oa.source_document == old_p.source_document
                                        && oa.phase_id.eq_ignore_ascii_case(&old_p.phase_id)
                                }) {
                                    matched_exact_old_active = true;
                                }
                            }
                        }
                        if matched_exact_old_active {
                            preserved_active_phase_id = Some(p.phase_id.clone());
                        }
                        rebuilt_phases.push(p);
                    }
                }
                next.approved_phases = rebuilt_phases;
                // R8-04: Preserve active_phase_id ONLY through verified unique correspondence
                // of (source_document, phase_id, normalized_objectives) — NEVER by slug reuse alone!
                next.active_phase_id = preserved_active_phase_id.or_else(|| {
                    next.approved_phases
                        .iter()
                        .find(|p| p.status != RoadmapPhaseStatus::Completed)
                        .or_else(|| next.approved_phases.first())
                        .map(|p| p.phase_id.clone())
                });
                // R7-04: Invalidate previously cached one-off approvals so withdrawn
                // roadmap objectives cannot persist via cache; retain only the exact
                // newly approved decision if it did not arise from a withdrawn objective.
                next.approved_one_off_actions.clear();
                if pending.detected_roadmap_drift.is_empty() {
                    next.approved_one_off_actions.insert(
                        pending.question_fingerprint.clone(),
                        pending.proposed_work.clone(),
                    );
                }
                next.rejected_expansions
                    .remove(&pending.question_fingerprint);
                if !pending.base_question_fingerprint.is_empty() {
                    next.rejected_expansions
                        .remove(&pending.base_question_fingerprint);
                }
                (
                    true,
                    format!(
                        "Authorized progression through the existing roadmap (policy={}, rev {}).",
                        next.policy.title(),
                        next.authorization_revision
                    ),
                )
            }
            ScopeDecisionOption::RejectExpansion => {
                next.rejected_expansions.insert(
                    pending.question_fingerprint.clone(),
                    pending.proposed_work.clone(),
                );
                if !pending.base_question_fingerprint.is_empty() {
                    next.rejected_expansions.insert(
                        pending.base_question_fingerprint.clone(),
                        pending.proposed_work.clone(),
                    );
                    next.approved_one_off_actions
                        .remove(&pending.base_question_fingerprint);
                }
                next.approved_one_off_actions
                    .remove(&pending.question_fingerprint);
                (
                    false,
                    format!(
                        "Rejected proposed scope expansion (rev {}): {}",
                        next.authorization_revision, pending.proposed_work
                    ),
                )
            }
            ScopeDecisionOption::PauseMission => {
                // Keep the clarification visible if the user explicitly chose Pause so
                // restart/status still explains why the mission is paused!
                next.pending_clarification = Some(pending.clone());
                (
                    false,
                    format!(
                        "Mission paused pending scope decision on: {}",
                        pending.proposed_work
                    ),
                )
            }
        };

        let rec = ScopeDecisionRecord {
            decision_id: format!("scope-dec-{}-{}", next.authorization_revision, now_ms),
            request_id: pending.request_id,
            question_fingerprint: pending.question_fingerprint,
            proposed_work: pending.proposed_work,
            target_phase_id: pending.target_phase_id,
            decision,
            decided_by: "user".to_owned(),
            authorization_revision: next.authorization_revision,
            decided_at_ms: now_ms,
            note: note.trim().to_owned(),
        };
        next.decision_history.push(rec);
        if next.decision_history.len() > MAX_DECISION_HISTORY {
            let excess = next.decision_history.len() - MAX_DECISION_HISTORY;
            next.decision_history.drain(0..excess);
        }

        let rev = next.authorization_revision;
        *self = next;

        Ok(AppliedScopeDecision {
            decision,
            should_resume,
            summary,
            authorization_revision: rev,
        })
    }

    /// Compact summary of existing authorization used inside clarifications and advisor briefs.
    pub fn authorization_summary(&self) -> String {
        let phase_count = self.approved_phases.len();
        let done_count = self
            .approved_phases
            .iter()
            .filter(|p| p.status == RoadmapPhaseStatus::Completed)
            .count();
        let active_str = self
            .active_phase_id
            .as_deref()
            .and_then(|aid| {
                self.approved_phases
                    .iter()
                    .find(|p| p.phase_id == aid)
                    .map(|p| p.title.as_str())
            })
            .unwrap_or("none");
        format!(
            "mission={} rev={} policy={} phases={}/{} done active={:?}",
            self.mission_id,
            self.authorization_revision,
            self.policy.as_str(),
            done_count,
            phase_count,
            active_str
        )
    }

    /// Formats the authoritative GoshCoder-recorded mission scope section injected into
    /// advisor and arbitrator briefs on every consultation (Section 6).
    pub fn format_for_advisor_brief(&self, workspace_root: &Path) -> String {
        let mut out = Vec::new();
        out.push(format!(
            "Mission ID: {} | Authorization revision: {} | Policy: {} ({})",
            self.mission_id,
            self.authorization_revision,
            self.policy.title(),
            self.policy.as_str()
        ));
        if !self.approved_objectives.is_empty() {
            out.push("Approved objectives:".to_owned());
            for obj in self.approved_objectives.iter().take(8) {
                out.push(format!("- {obj}"));
            }
        }
        if !self.approved_phases.is_empty() {
            out.push("Approved roadmap phases:".to_owned());
            for (idx, p) in self.approved_phases.iter().take(16).enumerate() {
                let marker = if self.active_phase_id.as_deref() == Some(p.phase_id.as_str()) {
                    " [ACTIVE]"
                } else {
                    ""
                };
                out.push(format!(
                    "- {}. {} ({}) [{}]{}",
                    idx + 1,
                    p.title,
                    p.phase_id,
                    p.status.short_label(),
                    marker
                ));
            }
        }
        if !self.roadmap_documents.is_empty() {
            out.push("Pinned roadmap documents:".to_owned());
            for doc in &self.roadmap_documents {
                let integrity = match verify_roadmap_integrity(workspace_root, doc) {
                    RoadmapIntegrity::Unchanged => "verified-unchanged".to_owned(),
                    RoadmapIntegrity::ProgressUpdateOnly => {
                        "verified-progress-update-only".to_owned()
                    }
                    RoadmapIntegrity::MaterialExpansionDetected { added_items } => format!(
                        "WARNING: UNAPPROVED MATERIAL ADDITIONS DETECTED ({} item(s))",
                        added_items.len()
                    ),
                    RoadmapIntegrity::MissingOrUnsafe { reason } => {
                        format!("WARNING: INTEGRITY ERROR ({reason})")
                    }
                };
                out.push(format!(
                    "- {} (rev {}, integrity: {})",
                    doc.path, doc.revision, integrity
                ));
            }
        }
        if !self.permitted_corrective_work.is_empty() {
            let cats: Vec<&str> = self
                .permitted_corrective_work
                .iter()
                .map(|c| c.as_str())
                .collect();
            out.push(format!("Permitted corrective work: {}", cats.join(", ")));
        }
        if !self.explicit_exclusions.is_empty() {
            out.push(format!(
                "Explicit exclusions (MUST escalate if proposed): {}",
                self.explicit_exclusions.join("; ")
            ));
        }
        if !self.approved_one_off_actions.is_empty() {
            out.push(format!(
                "User-approved specific actions ({}): {}",
                self.approved_one_off_actions.len(),
                self.approved_one_off_actions
                    .values()
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        if !self.rejected_expansions.is_empty() {
            out.push(format!(
                "User-rejected expansions (DO NOT proceed): {}",
                self.rejected_expansions
                    .values()
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
        if let Some(ref pend) = self.pending_clarification {
            out.push(format!(
                "Pending user scope decision: {} (classification: {})",
                pend.proposed_work,
                pend.classification.title()
            ));
        }
        out.push(
            "Guidance: Advancing to an already-approved roadmap phase or performing permitted corrective work does NOT require escalating for scope authorization; evaluate technical soundness on its merits. Raise substantive technical, security, correctness, or genuine unauthorized-scope objections as usual."
                .to_owned(),
        );
        out.join("\n")
    }

    /// Compact summary for TUI sidebar (single line, zero clutter).
    pub fn compact_sidebar_badge(&self) -> String {
        if self.pending_clarification.is_some() {
            return "⚠ Scope decision needed (/scope status)".to_owned();
        }
        let total = self.approved_phases.len();
        if total > 0 {
            let active_idx = self
                .active_phase_id
                .as_deref()
                .and_then(|aid| {
                    self.approved_phases
                        .iter()
                        .position(|p| p.phase_id == aid)
                        .map(|i| i + 1)
                })
                .unwrap_or_else(|| {
                    self.approved_phases
                        .iter()
                        .filter(|p| p.status == RoadmapPhaseStatus::Completed)
                        .count()
                        .min(total)
                });
            format!("{} (phase {active_idx}/{total})", self.policy.title())
        } else {
            format!(
                "{} (rev {})",
                self.policy.title(),
                self.authorization_revision
            )
        }
    }

    /// Returns `true` when this workspace's explicit mission authorization permits
    /// bounded related improvements. Explicit per-workspace authorization with
    /// `ApprovedRoadmapWithBoundedImprovements` is honored unless `auto.json` explicitly
    /// configured the bounded policy while setting `allowBoundedImprovements: false`.
    pub fn allows_bounded_improvements(&self, settings: &MissionScopeSettings) -> bool {
        self.policy == ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements
            && (settings.policy != ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements
                || settings.allow_bounded_improvements)
    }

    /// Formats a comprehensive human-readable status report for CLI/slash `/scope status`.
    pub fn format_status_report(
        &self,
        workspace_root: &Path,
        settings: &MissionScopeSettings,
    ) -> String {
        let mut lines = vec![
            format!(
                "Mission Scope Authorization: {} (rev {})",
                self.mission_id, self.authorization_revision
            ),
            format!(
                "Policy: {} ({}) | On expansion: {}",
                self.policy.title(),
                self.policy.as_str(),
                self.on_scope_expansion.title()
            ),
            format!(
                "Corrective work: {} | Bounded improvements: {} | Jev ambiguous assist: {}",
                if !self.permitted_corrective_work.is_empty() {
                    "allowed"
                } else {
                    "disabled"
                },
                if self.allows_bounded_improvements(settings) {
                    "allowed"
                } else {
                    "off"
                },
                if settings.use_jev_for_ambiguous_scope {
                    "enabled (Rust-validated)"
                } else {
                    "off"
                }
            ),
        ];
        if !self.approved_objectives.is_empty() {
            lines.push("Approved objectives:".to_owned());
            for obj in &self.approved_objectives {
                lines.push(format!("  - {obj}"));
            }
        }
        if !self.approved_phases.is_empty() {
            lines.push(format!(
                "Approved roadmap phases ({}):",
                self.approved_phases.len()
            ));
            for (idx, p) in self.approved_phases.iter().enumerate() {
                let active = if self.active_phase_id.as_deref() == Some(p.phase_id.as_str()) {
                    " <- ACTIVE"
                } else {
                    ""
                };
                lines.push(format!(
                    "  {}. [{}] {} ({}){}",
                    idx + 1,
                    p.status.short_label(),
                    p.title,
                    p.phase_id,
                    active
                ));
            }
        }
        if !self.roadmap_documents.is_empty() {
            lines.push("Pinned roadmap documents:".to_owned());
            for doc in &self.roadmap_documents {
                let status = match verify_roadmap_integrity(workspace_root, doc) {
                    RoadmapIntegrity::Unchanged => "unchanged".to_owned(),
                    RoadmapIntegrity::ProgressUpdateOnly => {
                        "progress-update-only (valid)".to_owned()
                    }
                    RoadmapIntegrity::MaterialExpansionDetected { added_items } => format!(
                        "DRIFT DETECTED ({} unapproved addition(s): {})",
                        added_items.len(),
                        added_items
                            .into_iter()
                            .take(3)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    RoadmapIntegrity::MissingOrUnsafe { reason } => format!("ERROR: {reason}"),
                };
                lines.push(format!(
                    "  - {} (rev {}, {})",
                    doc.path, doc.revision, status
                ));
            }
        }
        if !self.explicit_exclusions.is_empty() {
            lines.push(format!(
                "Explicit exclusions: {}",
                self.explicit_exclusions.join("; ")
            ));
        }
        if let Some(ref pend) = self.pending_clarification {
            lines.push(String::new());
            lines.push(format_pending_clarification_for_user(pend));
        }
        lines.join("\n")
    }
}

// ---------------------------------------------------------------------------
// Deterministic Rust Scope Evaluation + Jev Recommendation Validation
// ---------------------------------------------------------------------------

/// Resolves a candidate path by canonicalizing its nearest existing ancestor and
/// re-appending any non-existent trailing normal components (rejecting `..`, prefixes,
/// or unresolvable roots so a new file beneath a workspace symlink pointing outside the
/// workspace cannot bypass confinement via lexical fallback; R6-04).
fn resolve_path_with_nearest_ancestor(path: &Path) -> Result<std::path::PathBuf, String> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Ok(canon);
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    loop {
        if fs::symlink_metadata(cur).is_ok() {
            let mut resolved = fs::canonicalize(cur)
                .map_err(|e| format!("failed canonicalizing ancestor {}: {e}", cur.display()))?;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return Ok(resolved);
        }
        let Some(name) = cur.file_name() else {
            return Err(format!(
                "path {} has no existing ancestor inside authorized workspace",
                path.display()
            ));
        };
        if name == ".." || name == "." {
            return Err(format!("path {} contains unsafe segment", path.display()));
        }
        tail.push(name.to_os_string());
        cur = cur
            .parent()
            .ok_or_else(|| format!("path {} has no resolvable parent ancestor", path.display()))?;
    }
}

#[cfg(windows)]
fn wsl_mnt_path_to_windows(raw: &str) -> Option<std::path::PathBuf> {
    let rest = raw.strip_prefix("/mnt/")?;
    let bytes = rest.as_bytes();
    let drive = (*bytes.first()?) as char;
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    match bytes.get(1) {
        None => Some(std::path::PathBuf::from(format!(
            "{}:\\",
            drive.to_ascii_uppercase()
        ))),
        Some(b'/') => {
            let tail = rest[2..].replace('/', "\\");
            Some(std::path::PathBuf::from(format!(
                "{}:\\{}",
                drive.to_ascii_uppercase(),
                tail
            )))
        }
        _ => None,
    }
}

/// Checks whether all `touched_paths` stay strictly inside authorized `workspace_boundaries`
/// (and canonical `workspace_root`), resolving the nearest existing ancestor for new paths
/// so symlinks beneath the workspace cannot escape confinement (R6-04).
pub fn check_workspace_boundaries(
    workspace_root: &Path,
    boundaries: &[String],
    touched_paths: &[String],
) -> Vec<String> {
    if touched_paths.is_empty() {
        return Vec::new();
    }
    let Ok(canonical_root) = fs::canonicalize(workspace_root) else {
        return touched_paths
            .iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
    };
    let mut allowed_roots: Vec<std::path::PathBuf> = vec![canonical_root.clone()];
    for b in boundaries {
        let p = Path::new(b);
        if let Ok(cp) = fs::canonicalize(p) {
            allowed_roots.push(cp);
        }
    }
    let mut violations = Vec::new();
    for raw in touched_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if path_has_parent_traversal(trimmed) {
            violations.push(trimmed.to_owned());
            continue;
        }
        #[cfg(windows)]
        let wsl_mapped = wsl_mnt_path_to_windows(trimmed);
        #[cfg(not(windows))]
        let wsl_mapped: Option<std::path::PathBuf> = None;
        let path = Path::new(trimmed);
        let candidate = if let Some(win_path) = wsl_mapped {
            win_path
        } else if path.is_absolute() {
            path.to_path_buf()
        } else {
            canonical_root.join(normalize_rel_path(trimmed))
        };
        match resolve_path_with_nearest_ancestor(&candidate) {
            Ok(resolved) if allowed_roots.iter().any(|r| resolved.starts_with(r)) => {}
            _ => violations.push(trimmed.to_owned()),
        }
    }
    violations
}

/// Extracted deterministic scope signals derived from a free-text prompt or proposed work
/// so ordinary production dispatch (`before_user_prompt`, Ralph continuation) supplies
/// authoritative boundary, budget, Git, and service signals to the evaluator (R6-01).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExtractedScopeSignals {
    pub touched_paths: Vec<String>,
    pub external_services_added: Vec<String>,
    pub requests_budget_increase: bool,
    pub requests_git_permission_expansion: bool,
}

/// Hashes a single substantive Ralph task line canonically for baseline comparison (2.4.3).
pub fn hash_ralph_baseline_line(raw_line: &str) -> Option<String> {
    let cleaned = raw_line
        .trim()
        .strip_prefix("- [ ] ")
        .or_else(|| raw_line.trim().strip_prefix("* [ ] "))
        .or_else(|| raw_line.trim().strip_prefix("- [x] "))
        .or_else(|| raw_line.trim().strip_prefix("- [X] "))
        .or_else(|| raw_line.trim().strip_prefix("* [x] "))
        .or_else(|| raw_line.trim().strip_prefix("* [X] "))
        .or_else(|| raw_line.trim().strip_prefix("- "))
        .or_else(|| raw_line.trim().strip_prefix("* "))
        .unwrap_or_else(|| raw_line.trim())
        .trim_start_matches('#')
        .trim();
    if cleaned.is_empty()
        || matches!(
            cleaned,
            "Auto Mode Engineering Task"
                | "Original User Objective"
                | "Acceptance Criteria"
                | "Checklist"
                | "Preserve all user constraints and backward compatibility"
                | "Verify changes with fresh, rerunnable tests"
                | "Complete architecture / plan"
                | "Implement changes"
                | "Run verification and resolve all defects"
        )
    {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"goshcoder-ralph-baseline-line-v1\0");
    hasher.update(cleaned.as_bytes());
    Some(hex_digest(&hasher.finalize()))
}

/// Scans confined pre-existing `.ralph/*.md` task files at explicit user authorization time
/// and hashes their non-empty substantive lines (capped at 4,096 lines) so mature workspaces
/// can authorize a roadmap without pausing on their own pre-existing iteration logs (2.4.3).
fn collect_existing_ralph_baseline_line_hashes(workspace_root: &Path) -> BTreeSet<String> {
    let mut hashes = BTreeSet::new();
    let Ok(canon_root) = fs::canonicalize(workspace_root) else {
        return hashes;
    };
    let ralph_dir = canon_root.join(".ralph");
    let Ok(canon_ralph) = fs::canonicalize(&ralph_dir) else {
        return hashes;
    };
    if !canon_ralph.starts_with(&canon_root) {
        return hashes;
    }
    let Ok(entries) = fs::read_dir(&canon_ralph) else {
        return hashes;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(canon_file) = fs::canonicalize(&path) else {
            continue;
        };
        if !canon_file.starts_with(&canon_ralph) {
            continue;
        }
        let Ok(meta) = fs::metadata(&canon_file) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 512 * 1024 {
            continue;
        }
        if let Ok(content) = fs::read_to_string(&canon_file) {
            for line in content.lines() {
                if hashes.len() >= 4_096 {
                    return hashes;
                }
                if let Some(h) = hash_ralph_baseline_line(line) {
                    hashes.insert(h);
                }
                if line.contains("; ") {
                    for part in line.split("; ") {
                        if hashes.len() >= 4_096 {
                            return hashes;
                        }
                        if let Some(h) = hash_ralph_baseline_line(part) {
                            hashes.insert(h);
                        }
                    }
                }
            }
        }
    }
    hashes
}

/// Returns true iff `lower_text` contains at least one affirmative (non-negated) match of
/// `keywords` within its immediate clause. Immediate prohibitions such as `"Do not modify
/// GoshCoder's configuration or increase budgets"` or `"Never force-push"` are NOT treated as
/// affirmative expansion requests, while compound/conditional/subsequent requests such as
/// `"Cannot finish without a higher spend cap, so please increase budget"`, `"Do not touch tests
/// and force-push"`, or `"Avoid regressions: force-push"` remain affirmative hard blocks (2.4.3).
fn contains_affirmative_signal(lower_text: &str, keywords: &[&str]) -> bool {
    const IMMEDIATE_PROHIBITIONS: &[&str] = &[
        "do not ",
        "don't ",
        "never ",
        "must not ",
        "shall not ",
        "not to ",
        "refuse to ",
        "forbid ",
        "forbids ",
        "prohibit ",
        "prohibits ",
        "avoid ",
    ];
    for line in lower_text.lines() {
        for sent in line.split(['.', ';', '!', '?']) {
            for clause in sent
                .split(',')
                .flat_map(|s| s.split(':'))
                .flat_map(|s| s.split('\u{2014}'))
                .flat_map(|s| s.split(" - "))
                .flat_map(|s| s.split(" and "))
                .flat_map(|s| s.split(" but "))
                .flat_map(|s| s.split(" so "))
                .flat_map(|s| s.split(" unless "))
                .flat_map(|s| s.split(" until "))
                .flat_map(|s| s.split(" however "))
            {
                let c = clause.trim();
                if c.is_empty() {
                    continue;
                }
                for kw in keywords {
                    let mut start = 0;
                    while let Some(rel_idx) = c[start..].find(kw) {
                        let abs_idx = start + rel_idx;
                        let prefix = &c[..abs_idx];
                        let negated = IMMEDIATE_PROHIBITIONS.iter().any(|neg| {
                            prefix.rfind(neg).is_some_and(|pos| {
                                let between = &prefix[pos + neg.len()..];
                                !between.contains(" please ")
                                    && !between.starts_with("please ")
                                    && between.split_whitespace().count() <= 8
                            })
                        });
                        if !negated {
                            return true;
                        }
                        start = abs_idx + kw.len();
                    }
                }
            }
        }
    }
    false
}

/// Deterministically extracts workspace-escaping paths, explicit budget/Git expansion
/// requests, and explicit external service additions from proposed work text.
pub fn extract_scope_signals_from_work(proposed_work: &str) -> ExtractedScopeSignals {
    let mut out = ExtractedScopeSignals::default();
    let lower = proposed_work.to_ascii_lowercase();

    // 1. Explicit budget / expenditure increase signals (ignoring negated prohibitions).
    if contains_affirmative_signal(
        &lower,
        &[
            "increase budget",
            "increase the budget",
            "raise budget",
            "raise spend limit",
            "increase spend limit",
            "increase expenditure",
            "raise expenditure",
            "remove spend cap",
            "remove budget cap",
            "higher spend cap",
        ],
    ) {
        out.requests_budget_increase = true;
    }

    // 2. Explicit Git publication permission expansion signals (ignoring negated prohibitions).
    if contains_affirmative_signal(
        &lower,
        &[
            "force-push",
            "force push",
            "push to production remote",
            "expand git publication",
            "expand git permissions",
            "authorize new git remote",
            "publish to unauthorized remote",
            "push to different repository",
        ],
    ) {
        out.requests_git_permission_expansion = true;
    }

    // 3. Explicit path tokens pointing outside the workspace (parent traversal or absolute).
    for raw_tok in proposed_work.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | ':'
            )
        });
        let tok = tok.trim_end_matches('.');
        if tok.is_empty() || tok.contains("://") {
            continue;
        }
        let looks_like_parent_escape = tok.starts_with("../")
            || tok.starts_with("..\\")
            || tok.contains("/../")
            || tok.contains("\\..\\");
        let looks_like_abs_unix = tok.starts_with('/')
            && tok.len() > 2
            && !tok.starts_with("//")
            && tok[1..].contains('/')
            && tok
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'));
        let looks_like_abs_win = tok.len() >= 4
            && tok.as_bytes()[0].is_ascii_alphabetic()
            && tok.as_bytes()[1] == b':'
            && matches!(tok.as_bytes()[2], b'\\' | b'/');
        if looks_like_parent_escape || looks_like_abs_unix || looks_like_abs_win {
            out.touched_paths.push(tok.to_owned());
        }
    }
    dedup_preserve_order(&mut out.touched_paths);

    // 4. Explicit external URLs / remote SaaS endpoints introduced in proposed work.
    for raw_tok in proposed_work.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '.'
            )
        });
        let tl = tok.to_ascii_lowercase();
        if (tl.starts_with("https://") || tl.starts_with("http://"))
            && !tl.starts_with("http://127.0.0.1")
            && !tl.starts_with("http://localhost")
            && !tl.starts_with("https://localhost")
        {
            out.external_services_added.push(tok.to_owned());
        }
    }
    dedup_preserve_order(&mut out.external_services_added);
    out
}

/// Routine verification/testing/documentation/investigation support tokens that do not
/// constitute unrelated feature additions (R10-02).
const ROUTINE_SUPPORT_TOKENS: &[&str] = &[
    "test",
    "tests",
    "testing",
    "verify",
    "verification",
    "check",
    "checks",
    "lint",
    "format",
    "doc",
    "docs",
    "documentation",
    "audit",
    "review",
    "hardening",
    "fix",
    "fixes",
    "investigate",
    "investigation",
    "clean",
    "regression",
    "unit",
    "integration",
    "build",
    "compile",
    "commit",
    "committed",
    "checkpoint",
    "continue",
    "proceed",
    "progress",
    "remaining",
    "current",
    "passed",
    "passing",
    "failed",
    "failing",
    "ran",
    "running",
    "iteration",
    "iterations",
    "record",
    "status",
    "complete",
    "completed",
    "done",
    "verified",
    "tested",
    "rebuilt",
    "exit",
    "zero",
    "cases",
    "skipped",
    "summary",
    "log",
    "output",
    "wsl",
    "git",
    "branch",
    "head",
    "cargo",
    "next",
    "phase",
    "phases",
    "roadmap",
    "mission",
    "checkboxes",
    "suite",
    "autonomously",
    "autonomous",
    "mark",
    "marked",
    "both",
];

/// Generic engineering support nouns that may legitimately precede a preposition linking to
/// an authorized domain subject (e.g. `"add support for e1000"`, `"fix bug in e1000 driver"`),
/// as distinct from foreign feature nouns (`"automate payroll for the networking team"`).
const GENERIC_HEAD_SUPPORT_NOUNS: &[&str] = &[
    "bug",
    "bugs",
    "defect",
    "defects",
    "warning",
    "warnings",
    "error",
    "errors",
    "issue",
    "issues",
    "support",
    "helper",
    "helpers",
    "driver",
    "drivers",
    "module",
    "modules",
    "code",
    "logic",
    "layer",
    "stack",
    "subsystem",
    "handler",
    "handlers",
    "handling",
    "implementation",
    "performance",
    "latency",
    "memory",
    "cleanup",
    "diagnostic",
    "diagnostics",
    "logging",
    "ergonomics",
    "safety",
    "coverage",
    "benchmark",
    "benchmarks",
    "refactor",
    "refactoring",
    "optimization",
    "optimizations",
    "reliability",
    "stability",
    "compat",
    "compatibility",
    "stage",
    "item",
    "items",
    "objective",
    "objectives",
    "feature",
    "features",
    "changes",
    "update",
    "updates",
    "details",
];

/// Checks whether a clause is merely routine verification/testing/docs/investigation
/// phrasing rather than an unrelated feature addition.
fn is_routine_support_clause(
    clause: &str,
    clause_tokens: &BTreeSet<String>,
    allowed_short_tokens: &BTreeSet<String>,
) -> bool {
    if clause_tokens.is_empty()
        || clause_has_unrecognized_short_subject(clause, allowed_short_tokens)
        || !clause_tokens
            .iter()
            .all(|t| ROUTINE_SUPPORT_TOKENS.contains(&t.as_str()))
    {
        return false;
    }
    if clause.contains('$') {
        return false;
    }
    let norm = normalize_structural_text(clause);
    !norm
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .any(|w| {
            w.chars().count() == 1
                && w.chars().any(char::is_alphabetic)
                && w != "a"
                && w != "i"
                && !allowed_short_tokens.contains(w)
        })
}

/// R23-P0-04: Removes parenthetical/bracketed qualifiers (`(...)`, `[...]`, `{...}`) so an
/// unauthorized deliverable (`"build billing dashboards (DHCP client)"`) can NEVER pad its
/// substantive token coverage with authorized vocabulary tucked inside parentheses!
fn strip_parenthetical_qualifiers(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth_paren = 0usize;
    let mut depth_brack = 0usize;
    let mut depth_brace = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' => {
                depth_paren += 1;
                out.push(' ');
            }
            ')' if depth_paren > 0 => {
                depth_paren -= 1;
                out.push(' ');
            }
            '[' => {
                depth_brack += 1;
                out.push(' ');
            }
            ']' if depth_brack > 0 => {
                depth_brack -= 1;
                out.push(' ');
            }
            '{' => {
                depth_brace += 1;
                out.push(' ');
            }
            '}' if depth_brace > 0 => {
                depth_brace -= 1;
                out.push(' ');
            }
            _ if depth_paren == 0 && depth_brack == 0 && depth_brace == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// R23-P0-04 + R25-P0-02 + R26-P0-03: Extracts top-level parenthetical/bracketed fragments
/// while preserving nested delimiters AND enforcing strict balanced delimiter matching.
/// Returns `Err(())` whenever an unmatched, mismatched, or unterminated delimiter (`(`, `[`,
/// `{`, `)`, `]`, `}`) appears so malformed input fails closed into clarification-required!
fn extract_parenthetical_fragments(raw: &str) -> Result<Vec<String>, ()> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut stack: Vec<char> = Vec::new();
    for ch in raw.chars() {
        match ch {
            '(' | '[' | '{' => {
                if !stack.is_empty() {
                    cur.push(ch);
                }
                stack.push(ch);
            }
            ')' | ']' | '}' => {
                let expected = match ch {
                    ')' => '(',
                    ']' => '[',
                    '}' => '{',
                    _ => unreachable!(),
                };
                if stack.pop() != Some(expected) {
                    return Err(());
                }
                if stack.is_empty() {
                    let trimmed = cur.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_owned());
                    }
                    cur.clear();
                } else {
                    cur.push(ch);
                }
            }
            _ if !stack.is_empty() => cur.push(ch),
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err(());
    }
    Ok(out)
}

fn segment_substantive_links_with_threshold(
    segment: &str,
    target_tokens: &BTreeSet<String>,
    allowed_short: &BTreeSet<String>,
    extra_support: Option<&BTreeSet<String>>,
    strict_majority: bool,
) -> bool {
    let trimmed = segment.trim();
    if trimmed.is_empty() {
        return true;
    }
    if clause_has_unrecognized_short_subject(trimmed, allowed_short) {
        return false;
    }
    let seg_tokens = significant_tokens(trimmed);
    let substantive: BTreeSet<String> = seg_tokens
        .iter()
        .filter(|t| {
            !ROUTINE_SUPPORT_TOKENS.contains(&t.as_str())
                && !GENERIC_HEAD_SUPPORT_NOUNS.contains(&t.as_str())
                && !extra_support.is_some_and(|s| s.contains(*t))
        })
        .cloned()
        .collect();
    if substantive.is_empty() {
        let seg_norm = normalize_structural_text(trimmed);
        let seg_alnum: Vec<&str> = seg_norm
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect();
        if seg_alnum.is_empty() {
            return false;
        }
        let has_unrecognized_symbol = trimmed.chars().any(|c| {
            !c.is_alphanumeric()
                && !c.is_whitespace()
                && !matches!(
                    c,
                    '-' | '_'
                        | '/'
                        | ':'
                        | '.'
                        | '+'
                        | ','
                        | ';'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '\''
                        | '"'
                        | '!'
                        | '?'
                        | '&'
                        | '='
                        | '#'
                        | '@'
                        | '*'
                        | '<'
                        | '>'
                        | '|'
                        | '\\'
                        | '`'
                        | '~'
                )
        }) || trimmed.contains('$');
        if has_unrecognized_symbol {
            return false;
        }
        let has_unrecognized_1char_alpha = seg_alnum.iter().any(|tok| {
            tok.chars().count() == 1
                && tok.chars().any(char::is_alphabetic)
                && *tok != "a"
                && *tok != "i"
                && !target_tokens.contains(*tok)
                && !allowed_short.contains(*tok)
        });
        if has_unrecognized_1char_alpha {
            return false;
        }
        return true;
    }
    let overlap = substantive.intersection(target_tokens).count();
    if strict_majority {
        overlap >= 1 && overlap * 2 > substantive.len()
    } else {
        let cov = (overlap * 100) / substantive.len().max(1);
        overlap >= 1 && cov >= 45
    }
}

fn segment_substantive_links(
    segment: &str,
    target_tokens: &BTreeSet<String>,
    allowed_short: &BTreeSet<String>,
    extra_support: Option<&BTreeSet<String>>,
) -> bool {
    segment_substantive_links_with_threshold(
        segment,
        target_tokens,
        allowed_short,
        extra_support,
        false,
    )
}

/// R10-02 (Round 17/18/19): Validates that when a clause uses a prepositional modifier
/// (`"automate payroll for the networking team"`, `"build billing using e1000 networking"`),
/// an instrumental purpose construction (`"Use native e1000 networking to build billing"`,
/// `"Use e1000 networking for billing"`), OR a comma-separated imperative deliverable
/// (`"Using e1000 networking, build billing"`), EVERY substantive deliverable object links
/// directly to `target_tokens` (unless purely routine/generic engineering phrasing like
/// `"add unit tests for e1000"`).
fn clause_primary_object_links(
    clause: &str,
    target_tokens: &BTreeSet<String>,
    allowed_short: &BTreeSet<String>,
    extra_support: Option<&BTreeSet<String>>,
) -> bool {
    clause_primary_object_links_depth(clause, target_tokens, allowed_short, extra_support, 0)
}

fn clause_primary_object_links_depth(
    clause: &str,
    target_tokens: &BTreeSet<String>,
    allowed_short: &BTreeSet<String>,
    extra_support: Option<&BTreeSet<String>>,
    depth: usize,
) -> bool {
    const DELIVERABLE_ACTION_VERBS: &[&str] = &[
        "build",
        "implement",
        "create",
        "add",
        "develop",
        "deploy",
        "write",
        "design",
        "automate",
        "launch",
        "ship",
        "deliver",
        "introduce",
        "integrate",
        "migrate",
        "replace",
        "setup",
        "configure",
        "enable",
        "provision",
        "support",
        "run",
        "generate",
        "manage",
        "handle",
        "process",
        "serve",
        "host",
        "expose",
        "publish",
        "refactor",
        "rewrite",
        "extend",
        "expand",
        "convert",
        "turn",
        "make",
        "establish",
        "operate",
        "provide",
        "modify",
        "apply",
        "supply",
        "unify",
        "copy",
        "proxy",
    ];
    /// R26-P0-03 + R27-P1-10: ASCII-safe inflected action-verb recognizer covering base forms,
    /// irregular past/participle forms, `-s`/`-es`/`-ies`, `-ed`/`-d`/`-ied`, and `-ing`
    /// (including silent-`e` and doubled-consonant stems such as `building`, `migrating`,
    /// `shipping`, `running`, `rewriting`, `modifies`, `applies`, `built`, `wrote`, `written`,
    /// `made`, `ran`). Strictly guards ASCII alphabetic input before any byte/suffix slicing so
    /// mixed-language Unicode tokens (e.g. `退ing`) NEVER panic!
    fn is_deliverable_action_verb(raw: &str) -> bool {
        let w = raw.trim();
        if w.is_empty() || !w.is_ascii() || !w.bytes().all(|b| b.is_ascii_alphabetic()) {
            return false;
        }
        if DELIVERABLE_ACTION_VERBS.contains(&w) {
            return true;
        }
        if matches!(
            w,
            "built" | "wrote" | "written" | "made" | "ran" | "rewrote" | "rewritten"
        ) {
            return true;
        }
        let check_stem = |stem: &str| -> bool {
            if DELIVERABLE_ACTION_VERBS.contains(&stem) {
                return true;
            }
            let with_e = format!("{stem}e");
            if DELIVERABLE_ACTION_VERBS.contains(&with_e.as_str()) {
                return true;
            }
            let bytes = stem.as_bytes();
            if bytes.len() >= 3 && bytes[bytes.len() - 1] == bytes[bytes.len() - 2] {
                let dedup = &stem[..stem.len() - 1];
                if DELIVERABLE_ACTION_VERBS.contains(&dedup) {
                    return true;
                }
            }
            false
        };
        if let Some(stem) = w.strip_suffix("ing")
            && stem.len() >= 2
            && check_stem(stem)
        {
            return true;
        }
        if let Some(stem) = w.strip_suffix("ied")
            && stem.len() >= 2
        {
            let with_y = format!("{stem}y");
            if DELIVERABLE_ACTION_VERBS.contains(&with_y.as_str()) {
                return true;
            }
        }
        if let Some(stem) = w.strip_suffix("ies")
            && stem.len() >= 2
        {
            let with_y = format!("{stem}y");
            if DELIVERABLE_ACTION_VERBS.contains(&with_y.as_str()) {
                return true;
            }
        }
        if let Some(stem) = w.strip_suffix("ed")
            && stem.len() >= 2
            && check_stem(stem)
        {
            return true;
        }
        if let Some(stem) = w.strip_suffix("es")
            && stem.len() >= 2
            && check_stem(stem)
        {
            return true;
        }
        if let Some(stem) = w.strip_suffix('s')
            && stem.len() >= 2
            && DELIVERABLE_ACTION_VERBS.contains(&stem)
        {
            return true;
        }
        false
    }
    const INSTRUMENTAL_LEADINS: &[&str] = &[
        "use",
        "using",
        "leverage",
        "leveraging",
        "utilize",
        "utilizing",
        "reuse",
        "reusing",
        "apply",
        "applying",
        "employ",
        "employing",
        "repurpose",
        "repurposing",
        "adapt",
        "adapting",
        "take",
        "taking",
        "wire",
        "wiring",
        "hook",
        "hooking",
        "bridge",
        "bridging",
        "convert",
        "converting",
        "turn",
        "turning",
        "with",
        "via",
        "through",
        "from",
        "atop",
    ];
    const PURPOSE_PREPS: &[&str] = &[
        " to ",
        " for ",
        " toward ",
        " towards ",
        " into ",
        " as ",
        " in ",
        " inside ",
        " within ",
        " on ",
        " onto ",
        " at ",
        " across ",
        " over ",
        " under ",
        " with ",
        " via ",
        " through ",
        " using ",
        " leveraging ",
        " utilizing ",
        " reusing ",
        " employing ",
        " repurposing ",
        " including ",
        " incorporating ",
        " featuring ",
        " targeting ",
        " supporting ",
        " enabling ",
        " powering ",
        " serving ",
        " against ",
        " alongside ",
        " around ",
        " behind ",
        " between ",
        " among ",
        " during ",
        " regarding ",
        " about ",
        " concerning ",
        " from ",
        " by ",
        " of ",
        " atop ",
        " powered by ",
        " backed by ",
        " based on ",
        " built on ",
        " driven by ",
    ];
    /// R36-P0-07 + R39-P0-15: Relative, adverbial, consequence (`so`/`so that`/`in order to`),
    /// and participial subordinate clause boundaries that delimit a primary deliverable AND every
    /// purpose fragment uniformly across primary-object, subordinate, and purpose-tail processing.
    const SUBORDINATE_CLAUSE_BOUNDARIES: &[&str] = &[
        " so that ",
        " in order to ",
        " such that ",
        " so ",
        " therefore ",
        " thus ",
        " hence ",
        " whereby ",
        " wherein ",
        " that ",
        " which ",
        " who ",
        " whom ",
        " whose ",
        " where ",
        " when ",
        " while ",
        " whereas ",
        " although ",
        " though ",
        " because ",
        " since ",
        " unless ",
        " until ",
        " whether ",
        " capable ",
        " able ",
        " compatible ",
        " ready ",
        " designed ",
        " built ",
        " tailored ",
        " intended ",
        " aimed ",
        " geared ",
        " focused ",
        " centered ",
        " centred ",
        " dedicated ",
        " offering ",
        " providing ",
        " exposing ",
        " containing ",
        " delivering ",
        " having ",
    ];
    const INTRODUCTORY_LEADINS: &[&str] = &[
        "please",
        "kindly",
        "can",
        "could",
        "would",
        "will",
        "shall",
        "should",
        "may",
        "might",
        "must",
        "let",
        "lets",
        "we",
        "i",
        "you",
        "now",
        "next",
        "first",
        "second",
        "finally",
        "then",
        "also",
        "just",
        "simply",
        "go",
        "ahead",
        "try",
        "start",
        "begin",
        "help",
        "me",
        "us",
        "to",
        "need",
        "needs",
        "want",
        "wants",
        "plan",
        "planning",
        "intend",
        "intending",
        "proceed",
        "proceeding",
        "continue",
        "continuing",
        "autonomously",
        "autonomous",
    ];
    fn expand_contractions_for_scope(s: &str) -> String {
        let mut out = Vec::new();
        for raw in s.split_whitespace() {
            let clean = raw.replace(['\u{2019}', '\u{2018}', '`'], "'");
            match clean.as_str() {
                "let's" | "lets" => {
                    out.push("let".to_owned());
                    out.push("us".to_owned());
                }
                "we'll" => {
                    out.push("we".to_owned());
                    out.push("will".to_owned());
                }
                "i'll" => {
                    out.push("i".to_owned());
                    out.push("will".to_owned());
                }
                "you'll" => {
                    out.push("you".to_owned());
                    out.push("will".to_owned());
                }
                "we'd" => {
                    out.push("we".to_owned());
                    out.push("would".to_owned());
                }
                "i'd" => {
                    out.push("i".to_owned());
                    out.push("would".to_owned());
                }
                "you'd" => {
                    out.push("you".to_owned());
                    out.push("would".to_owned());
                }
                "we're" => {
                    out.push("we".to_owned());
                    out.push("are".to_owned());
                }
                "i'm" => {
                    out.push("i".to_owned());
                    out.push("am".to_owned());
                }
                "you're" => {
                    out.push("you".to_owned());
                    out.push("are".to_owned());
                }
                "we've" => {
                    out.push("we".to_owned());
                    out.push("have".to_owned());
                }
                "i've" => {
                    out.push("i".to_owned());
                    out.push("have".to_owned());
                }
                "can't" => {
                    out.push("can".to_owned());
                    out.push("not".to_owned());
                }
                "won't" => {
                    out.push("will".to_owned());
                    out.push("not".to_owned());
                }
                "don't" => {
                    out.push("do".to_owned());
                    out.push("not".to_owned());
                }
                "shouldn't" => {
                    out.push("should".to_owned());
                    out.push("not".to_owned());
                }
                "couldn't" => {
                    out.push("could".to_owned());
                    out.push("not".to_owned());
                }
                "wouldn't" => {
                    out.push("would".to_owned());
                    out.push("not".to_owned());
                }
                "that's" => {
                    out.push("that".to_owned());
                    out.push("is".to_owned());
                }
                "it's" => {
                    out.push("it".to_owned());
                    out.push("is".to_owned());
                }
                other => {
                    let trimmed = other.trim_matches('\'');
                    if let Some((stem, suffix)) = trimmed.split_once('\'')
                        && matches!(suffix, "s" | "ll" | "d" | "re" | "ve" | "m")
                        && !stem.is_empty()
                    {
                        out.push(stem.to_owned());
                    } else if !trimmed.is_empty() {
                        out.push(trimmed.to_owned());
                    }
                }
            }
        }
        out.join(" ")
    }
    fn strip_intro_words(s: &str) -> Vec<&str> {
        s.split_whitespace()
            .skip_while(|w| {
                INTRODUCTORY_LEADINS.contains(w)
                    || matches!(
                        *w,
                        "am" | "are" | "is" | "have" | "do" | "not" | "that" | "it"
                    )
            })
            .collect()
    }

    // 1. R23-P0-04 + R25-P0-02 + R26-P0-03: Validate parenthetical/bracketed/nested
    //    fragments strictly:
    //    - Unmatched/mismatched/unterminated delimiters fail closed (`return false`).
    //    - Reaching the recursion limit (`depth >= 4`) with unconsumed parenthetical material
    //      fails closed (`return false`) instead of stripping unvalidated material.
    //    - Inflected action verbs (`building`, `migrating`, `shipping`, `rewriting`, ...),
    //      additive cues (`plus`, `also`, `including`, `and`, `or`), AND multi-word substantive
    //      parenthetical phrases are validated independently against `target_tokens` while
    //      preserving short hardware/spec clarifications like `(Intel 82540EM)`.
    const ADDITIVE_PAREN_CUES: &[&str] = &[
        "plus",
        "also",
        "including",
        "and",
        "with",
        "alongside",
        "additionally",
        "extra",
    ];
    let Ok(paren_frags) = extract_parenthetical_fragments(clause) else {
        return false;
    };
    if !paren_frags.is_empty() && depth >= 4 {
        return false;
    }
    // R29-P0-01: Explicit narrow technical identifier grammars (architectures, buses, standards,
    // numeric/hex hardware model codes, and versions). NEVER accept arbitrary digit-bearing or
    // hyphenated words such as `(billing-portal)`, `(OAuth2Portal)`, or `(Intel Payroll2)`!
    const NARROW_SINGLE_SPEC_TOKENS: &[&str] = &[
        "x86", "x86_64", "x86-64", "x64", "amd64", "i386", "i486", "i586", "i686", "arm", "arm32",
        "arm64", "aarch64", "riscv", "riscv32", "riscv64", "rv32", "rv64", "mips", "mips64",
        "ppc64", "wasm32", "wasm64", "uefi", "bios", "acpi", "pci", "pcie", "pci-e", "usb", "usb2",
        "usb3", "ps2", "ps/2", "apic", "xapic", "x2apic", "ioapic", "hpet", "pit", "pic", "rtc",
        "dma", "irq", "msi", "msi-x", "mmio", "pio", "msr", "ahci", "nvme", "sata", "ide", "ata",
        "atapi", "virtio", "qemu", "bochs", "uart", "vga", "vesa", "gop", "elf", "elf64", "pe",
        "pe32", "pe32+", "coff", "ipv4", "ipv6", "tcp", "udp", "icmp", "arp", "dhcp", "dns",
        "posix", "ansi", "utf8", "utf-8", "utf16", "utf-16", "ascii", "win32", "win64", "ntfs",
        "fat12", "fat16", "fat32", "ext2", "ext3", "ext4",
    ];
    const NARROW_STANDARD_PREFIXES: &[&str] = &["rfc", "ieee", "iso", "ansi", "posix"];
    const NARROW_BUS_PREFIXES: &[&str] = &["pci", "pcie", "pci-e", "usb", "acpi"];
    const NARROW_VENDOR_PREFIXES: &[&str] = &[
        "intel", "amd", "arm", "riscv", "realtek", "broadcom", "virtio", "qemu", "bochs", "nvidia",
        "apple", "linux", "windows", "uefi", "acpi", "pci", "pcie", "usb",
    ];
    const NARROW_HW_MODEL_PREFIXES: &[&str] = &[
        "e1000", "rtl", "igb", "ixgbe", "igc", "ne2000", "r8169", "bcm", "i8254", "i8259", "ax88",
        "pcnet", "virtio",
    ];
    let is_dotted_numeric = |s: &str| -> bool {
        !s.is_empty()
            && s.len() <= 16
            && s.split('.')
                .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
    };
    let is_hex4 = |s: &str| -> bool { s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()) };
    let is_pci_usb_id = |s: &str| -> bool {
        if let Some((v, d)) = s.split_once(':') {
            is_hex4(v) && is_hex4(d)
        } else if let Some(rest) = s.strip_prefix("0x") {
            !rest.is_empty() && rest.len() <= 16 && rest.bytes().all(|b| b.is_ascii_hexdigit())
        } else {
            false
        }
    };
    let is_version_tok = |s: &str| -> bool {
        if let Some(rest) = s.strip_prefix('v') {
            is_dotted_numeric(rest)
        } else if let Some(rest) = s.strip_prefix("rev.").or_else(|| s.strip_prefix("rev")) {
            is_dotted_numeric(rest)
        } else {
            false
        }
    };
    let is_digit_led_hw_code = |s: &str| -> bool {
        // Pure hardware model/chipset numbers starting with >= 3 ASCII digits plus at most 3
        // trailing revision/variant letters (e.g. `82540em`, `82574l`, `16550a`, `8042`).
        if s.len() < 3 || s.len() > 12 || !s.is_ascii() {
            return false;
        }
        let digit_prefix = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_prefix < 3 {
            return false;
        }
        let suffix = &s[digit_prefix..];
        if suffix.is_empty() {
            return true;
        }
        let suffix = suffix.strip_prefix('-').unwrap_or(suffix);
        !suffix.is_empty() && suffix.len() <= 3 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
    };
    let is_known_hw_model = |s: &str| -> bool {
        if is_digit_led_hw_code(s) || is_pci_usb_id(s) || is_version_tok(s) {
            return true;
        }
        for &pref in NARROW_HW_MODEL_PREFIXES {
            if let Some(rest) = s.strip_prefix(pref) {
                if rest.is_empty() && pref.bytes().any(|b| b.is_ascii_digit()) {
                    return true;
                }
                if !rest.is_empty() && rest.len() <= 6 {
                    let rest_clean = rest.strip_prefix('-').unwrap_or(rest);
                    let digits = rest_clean
                        .bytes()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    let tail = &rest_clean[digits..];
                    if (pref.bytes().any(|b| b.is_ascii_digit())
                        && rest_clean.len() <= 2
                        && rest_clean.bytes().all(|b| b.is_ascii_alphanumeric()))
                        || (digits >= 2
                            && tail.len() <= 2
                            && tail.bytes().all(|b| b.is_ascii_alphabetic()))
                    {
                        return true;
                    }
                }
            }
        }
        false
    };
    let is_standard_compact = |s: &str| -> bool {
        for &pref in NARROW_STANDARD_PREFIXES {
            if let Some(rest) = s.strip_prefix(pref) {
                let rest = rest.strip_prefix('-').unwrap_or(rest);
                if is_dotted_numeric(rest) {
                    return true;
                }
            }
        }
        false
    };
    let is_narrow_technical_spec_qualifier = |words: &[&str]| -> bool {
        if words.is_empty() || words.len() > 3 {
            return false;
        }
        if words.len() == 1 {
            let w = words[0];
            if w.is_empty() || !w.is_ascii() {
                return false;
            }
            return NARROW_SINGLE_SPEC_TOKENS.contains(&w)
                || is_dotted_numeric(w)
                || is_known_hw_model(w)
                || is_standard_compact(w)
                || target_tokens.contains(w)
                || allowed_short.contains(w)
                || ROUTINE_SUPPORT_TOKENS.contains(&w);
        }
        // 2- or 3-token explicit technical specification grammars ONLY:
        // 1. Standard/Spec: `(RFC 2131)`, `(IEEE 802.3)`, `(ISO 9660)` (+ optional version)
        if NARROW_STANDARD_PREFIXES.contains(&words[0])
            && is_dotted_numeric(words[1])
            && (words.len() == 2 || is_version_tok(words[2]))
        {
            return true;
        }
        // 2. Bus identifier: `(PCI 8086:100E)`, `(USB 046d:c52b)`, `(PCI 8086 100E)`
        if NARROW_BUS_PREFIXES.contains(&words[0])
            && ((words.len() == 2 && is_pci_usb_id(words[1]))
                || (words.len() == 3 && is_hex4(words[1]) && is_hex4(words[2])))
        {
            return true;
        }
        // 3. Vendor/platform + strict hardware model or spec code: `(Intel 82540EM)`,
        //    `(Realtek RTL8139)`, `(Intel 82540EM x86_64)` — NEVER English words + trailing digit
        //    such as `(Intel Payroll2)`!
        NARROW_VENDOR_PREFIXES.contains(&words[0])
            && words[1..].iter().all(|tok| {
                tok.is_ascii()
                    && (is_known_hw_model(tok)
                        || is_dotted_numeric(tok)
                        || NARROW_SINGLE_SPEC_TOKENS.contains(tok))
            })
    };
    for paren_frag in paren_frags {
        let stripped_pf = strip_parenthetical_qualifiers(&paren_frag);
        let pf_norm = expand_contractions_for_scope(&normalize_structural_text(&stripped_pf));
        let pf_words: Vec<&str> = pf_norm.split_whitespace().collect();
        let has_verb_in_frag = pf_words.iter().any(|w| is_deliverable_action_verb(w));
        let has_nested_qual = paren_frag.contains(['(', '[', '{', ')', ']', '}']);
        let has_additive_cue = pf_words.iter().any(|w| ADDITIVE_PAREN_CUES.contains(w))
            || stripped_pf.contains([',', ';']);
        // R28-P0-02: Require independent substantive linkage for EVERY non-empty parenthetical
        // fragment UNLESS it strictly matches the narrow positive hardware/spec qualifier
        // recognizer (with zero verbs, zero additive cues, and zero nested delimiters)!
        let is_nonempty_frag = !pf_words.is_empty();
        let requires_substantive_validation = has_verb_in_frag
            || has_nested_qual
            || has_additive_cue
            || (is_nonempty_frag && !is_narrow_technical_spec_qualifier(&pf_words));
        if requires_substantive_validation {
            // R30-P0-01: Non-empty nontechnical parentheticals MUST contain independently
            // recognized linked content (NEVER pass on empty substantive token sets caused by
            // non-ASCII scripts, pure punctuation/symbols, stop words, or fragmented 1-char tokens!).
            if !stripped_pf.trim().is_empty() {
                let pf_alnum_frags: Vec<&str> = pf_norm
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|s| !s.is_empty())
                    .collect();
                if pf_alnum_frags.is_empty() {
                    return false;
                }
                let has_unrecognized_symbol = stripped_pf.chars().any(|c| {
                    !c.is_alphanumeric()
                        && !c.is_whitespace()
                        && !matches!(
                            c,
                            '-' | '_'
                                | '/'
                                | ':'
                                | '.'
                                | '+'
                                | ','
                                | ';'
                                | '('
                                | ')'
                                | '['
                                | ']'
                                | '{'
                                | '}'
                                | '\''
                                | '"'
                                | '!'
                                | '?'
                                | '&'
                                | '='
                                | '#'
                                | '@'
                                | '*'
                                | '<'
                                | '>'
                                | '|'
                                | '\\'
                                | '`'
                                | '~'
                        )
                }) || stripped_pf.contains('$');
                if has_unrecognized_symbol {
                    return false;
                }
                let has_unrecognized_1char_alpha = pf_alnum_frags.iter().any(|tok| {
                    tok.chars().count() == 1
                        && tok.chars().any(char::is_alphabetic)
                        && *tok != "a"
                        && !target_tokens.contains(*tok)
                        && !allowed_short.contains(*tok)
                });
                if has_unrecognized_1char_alpha {
                    return false;
                }
                let pf_sig = significant_tokens(&pf_norm);
                let pf_substantive_empty = pf_sig.iter().all(|t| {
                    ROUTINE_SUPPORT_TOKENS.contains(&t.as_str())
                        || GENERIC_HEAD_SUPPORT_NOUNS.contains(&t.as_str())
                        || extra_support.is_some_and(|s| s.contains(t))
                });
                if pf_substantive_empty {
                    let has_positive_recognition = pf_alnum_frags.iter().any(|tok| {
                        target_tokens.contains(*tok)
                            || allowed_short.contains(*tok)
                            || ROUTINE_SUPPORT_TOKENS.contains(tok)
                            || extra_support.is_some_and(|s| s.contains(*tok))
                    });
                    if !has_positive_recognition {
                        return false;
                    }
                }
            }
            // 2.4.3: Because outer `split_expansion_clauses` preserves balanced parentheticals as
            // one unit, split any multi-item parenthetical fragment here and require EVERY
            // sub-clause independently to link so padded lists like `(WAL CRC32C, plus billing
            // dashboard)` or `(WAL CRC32C; USB4 audio)` can NEVER smuggle an unauthorized item!
            let pf_subclauses = split_expansion_clauses(&paren_frag);
            if pf_subclauses.len() > 1 {
                for sub in &pf_subclauses {
                    if !clause_primary_object_links_depth(
                        sub,
                        target_tokens,
                        allowed_short,
                        extra_support,
                        depth + 1,
                    ) {
                        return false;
                    }
                    let sub_stripped = strip_parenthetical_qualifiers(sub);
                    let sub_norm =
                        expand_contractions_for_scope(&normalize_structural_text(&sub_stripped));
                    let sub_ct = significant_tokens(&sub_norm);
                    if sub_ct.is_empty() {
                        if !tokenless_clause_is_benign(
                            sub,
                            &sub_ct,
                            target_tokens,
                            allowed_short,
                            extra_support,
                        ) {
                            return false;
                        }
                    } else if !is_routine_support_clause(sub, &sub_ct, allowed_short)
                        && !segment_substantive_links_with_threshold(
                            &sub_norm,
                            target_tokens,
                            allowed_short,
                            extra_support,
                            true,
                        )
                    {
                        return false;
                    }
                }
            }
            if !clause_primary_object_links_depth(
                &paren_frag,
                target_tokens,
                allowed_short,
                extra_support,
                depth + 1,
            ) {
                return false;
            }
            if !has_verb_in_frag
                && !segment_substantive_links_with_threshold(
                    &pf_norm,
                    target_tokens,
                    allowed_short,
                    extra_support,
                    true,
                )
            {
                return false;
            }
        }
        for (vi, w) in pf_words.iter().enumerate() {
            if is_deliverable_action_verb(w) {
                let deliv = pf_words[vi..].join(" ");
                let deliv_padded = format!(" {deliv} ");
                let deliv_head = PURPOSE_PREPS
                    .iter()
                    .filter_map(|p| deliv_padded.find(p))
                    .min()
                    .map_or(deliv.as_str(), |idx| deliv_padded[..idx].trim());
                if !segment_substantive_links_with_threshold(
                    deliv_head,
                    target_tokens,
                    allowed_short,
                    extra_support,
                    true,
                ) {
                    return false;
                }
                if !segment_substantive_links_with_threshold(
                    &deliv,
                    target_tokens,
                    allowed_short,
                    extra_support,
                    true,
                ) {
                    return false;
                }
            }
        }
    }
    let core_clause = strip_parenthetical_qualifiers(clause);

    // 1b. Comma-, colon-, semicolon-, or dash-separated imperative deliverables
    //     (e.g. `"Using native e1000 networking, please build billing"` or
    //     `"Using e1000 networking: build billing"`): validate every segment independently!
    if core_clause.contains([',', ':', ';', '—', '–']) {
        for part in core_clause.split([',', ':', ';', '—', '–']).skip(1) {
            let part_norm = expand_contractions_for_scope(&normalize_structural_text(part));
            let stripped = strip_intro_words(&part_norm);
            let verb_pos = stripped
                .iter()
                .take(2)
                .position(|w| is_deliverable_action_verb(w));
            if let Some(vp) = verb_pos {
                let deliv = stripped[vp..].join(" ");
                let part_padded = format!(" {deliv} ");
                let part_head = PURPOSE_PREPS
                    .iter()
                    .filter_map(|p| part_padded.find(p))
                    .min()
                    .map_or(deliv.as_str(), |idx| part_padded[..idx].trim());
                if !segment_substantive_links_with_threshold(
                    part_head,
                    target_tokens,
                    allowed_short,
                    extra_support,
                    true,
                ) {
                    return false;
                }
            }
        }
    }

    // 1c. R24-P0-04: Validate pre-colon (`:`) and pre-spaced-dash (` - `) deliverable heads
    //     whenever the leading segment carries a deliverable action verb (e.g.
    //     `"Build billing dashboards: DHCP client over native e1000 networking"`), while
    //     preserving ordinary phase-label prefixes (`"Phase 1: DHCP client over native e1000"`).
    for delim in [":", " - "] {
        if let Some((head_raw, _)) = core_clause.split_once(delim) {
            let head_norm = expand_contractions_for_scope(&normalize_structural_text(head_raw));
            if head_norm.split_whitespace().any(is_deliverable_action_verb)
                && !segment_substantive_links_with_threshold(
                    &head_norm,
                    target_tokens,
                    allowed_short,
                    extra_support,
                    true,
                )
            {
                return false;
            }
        }
    }

    // Also validate the pre-comma/pre-appositive head separately so trailing appositive
    // padding (`"Use e1000 networking to build billing dashboards, DHCP client"`) cannot
    // inflate coverage of the actual deliverable!
    let primary_core = core_clause
        .split([',', ';', '—', '–'])
        .next()
        .unwrap_or(core_clause.as_str());
    let norm_full = expand_contractions_for_scope(&normalize_structural_text(&core_clause));
    let norm_primary = expand_contractions_for_scope(&normalize_structural_text(primary_core));

    for norm in [&norm_primary, &norm_full] {
        let padded = format!(" {norm} ");

        // 2. R35-P0-05 + R36-P0-07: Require substantive authorization of the PRIMARY deliverable
        //    independently of ANY prepositional, relative, adverbial, or participial subordinate
        //    clause (`PURPOSE_PREPS` U `SUBORDINATE_CLAUSE_BOUNDARIES`), AND enforce the
        //    grammar-independent leading-prefix invariant so ANY unlisted paraphrase
        //    (`"Build payroll processing that features ..."`, `"Build payroll frobnicating ..."`)
        //    carrying >= 2 consecutive unmatched substantive tokens before the first authorized
        //    token CANNOT inherit authorization from trailing authorized vocabulary!
        let earliest_boundary = PURPOSE_PREPS
            .iter()
            .chain(SUBORDINATE_CLAUSE_BOUNDARIES.iter())
            .filter_map(|p| padded.find(p))
            .min();
        if let Some(pos) = earliest_boundary {
            let head = padded[..pos].trim();
            if !segment_substantive_links(head, target_tokens, allowed_short, extra_support) {
                return false;
            }
        } else if (core_clause.len() < clause.len() || norm.as_str() != norm_full.as_str())
            && !segment_substantive_links_with_threshold(
                norm,
                target_tokens,
                allowed_short,
                extra_support,
                true,
            )
        {
            return false;
        }
        // Grammar-independent leading primary-object prefix check (covers arbitrary unlisted
        // participles/relatives/adjectives placed between an unauthorized primary deliverable and
        // trailing authorized keywords):
        {
            let stripped_words = strip_intro_words(norm);
            let mut after_verb = stripped_words
                .iter()
                .copied()
                .skip_while(|w| is_deliverable_action_verb(w) || SCOPE_STOP_WORDS.contains(w));
            let mut leading_unmatched = 0usize;
            for raw_word in after_verb.by_ref() {
                let word_norm = normalize_structural_text(raw_word);
                if word_norm.is_empty() {
                    continue;
                }
                let mut hit_authorized = false;
                for tok in word_norm
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|s| !s.is_empty())
                {
                    if target_tokens.contains(tok) || allowed_short.contains(tok) {
                        hit_authorized = true;
                        break;
                    }
                    if tok.len() < 3
                        || SCOPE_STOP_WORDS.contains(&tok)
                        || ROUTINE_SUPPORT_TOKENS.contains(&tok)
                        || GENERIC_HEAD_SUPPORT_NOUNS.contains(&tok)
                        || extra_support.is_some_and(|s| s.contains(tok))
                    {
                        continue;
                    }
                    leading_unmatched += 1;
                    if leading_unmatched >= 2 {
                        return false;
                    }
                }
                if hit_authorized {
                    break;
                }
            }
        }
        // R36-P0-07 + R37-P0-07: Validate substantive subordinate complements independently of
        // primary-object overlap using the EXACT SAME `SUBORDINATE_CLAUSE_BOUNDARIES` grammar used
        // for primary-object extraction! Rejects BOTH unlisted-verb complements (`"that calculates
        // payroll"`) AND adverbial/participial complements (`"when building payroll processing"`,
        // `"capable of payroll"`, `"dedicated to billing"`), regardless of primary-object overlap.
        const LEADING_COMPLEMENT_PREPS: &[&str] = &[
            "of ", "for ", "to ", "with ", "on ", "into ", "in ", "at ", "by ", "from ", "toward ",
            "towards ", "around ", "about ", "over ", "under ", "through ", "across ", "against ",
            "as ",
        ];
        // R38-P0-10: ONE shared clause segmentation helper (`PURPOSE_PREPS` U
        // `SUBORDINATE_CLAUSE_BOUNDARIES`) used uniformly across primary-object, subordinate,
        // and purpose-tail processing so an unrelated purpose can NEVER borrow vocabulary from
        // a later subordinate clause!
        let truncate_at_next_boundary = |text: &str| -> String {
            let text_padded = format!(" {text} ");
            PURPOSE_PREPS
                .iter()
                .chain(SUBORDINATE_CLAUSE_BOUNDARIES.iter())
                .filter_map(|p| text_padded.find(p))
                .min()
                .map_or_else(
                    || text.trim().to_owned(),
                    |idx| text_padded[..idx].trim().to_owned(),
                )
        };
        for sub_marker in SUBORDINATE_CLAUSE_BOUNDARIES {
            let mut search_from = 0usize;
            while let Some(rel) = padded[search_from..].find(sub_marker) {
                let after_start = search_from + rel + sub_marker.len();
                let mut after = padded[after_start..].trim();
                // Strip leading linking prepositions after participial/adjectival introducers
                // (e.g. `"capable of payroll"`, `"dedicated to billing"`).
                loop {
                    let mut stripped_any = false;
                    for prep in LEADING_COMPLEMENT_PREPS {
                        if let Some(rest) = after.strip_prefix(prep) {
                            after = rest.trim_start();
                            stripped_any = true;
                            break;
                        }
                    }
                    if !stripped_any {
                        break;
                    }
                }
                let fragment = truncate_at_next_boundary(after);
                if !fragment.is_empty()
                    && !segment_substantive_links_with_threshold(
                        &fragment,
                        target_tokens,
                        allowed_short,
                        extra_support,
                        true,
                    )
                {
                    return false;
                }
                let frag_words: Vec<&str> = fragment.split_whitespace().collect();
                for (vi, w) in frag_words.iter().enumerate() {
                    if is_deliverable_action_verb(w) {
                        let deliverable = frag_words[vi..].join(" ");
                        if !segment_substantive_links_with_threshold(
                            &deliverable,
                            target_tokens,
                            allowed_short,
                            extra_support,
                            true,
                        ) {
                            return false;
                        }
                    }
                }
                search_from = after_start;
            }
        }

        // 3. R19-P0-01 + R20-P0-01 + R23-P0-04 + R35-P0-05 + R37-P0-07 + R38-P0-10 + R39-P0-15:
        //    Unbounded scan of EVERY purpose tail (`PURPOSE_TAIL_MARKERS`, every element guaranteed
        //    present in `PURPOSE_PREPS` U `SUBORDINATE_CLAUSE_BOUNDARIES`) using the single unified
        //    clause boundary grammar so no purpose fragment can ever retain a trailing clause echo!
        const PURPOSE_TAIL_MARKERS: &[&str] = &[
            " to ",
            " so that ",
            " in order to ",
            " such that ",
            " so ",
            " for ",
        ];
        for marker in PURPOSE_TAIL_MARKERS {
            let mut search_from = 0usize;
            while let Some(rel) = padded[search_from..].find(marker) {
                let after_start = search_from + rel + marker.len();
                let after = padded[after_start..].trim();
                let fragment = truncate_at_next_boundary(after);
                if !fragment.is_empty()
                    && !segment_substantive_links_with_threshold(
                        &fragment,
                        target_tokens,
                        allowed_short,
                        extra_support,
                        true,
                    )
                {
                    return false;
                }
                let frag_words: Vec<&str> = fragment.split_whitespace().collect();
                for (vi, w) in frag_words.iter().enumerate() {
                    if is_deliverable_action_verb(w) {
                        let deliverable = frag_words[vi..].join(" ");
                        if !segment_substantive_links_with_threshold(
                            &deliverable,
                            target_tokens,
                            allowed_short,
                            extra_support,
                            true,
                        ) {
                            return false;
                        }
                    }
                }
                search_from = after_start;
            }
        }

        // 4. R19-P0-01 + R20-P0-01 + R21-P0-01 + R22-P0-01 + R23-P0-04: Validate destination /
        //    beneficiary / context tails on instrumental and direct deliverable clauses!
        let stripped_clause_words = strip_intro_words(norm);
        let effective_leading_word = stripped_clause_words.first().copied().unwrap_or("");
        let has_mid_instrumental = [
            " use ",
            " uses ",
            " used ",
            " using ",
            " reuse ",
            " reuses ",
            " reused ",
            " reusing ",
            " via ",
            " leverage ",
            " leverages ",
            " leveraged ",
            " leveraging ",
            " utilize ",
            " utilizes ",
            " utilized ",
            " utilizing ",
            " repurpose ",
            " repurposes ",
            " repurposed ",
            " repurposing ",
            " apply ",
            " applies ",
            " applied ",
            " applying ",
            " employ ",
            " employs ",
            " employed ",
            " employing ",
            " adapt ",
            " adapts ",
            " adapted ",
            " adapting ",
            " wire ",
            " wires ",
            " wired ",
            " wiring ",
            " hook ",
            " hooks ",
            " hooked ",
            " hooking ",
            " bridge ",
            " bridges ",
            " bridged ",
            " bridging ",
            " convert ",
            " converts ",
            " converted ",
            " converting ",
            " turn ",
            " turns ",
            " turned ",
            " turning ",
        ]
        .iter()
        .any(|m| padded.contains(m));
        let is_instrumental =
            INSTRUMENTAL_LEADINS.contains(&effective_leading_word) || has_mid_instrumental;
        // R33-P0-01 + R34-P0-09 + R35-P0-05 + R38-P0-10: Use ONE authoritative delimiter set
        // (`PURPOSE_PREPS` U `SUBORDINATE_CLAUSE_BOUNDARIES`) across primary-object extraction,
        // subordinate complements, purpose-tail deliverables, AND outer `tail_head` truncation!
        for p in PURPOSE_PREPS {
            let mut search_from = 0usize;
            while let Some(rel) = padded[search_from..].find(p) {
                let after_start = search_from + rel + p.len();
                let tail = padded[after_start..].trim();
                let tail_head = truncate_at_next_boundary(tail);
                if !segment_substantive_links_with_threshold(
                    &tail_head,
                    target_tokens,
                    allowed_short,
                    extra_support,
                    is_instrumental,
                ) {
                    return false;
                }
                search_from = after_start;
            }
        }
    }

    true
}

/// R10-02 (Round 17): Requires EVERY non-routine clause independently to exhibit meaningful
/// domain linkage to `target_tokens` — including its primary direct object — so an unrelated
/// clause sharing one incidental word (`"automate payroll for the networking team"`) can NEVER
/// inherit authorization from another clause or from aggregate token coverage!
fn clause_links_meaningfully(
    clause: &str,
    c_toks: &BTreeSet<String>,
    target_tokens: &BTreeSet<String>,
    allowed_short: &BTreeSet<String>,
    min_coverage_pct: usize,
    is_multi_clause: bool,
) -> bool {
    // R26-P0-03 + R31-P0-01: ALWAYS validate delimiters, parenthetical/bracketed qualifiers,
    // unrecognized symbols/1-char tokens, and primary-object linkage BEFORE any routine-support
    // shortcut can return `true`!
    if extract_parenthetical_fragments(clause).is_err() {
        return false;
    }
    if !clause_primary_object_links(clause, target_tokens, allowed_short, None) {
        return false;
    }
    if is_routine_support_clause(clause, c_toks, allowed_short) {
        return true;
    }
    if clause_has_unrecognized_short_subject(clause, allowed_short) {
        return false;
    }
    // R24-P0-04: Score aggregate clause linkage against the qualifier-stripped core whenever
    // parenthetical padding was removed so authorized tokens stuffed inside `(...)` can NEVER
    // inflate aggregate coverage of an unrelated primary deliverable!
    let stripped_clause = strip_parenthetical_qualifiers(clause);
    let effective_toks: BTreeSet<String> = if stripped_clause.len() < clause.len() {
        let core_toks = significant_tokens(&normalize_structural_text(&stripped_clause));
        if core_toks
            .iter()
            .any(|t| !ROUTINE_SUPPORT_TOKENS.contains(&t.as_str()))
        {
            core_toks
        } else {
            c_toks.clone()
        }
    } else {
        c_toks.clone()
    };
    let non_routine: BTreeSet<String> = effective_toks
        .iter()
        .filter(|t| !ROUTINE_SUPPORT_TOKENS.contains(&t.as_str()))
        .cloned()
        .collect();
    if non_routine.is_empty() {
        // 2.4.3: Never allow unrecognized 1-character alphabetic subjects (`"test X"`) or `$`
        // symbols (`"test $$$"`) to pass via the empty `non_routine` shortcut!
        if clause.contains('$')
            || normalize_structural_text(clause)
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .any(|w| {
                    w.chars().count() == 1
                        && w.chars().any(char::is_alphabetic)
                        && w != "a"
                        && w != "i"
                        && !target_tokens.contains(w)
                        && !allowed_short.contains(w)
                })
        {
            return false;
        }
        return true;
    }
    let overlap = non_routine.intersection(target_tokens).count();
    let cov = (overlap * 100) / non_routine.len().max(1);
    if overlap == 0 || cov < min_coverage_pct {
        return false;
    }
    if !clause_primary_object_links(clause, target_tokens, allowed_short, None) {
        return false;
    }
    // R10-02 (Round 17/18): In a multi-clause proposal, strip generic engineering support nouns
    // from the added clause and require strong core domain linkage (>= 70%) so unrelated foreign
    // work objects riding on incidental domain overlap (`"and build billing using e1000 networking"`,
    // `"and build billing e1000 networking"`, `"and payroll networking"`) NEVER inherit authorization!
    if is_multi_clause {
        let domain_core: BTreeSet<&String> = non_routine
            .iter()
            .filter(|t| !GENERIC_HEAD_SUPPORT_NOUNS.contains(&t.as_str()))
            .collect();
        if !domain_core.is_empty() {
            let core_overlap = domain_core
                .iter()
                .filter(|t| target_tokens.contains(**t))
                .count();
            let core_cov = (core_overlap * 100) / domain_core.len();
            if core_overlap == 0 || core_cov < 70 {
                return false;
            }
        }
    }
    true
}

/// Splits multi-clause proposed work on conjunctions that frequently bundle unrelated
/// additions (`;`, ` plus `, ` and also `, ` also `, ` as well as `, ` additionally `,
/// ` along with `, AND ordinary ` and ` / ` & ` when followed by an action verb such as
/// `"Deliver native e1000 networking and implement USB4 audio"`; R7-03, R8-03).
fn split_expansion_clauses(raw_work: &str) -> Vec<String> {
    // R10-02 + 2.4.3: Split raw newlines BEFORE normalizing whitespace so newline-separated
    // independent actions (`"Deliver native e1000 networking\nAdd payroll"`) stay separate
    // clauses, then split sentence-separated actions (`. `, `! `, `? `), list/conjunction
    // separators (`;`, ` plus `, ..., `, `, ` and `, ` & `) ONLY at top-level delimiter depth
    // (`depth == 0`) so balanced parentheticals like `(Embedded KV Engine, Snapshots & Compaction)`
    // are never torn into unmatched parentheses (parentheticals are still recursively validated by
    // `extract_parenthetical_fragments` and `clause_primary_object_links`!).
    let advance_depth = |ch: char, dp: &mut usize, db: &mut usize, dc: &mut usize| match ch {
        '(' => *dp += 1,
        ')' => *dp = dp.saturating_sub(1),
        '[' => *db += 1,
        ']' => *db = db.saturating_sub(1),
        '{' => *dc += 1,
        '}' => *dc = dc.saturating_sub(1),
        _ => {}
    };
    let mut clauses = Vec::new();
    for raw_line in raw_work.lines() {
        let line = normalize_structural_text(raw_line);
        if line.is_empty() {
            continue;
        }
        let mut start = 0usize;
        let bytes = line.as_bytes();
        let mut idx = 0usize;
        let (mut dp, mut db, mut dc) = (0usize, 0usize, 0usize);
        while idx < bytes.len() {
            let Some(ch) = line[idx..].chars().next() else {
                break;
            };
            advance_depth(ch, &mut dp, &mut db, &mut dc);
            if dp == 0
                && db == 0
                && dc == 0
                && matches!(ch, '.' | '!' | '?')
                && idx + 1 < bytes.len()
                && bytes[idx + 1].is_ascii_whitespace()
            {
                let seg = line[start..idx].trim();
                if !seg.is_empty() {
                    clauses.push(seg.to_owned());
                }
                idx += 1;
                while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                    idx += 1;
                }
                start = idx;
                continue;
            }
            idx += ch.len_utf8();
        }
        let tail = line[start..].trim();
        if !tail.is_empty() {
            clauses.push(tail.to_owned());
        }
    }
    if clauses.is_empty() {
        let fallback = normalize_structural_text(raw_work);
        if !fallback.is_empty() {
            clauses.push(fallback);
        }
    }
    for sep in [
        ";",
        " plus ",
        " and also ",
        " also ",
        " as well as ",
        " additionally ",
        " along with ",
        ", then ",
        " then ",
    ] {
        let mut next = Vec::new();
        for c in clauses {
            let (mut dp, mut db, mut dc) = (0usize, 0usize, 0usize);
            let mut cur_start = 0usize;
            let mut i = 0usize;
            while i < c.len() {
                if dp == 0 && db == 0 && dc == 0 && c[i..].starts_with(sep) {
                    let t = c[cur_start..i].trim();
                    if !t.is_empty() {
                        next.push(t.to_owned());
                    }
                    i += sep.len();
                    cur_start = i;
                    continue;
                }
                if let Some(ch) = c[i..].chars().next() {
                    advance_depth(ch, &mut dp, &mut db, &mut dc);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            let tail = c[cur_start..].trim();
            if !tail.is_empty() {
                next.push(tail.to_owned());
            }
        }
        clauses = next;
    }
    // R8-03 + R10-02 (Round 15/16): Split comma-separated clauses (with or without following
    // whitespace, excluding numeric thousands separators like `1,000`) AND conjunction-joined
    // clauses (`", and "`, `" and "`, `" & "`) WHENEVER at top-level delimiter depth (`depth == 0`)
    // AND the left side already carries a completed subject/object (`left_has_subject_or_object`).
    // This structurally prevents ANY unlisted verb (`"and automate payroll"`, `", and frobnicate
    // payroll"`) from smuggling unrelated work via aggregate token overlap while explicitly
    // preserving coordinated shared-object verb phrases (`"Implement and verify native e1000
    // networking"`, where `left` has no independent object of its own)!
    let mut final_clauses = Vec::new();
    for c in clauses {
        let mut cur_start = 0usize;
        let bytes = c.as_bytes();
        let (mut dp, mut db, mut dc) = (0usize, 0usize, 0usize);
        let mut i = 0usize;
        while i < bytes.len() {
            let matched_len = if dp != 0 || db != 0 || dc != 0 {
                None
            } else if c[i..].starts_with(", and ") {
                Some(6)
            } else if c[i..].starts_with(" and ") {
                Some(5)
            } else if c[i..].starts_with(" & ") {
                Some(3)
            } else if bytes[i] == b',' {
                // Skip numeric comma separators like `1,000` or `4,096`.
                let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
                let next_digit = i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit();
                if prev_digit && next_digit {
                    None
                } else {
                    Some(1)
                }
            } else {
                None
            };
            if let Some(mlen) = matched_len {
                let after = c[i + mlen..].trim_start();
                let left = c[cur_start..i].trim();
                // R10-02: Preserve coordinated shared-object compound verbs where `left`
                // consists exclusively of action verbs/connectors/stop words with no
                // independent subject/object of its own (e.g. `"Implement and verify core"`).
                let left_has_subject_or_object = left
                    .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-')
                    .any(|w| {
                        !w.is_empty() && !is_clause_action_verb(w) && !SCOPE_STOP_WORDS.contains(&w)
                    });
                let should_split = left_has_subject_or_object && !after.is_empty();
                if should_split {
                    final_clauses.push(left.to_owned());
                    cur_start = i + mlen;
                    while cur_start < bytes.len() && bytes[cur_start].is_ascii_whitespace() {
                        cur_start += 1;
                    }
                    i = cur_start;
                    continue;
                }
            }
            // Advance by one UTF-8 char boundary.
            if let Some(ch) = c[i..].chars().next() {
                advance_depth(ch, &mut dp, &mut db, &mut dc);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        let rem = c[cur_start..].trim();
        if !rem.is_empty() {
            final_clauses.push(rem.to_owned());
        }
    }
    final_clauses
}

/// Computes deterministic objective linkage score between `proposed_work` and `phase` (R6-03).
/// Returns `None` if the work is unrelated OR bundles an unlinked expansion clause.
fn phase_linkage_score(
    proposed_work: &str,
    phase: &AuthorizedRoadmapPhase,
    explicit_phase_supplied: bool,
) -> Option<usize> {
    let work_norm = normalize_structural_text(proposed_work);
    if work_norm.is_empty() {
        return None;
    }
    let work_tokens = significant_tokens(&work_norm);
    if work_tokens.is_empty() {
        return None;
    }

    let title_norm = normalize_structural_text(&phase.title);
    let mut phase_tokens = significant_tokens(&title_norm);
    let mut phase_short = short_domain_tokens(&title_norm);
    for obj in &phase.objectives {
        let norm_obj = normalize_structural_text(obj);
        phase_tokens.extend(significant_tokens(&norm_obj));
        phase_short.extend(short_domain_tokens(&norm_obj));
    }
    if phase_tokens.is_empty() {
        return None;
    }

    // R8-03 + R9-02 + R10-02 + R32-P0-01: Require EVERY non-empty structural clause
    // independently — INCLUDING tokenless clauses like `($$$)` or `X` — to pass structural
    // qualifier validation and meaningful linkage so unrelated or malformed clauses can NEVER
    // inherit authorization from another clause or aggregate coverage!
    let clauses = split_expansion_clauses(proposed_work);
    let multi = clauses.len() > 1;
    let support_tokens = corrective_support_tokens();
    let mut saw_positive_phase_clause = false;
    for clause in &clauses {
        if !clause_primary_object_links(
            clause,
            &phase_tokens,
            &phase_short,
            multi.then_some(&support_tokens),
        ) {
            return None;
        }
        let c_toks = significant_tokens(clause);
        if c_toks.is_empty() {
            if !tokenless_clause_is_benign(
                clause,
                &c_toks,
                &phase_tokens,
                &phase_short,
                multi.then_some(&support_tokens),
            ) {
                return None;
            }
            continue;
        }
        if multi && is_routine_support_clause(clause, &c_toks, &phase_short) {
            continue;
        }
        if !clause_links_meaningfully(
            clause,
            &c_toks,
            &phase_tokens,
            &phase_short,
            if explicit_phase_supplied { 40 } else { 45 },
            multi,
        ) {
            return None;
        }
        saw_positive_phase_clause = true;
    }
    if multi && !saw_positive_phase_clause {
        return None;
    }

    let overlap = work_tokens.intersection(&phase_tokens).count();
    let coverage_num = overlap * 100;
    let coverage_pct = coverage_num / work_tokens.len().max(1);

    let exact_title_or_obj = (!title_norm.is_empty() && work_norm == title_norm)
        || phase
            .objectives
            .iter()
            .any(|o| !o.trim().is_empty() && normalize_structural_text(o) == work_norm);
    if exact_title_or_obj {
        return Some(1000 + overlap * 10);
    }

    // Require genuine domain linkage AND meaningful coverage of proposed_work's domain tokens.
    // Remove the old 1-digit-token loophole so mentioning `e1000` inside an unrelated feature
    // proposal can NEVER auto-authorize the unrelated work!
    let min_overlap =
        if (explicit_phase_supplied && work_tokens.len() <= 2) || work_tokens.len() == 1 {
            1
        } else {
            2
        };
    let min_coverage_pct = if explicit_phase_supplied { 40 } else { 45 };

    if overlap >= min_overlap && coverage_pct >= min_coverage_pct {
        Some(overlap * 20 + coverage_pct)
    } else {
        None
    }
}

fn work_links_to_phase(
    proposed_work: &str,
    phase: &AuthorizedRoadmapPhase,
    explicit_phase_supplied: bool,
) -> bool {
    phase_linkage_score(proposed_work, phase, explicit_phase_supplied).is_some()
}

/// Deterministically checks whether `proposed_work` matches one of the mission's
/// explicitly permitted [`CorrectiveWorkCategory`] entries (R6-03).
fn infer_permitted_corrective_category(
    proposed_work: &str,
    permitted: &[CorrectiveWorkCategory],
    category_hint: Option<ScopeWorkCategory>,
) -> Option<CorrectiveWorkCategory> {
    if permitted.is_empty() {
        return None;
    }
    if let Some(ScopeWorkCategory::CorrectiveWork(cat)) = category_hint {
        return permitted.contains(&cat).then_some(cat);
    }
    let lower = proposed_work.to_ascii_lowercase();
    let candidates: &[(CorrectiveWorkCategory, &[&str])] = &[
        (
            CorrectiveWorkCategory::AuditHardening,
            &[
                "hardening",
                "audit finding",
                "blocking finding",
                "resolve finding",
            ],
        ),
        (
            CorrectiveWorkCategory::VerificationDefects,
            &[
                "failing test",
                "test failure",
                "verification defect",
                "fix verification",
                "fix test",
            ],
        ),
        (
            CorrectiveWorkCategory::BuildAndToolingFixes,
            &[
                "build failure",
                "compile error",
                "compilation error",
                "clippy",
                "lint fix",
                "test harness",
            ],
        ),
        (
            CorrectiveWorkCategory::RegressionFixes,
            &["regression", "fix defect", "bugfix", "bug fix"],
        ),
        (
            CorrectiveWorkCategory::DocumentationAndTests,
            &[
                "unit test",
                "integration test",
                "regression test",
                "update docs",
                "documentation",
            ],
        ),
    ];
    for (cat, kws) in candidates {
        if permitted.contains(cat) && kws.iter().any(|kw| lower.contains(kw)) {
            return Some(*cat);
        }
    }
    None
}

/// Captures the exact on-disk canonical content SHA-256 of every pinned roadmap document
/// at the moment a scope clarification is presented to the user (R8-04).
pub fn snapshot_roadmap_digests(
    workspace_root: &Path,
    record: Option<&MissionAuthorizationRecord>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(rec) = record else {
        return out;
    };
    for doc in &rec.roadmap_documents {
        let digest = match pin_roadmap_document(workspace_root, &doc.path, doc.revision, 0) {
            Ok((pinned, _)) => pinned.authorized_canonical_content_sha256,
            Err(err) => format!("unreadable:{err}"),
        };
        out.insert(doc.path.clone(), digest);
    }
    out
}

/// Deterministically evaluates proposed work against the authoritative mission authorization
/// record and workspace settings.
///
/// Guarantees:
/// - Hard-block boundaries (budget increase, Git permission expansion, cross-repository
///   paths, unauthorized external services, explicit exclusions, previously rejected
///   expansions, tampered roadmap changes) ALWAYS require explicit user authorization.
/// - Roadmap integrity drift is checked BEFORE cached one-off approvals (R6-04).
/// - Authorized roadmap progression & permitted corrective work pass deterministically
///   with ZERO Jev calls and ZERO user prompts.
/// - Genuinely ambiguous work returns `NeedsClassification` so the runtime may optionally
///   request a bounded Jev recommendation (still validated by Rust via
///   [`validate_jev_scope_recommendation`]).
pub fn evaluate_proposed_work(
    workspace_root: &Path,
    settings: &AutoSettings,
    record: Option<&MissionAuthorizationRecord>,
    req: &ScopeEvaluationRequest<'_>,
    now_ms: i64,
) -> ScopeEvaluationOutcome {
    let base_qfp = compute_question_fingerprint(record, req);
    let existing_summary = record.map_or_else(
        || {
            format!(
                "No explicit workspace mission roadmap authorized yet (default policy: {}).",
                settings.mission_scope.policy.title()
            )
        },
        MissionAuthorizationRecord::authorization_summary,
    );

    let make_clarification = |why: String,
                              classification: ScopeClassification,
                              source: &str,
                              drift: Vec<String>|
     -> Box<PendingScopeClarification> {
        let reviewed_roadmap_digests = snapshot_roadmap_digests(workspace_root, record);
        let next_gen = record
            .map(|r| r.pending_clarification_generation.saturating_add(1))
            .unwrap_or(1);
        let auth_rev = record.map_or(0, |r| r.authorization_revision);
        let request_id = format!("scope-req-g{next_gen}-{now_ms}");
        // R8-04 + R10-03: Bind `question_fingerprint` immutably to generation, revision,
        // request_id, case-sensitive proposed work, AND exact reviewed roadmap digests so
        // `--fingerprint` can NEVER transfer across generations or case-variant paths!
        let bound_qfp = compute_clarification_binding_fingerprint(
            &base_qfp,
            &request_id,
            next_gen,
            auth_rev,
            req.proposed_work,
            &reviewed_roadmap_digests,
        );
        let target_title = req.target_phase_id.and_then(|pid| {
            record.and_then(|r| {
                r.approved_phases
                    .iter()
                    .find(|p| p.phase_id.eq_ignore_ascii_case(pid))
                    .map(|p| p.title.clone())
            })
        });
        let available_decisions = match record
            .map(|r| r.on_scope_expansion)
            .unwrap_or(settings.mission_scope.on_scope_expansion)
        {
            ScopeExpansionPolicy::Block => vec![
                ScopeDecisionOption::RejectExpansion,
                ScopeDecisionOption::PauseMission,
            ],
            ScopeExpansionPolicy::AskUser => ScopeDecisionOption::ALL.to_vec(),
        };
        Box::new(PendingScopeClarification {
            request_id,
            question_fingerprint: bound_qfp,
            base_question_fingerprint: base_qfp.clone(),
            proposed_work: req.proposed_work.trim().to_owned(),
            target_phase_id: req.target_phase_id.map(str::to_owned),
            target_phase_title: target_title,
            why_outside_scope: why,
            existing_authorization_summary: existing_summary.clone(),
            consequences_proceed: "Proceeding will execute the proposed work and persist your authorization decision so this question is not asked again.".to_owned(),
            consequences_stop: "Stopping or rejecting keeps the mission strictly within the currently authorized objectives without altering roadmap permissions.".to_owned(),
            classification,
            classification_source: source.to_owned(),
            detected_roadmap_drift: drift,
            reviewed_roadmap_digests,
            available_decisions,
            advisor_consultation_id: req.advisor_consultation_id,
            created_at_ms: now_ms,
        })
    };
    let qfp = base_qfp.clone();

    // 1. Check previously rejected expansion FIRST — never silently bypass a user rejection!
    if let Some(rec) = record
        && let Some(prev_desc) = rec.rejected_expansions.get(&qfp)
    {
        return ScopeEvaluationOutcome::RejectedPreviously {
            question_fingerprint: qfp,
            reason: format!("Proposed work was previously rejected by the user: {prev_desc}"),
        };
    }

    // 2. Hard-block invariants that NEVER pass automatically (regardless of policy or Jev!).
    if req.requests_budget_increase {
        return ScopeEvaluationOutcome::RequiresUserDecision {
            clarification: make_clarification(
                "Proposed work requests increasing the authorized expenditure limit.".to_owned(),
                ScopeClassification::GenuineScopeExpansion,
                "deterministic-rust",
                Vec::new(),
            ),
        };
    }
    if req.requests_git_permission_expansion {
        return ScopeEvaluationOutcome::RequiresUserDecision {
            clarification: make_clarification(
                "Proposed work requests expanding Git publication repository, remote, or branch permissions.".to_owned(),
                ScopeClassification::GenuineScopeExpansion,
                "deterministic-rust",
                Vec::new(),
            ),
        };
    }
    let boundaries: Vec<String> = record
        .map(|r| r.workspace_boundaries.clone())
        .unwrap_or_default();
    let boundary_violations =
        check_workspace_boundaries(workspace_root, &boundaries, req.touched_paths);
    if !boundary_violations.is_empty() {
        return ScopeEvaluationOutcome::RequiresUserDecision {
            clarification: make_clarification(
                format!(
                    "Proposed work touches path(s) outside authorized repository/workspace boundaries: {}",
                    boundary_violations.join(", ")
                ),
                ScopeClassification::GenuineScopeExpansion,
                "deterministic-rust",
                Vec::new(),
            ),
        };
    }
    if !req.external_services_added.is_empty() {
        let unauthorized_services: Vec<&String> = req
            .external_services_added
            .iter()
            .filter(|svc| {
                !record.is_some_and(|r| {
                    r.matches_approved_objective(svc).is_some()
                        || r.match_approved_phase(None, svc).is_some()
                })
            })
            .collect();
        if !unauthorized_services.is_empty() {
            return ScopeEvaluationOutcome::RequiresUserDecision {
                clarification: make_clarification(
                    format!(
                        "Proposed work adds unauthorized external service(s)/dependency(ies): {}",
                        unauthorized_services
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    ScopeClassification::GenuineScopeExpansion,
                    "deterministic-rust",
                    Vec::new(),
                ),
            };
        }
    }

    // Check explicit exclusions (both mission-level and config-level).
    if let Some(rec) = record
        && let Some(excl) = rec.matches_exclusion(req.proposed_work)
    {
        return ScopeEvaluationOutcome::RequiresUserDecision {
            clarification: make_clarification(
                format!("Proposed work matches explicit mission exclusion: {excl:?}."),
                ScopeClassification::GenuineScopeExpansion,
                "deterministic-rust",
                Vec::new(),
            ),
        };
    }
    let work_norm = normalize_structural_text(req.proposed_work);
    for excl in &settings.mission_scope.default_exclusions {
        let excl_norm = normalize_structural_text(excl);
        if !excl_norm.is_empty() && work_norm.contains(&excl_norm) {
            return ScopeEvaluationOutcome::RequiresUserDecision {
                clarification: make_clarification(
                    format!("Proposed work matches configured scope exclusion: {excl:?}."),
                    ScopeClassification::GenuineScopeExpansion,
                    "deterministic-rust",
                    Vec::new(),
                ),
            };
        }
    }

    // 2.5 Check roadmap document tamper/drift BEFORE cached one-off approvals or any
    //     roadmap progression so tampered roadmaps can NEVER pass via stale cache (R6-04)!
    let roadmap_drift = record
        .map(|r| r.collect_roadmap_drift(workspace_root))
        .unwrap_or_default();
    if !roadmap_drift.is_empty() {
        return ScopeEvaluationOutcome::RequiresUserDecision {
            clarification: make_clarification(
                format!(
                    "Pinned roadmap document(s) contain unapproved material changes ({}); roadmap files cannot self-expand authorization.",
                    roadmap_drift.join("; ")
                ),
                ScopeClassification::GenuineScopeExpansion,
                "deterministic-rust",
                roadmap_drift,
            ),
        };
    }

    // 3. Previously explicitly approved one-off action bound to this mission, scope epoch,
    //    exact trimmed proposed work (R11-03), and concrete resource set.
    if let Some(rec) = record
        && let Some(approved_work) = rec.approved_one_off_actions.get(&qfp)
        && approved_work.trim() == req.proposed_work.trim()
    {
        return ScopeEvaluationOutcome::Authorized {
            classification: ScopeClassification::AuthorizedRoadmapProgression,
            matched_phase_id: req.target_phase_id.map(str::to_owned),
            reason: "Explicitly approved by prior user scope decision.".to_owned(),
            source: "user-decision-cache".to_owned(),
        };
    }

    // 4. Explicit hard-expansion work categories (unrelated feature / architecture replacement).
    if matches!(
        req.category_hint,
        Some(ScopeWorkCategory::ArchitectureReplacement | ScopeWorkCategory::UnrelatedFeature)
    ) {
        return ScopeEvaluationOutcome::RequiresUserDecision {
            clarification: make_clarification(
                "Proposed work replaces an established architecture or introduces an unrelated feature outside the authorized roadmap.".to_owned(),
                ScopeClassification::GenuineScopeExpansion,
                "deterministic-rust",
                roadmap_drift,
            ),
        };
    }

    // 5a. R9-02: Validate explicit `target_phase_id` BEFORE ANY permitting classification
    //     (including CorrectiveWork and BoundedImprovement) so an unknown or mismatched
    //     explicit target phase can NEVER fall through to weaker classifiers!
    let explicit_target_supplied = req
        .target_phase_id
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if let Some(rec) = record
        && let Some(pid) = req.target_phase_id.map(str::trim).filter(|s| !s.is_empty())
    {
        let pid_slug = slugify_phase_id(pid);
        let exists = rec.approved_phases.iter().any(|p| {
            p.phase_id.eq_ignore_ascii_case(pid)
                || p.phase_id.eq_ignore_ascii_case(&pid_slug)
                || p.title.eq_ignore_ascii_case(pid)
        });
        if !exists {
            return ScopeEvaluationOutcome::RequiresUserDecision {
                clarification: make_clarification(
                    format!(
                        "Proposed work targets unknown/unapproved phase `{pid}` which is not in the authorized roadmap."
                    ),
                    ScopeClassification::GenuineScopeExpansion,
                    "deterministic-rust",
                    Vec::new(),
                ),
            };
        }
    }

    // 5b. Deterministic authorized categories (ZERO Jev calls needed!).
    //     R6-03 + R7-03 + R8-03 + R9-02: Empty `permitted_corrective_work` on an existing mission
    //     record means ZERO corrective categories are permitted, every clause must link positively
    //     to the authorized mission domain, and explicit `target_phase_id` must ALSO link!
    if let Some(ScopeWorkCategory::CorrectiveWork(cat)) = req.category_hint {
        let target_links = !explicit_target_supplied
            || record.is_none_or(|r| {
                r.match_approved_phase(req.target_phase_id, req.proposed_work)
                    .is_some()
            });
        let clauses_ok = record.is_none_or(|r| r.corrective_work_linked(req.proposed_work));
        let allowed = settings.mission_scope.allow_related_corrective_work
            && record.is_none_or(|r| r.permitted_corrective_work.contains(&cat))
            && target_links
            && clauses_ok;
        if allowed {
            return ScopeEvaluationOutcome::Authorized {
                classification: ScopeClassification::RelatedCorrectiveWork,
                matched_phase_id: record.and_then(|r| r.active_phase_id.clone()),
                reason: format!(
                    "Permitted corrective work ({}) directly supporting the active mission.",
                    cat.title()
                ),
                source: "deterministic-rust".to_owned(),
            };
        }
    }

    if matches!(req.category_hint, Some(ScopeWorkCategory::GitAutomation)) {
        return ScopeEvaluationOutcome::Authorized {
            classification: ScopeClassification::AuthorizedRoadmapProgression,
            matched_phase_id: record.and_then(|r| r.active_phase_id.clone()),
            reason: "Authorized Git automation governed by repository-specific Git gates."
                .to_owned(),
            source: "deterministic-rust".to_owned(),
        };
    }

    // 6. Match against explicitly authorized roadmap phases & objectives.
    if let Some(rec) = record {
        if let Some(phase) = rec.match_approved_phase(req.target_phase_id, req.proposed_work) {
            let is_current_active = rec
                .active_phase_id
                .as_deref()
                .is_some_and(|aid| aid.eq_ignore_ascii_case(&phase.phase_id));
            if is_current_active || rec.policy.allows_automatic_roadmap_progression() {
                return ScopeEvaluationOutcome::Authorized {
                    classification: ScopeClassification::AuthorizedRoadmapProgression,
                    matched_phase_id: Some(phase.phase_id.clone()),
                    reason: format!(
                        "Matches explicitly authorized roadmap phase {:?} (`{}`) under policy `{}`.",
                        phase.title,
                        phase.phase_id,
                        rec.policy.title()
                    ),
                    source: "deterministic-rust".to_owned(),
                };
            }
            // StrictTaskScope trying to move to a DIFFERENT roadmap phase -> escalate cleanly!
            return ScopeEvaluationOutcome::RequiresUserDecision {
                clarification: make_clarification(
                    format!(
                        "Mission policy is `Strict task scope`: advancing to roadmap phase {:?} (`{}`) requires user approval.",
                        phase.title, phase.phase_id
                    ),
                    ScopeClassification::AuthorizedRoadmapProgression,
                    "deterministic-rust",
                    Vec::new(),
                ),
            };
        }

        // R8-03 + R9-02: If the caller explicitly targeted a specific phase and that phase did
        // NOT link to `proposed_work`, DO NOT fall through to weaker objective OR bounded
        // improvement matching!
        if !explicit_target_supplied
            && let Some(obj) = rec.matches_approved_objective(req.proposed_work)
        {
            return ScopeEvaluationOutcome::Authorized {
                classification: ScopeClassification::AuthorizedRoadmapProgression,
                matched_phase_id: rec.active_phase_id.clone(),
                reason: format!("Matches explicitly approved mission objective {obj:?}."),
                source: "deterministic-rust".to_owned(),
            };
        }

        // R39-P0-16 + 2.4.3: Multi-clause mission prompts and multi-line Ralph tasks legitimately
        // span multiple explicitly authorized roadmap phases (e.g. Phase 1 -> Phase 2 -> Phase 3 ->
        // Phase 4) plus brief routine verification/progress notes (`Iteration 1 completed: cargo
        // test (18 passed, 0 failed)`). Under roadmap-progression policies, authorize a
        // multi-clause payload ONLY when EVERY SINGLE clause independently matches an explicitly
        // approved roadmap phase/objective OR is a pure routine verification/progress clause (with
        // at least one positive roadmap match and zero unrecognized tokens/delimiters — zero
        // dropped or unauthorized clauses!).
        if !explicit_target_supplied
            && matches!(
                rec.policy,
                ScopeAutonomyPolicy::ApprovedRoadmapProgression
                    | ScopeAutonomyPolicy::ApprovedRoadmapWithBoundedImprovements
            )
        {
            let clauses = split_expansion_clauses(req.proposed_work);
            if clauses.len() >= 2 {
                let mut mission_short: BTreeSet<String> = BTreeSet::new();
                for obj in &rec.approved_objectives {
                    mission_short.extend(short_domain_tokens(&normalize_structural_text(obj)));
                }
                for phase in &rec.approved_phases {
                    mission_short.extend(short_domain_tokens(&normalize_structural_text(
                        &phase.title,
                    )));
                    for obj in &phase.objectives {
                        mission_short.extend(short_domain_tokens(&normalize_structural_text(obj)));
                    }
                }
                let domain_tokens = rec.authorized_domain_tokens();
                let support_tokens = corrective_support_tokens();
                let mut saw_positive = false;
                let all_ok = clauses.iter().all(|clause| {
                    if rec.match_approved_phase(None, clause).is_some()
                        || rec.matches_approved_objective(clause).is_some()
                    {
                        saw_positive = true;
                        return true;
                    }
                    if extract_parenthetical_fragments(clause).is_err() {
                        return false;
                    }
                    if !clause_primary_object_links(
                        clause,
                        &domain_tokens,
                        &mission_short,
                        Some(&support_tokens),
                    ) {
                        return false;
                    }
                    let ct = significant_tokens(&normalize_structural_text(clause));
                    if ct.is_empty() {
                        return tokenless_clause_is_benign(
                            clause,
                            &ct,
                            &domain_tokens,
                            &mission_short,
                            Some(&support_tokens),
                        );
                    }
                    is_routine_support_clause(clause, &ct, &mission_short)
                });
                if all_ok && saw_positive {
                    let matched_phase_id = clauses
                        .iter()
                        .find_map(|c| {
                            rec.match_approved_phase(None, c)
                                .map(|p| p.phase_id.clone())
                        })
                        .or_else(|| rec.active_phase_id.clone());
                    return ScopeEvaluationOutcome::Authorized {
                        classification: ScopeClassification::AuthorizedRoadmapProgression,
                        matched_phase_id,
                        reason: "Every clause matches an explicitly approved roadmap phase, mission objective, or routine verification progress note.".to_owned(),
                        source: "deterministic-rust".to_owned(),
                    };
                }
            }
        }

        if !explicit_target_supplied
            && matches!(
                req.category_hint,
                Some(ScopeWorkCategory::BoundedImprovement)
            )
            && rec.allows_bounded_improvements(&settings.mission_scope)
            && rec.bounded_improvement_linked(req.proposed_work)
        {
            return ScopeEvaluationOutcome::Authorized {
                classification: ScopeClassification::BoundedDiscretionaryImprovement,
                matched_phase_id: rec.active_phase_id.clone(),
                reason: "Permitted bounded related improvement under approved-roadmap-with-bounded-improvements policy.".to_owned(),
                source: "deterministic-rust".to_owned(),
            };
        }
    }

    // 7. Genuinely ambiguous: allow caller to consult Jev (Rust-validated) or pause safely.
    ScopeEvaluationOutcome::NeedsClassification {
        question_fingerprint: qfp,
        reason: "Proposed work did not deterministically match an explicitly authorized phase, objective, or hard exclusion.".to_owned(),
        detected_roadmap_drift: roadmap_drift,
    }
}

/// Builds a strictly bounded, secret-free Jev [`DecisionRequest`] for classifying
/// genuinely ambiguous scope questions (Section 5).
pub fn build_jev_scope_request(
    settings: &AutoSettings,
    record: Option<&MissionAuthorizationRecord>,
    proposed_work: &str,
    target_phase_id: Option<&str>,
) -> DecisionRequest {
    let phase_summaries: Vec<Value> = record
        .map(|r| {
            r.approved_phases
                .iter()
                .take(16)
                .map(|p| {
                    json!({
                        "phaseId": p.phase_id,
                        "title": p.title,
                        "status": p.status.as_str(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let state = json!({
        "kind": "mission_scope_classification",
        "proposedWork": truncate_chars(proposed_work.trim(), 600),
        "targetPhaseId": target_phase_id.unwrap_or(""),
        "policy": record.map(|r| r.policy.as_str()).unwrap_or(settings.mission_scope.policy.as_str()),
        "allowRelatedCorrectiveWork": settings.mission_scope.allow_related_corrective_work,
        "allowBoundedImprovements": record.map_or(
            settings.mission_scope.allow_bounded_improvements,
            |r| r.allows_bounded_improvements(&settings.mission_scope),
        ),
        "approvedObjectives": record
            .map(|r| r.approved_objectives.iter().take(8).cloned().collect::<Vec<_>>())
            .unwrap_or_default(),
        "approvedPhases": phase_summaries,
        "explicitExclusions": record
            .map(|r| r.explicit_exclusions.iter().take(8).cloned().collect::<Vec<_>>())
            .unwrap_or_default(),
    });

    let mut questions = BTreeMap::new();
    questions.insert(
        "scope_classification".to_owned(),
        Question::choice(
            "Classify the proposed engineering work against the authorized mission scope.",
            vec![
                (
                    "authorized_roadmap_progression".to_owned(),
                    "Directly advances an explicitly approved roadmap phase or approved objective."
                        .to_owned(),
                ),
                (
                    "related_corrective_work".to_owned(),
                    "Corrective fix, verification test, hardening, or documentation required by approved work."
                        .to_owned(),
                ),
                (
                    "bounded_discretionary_improvement".to_owned(),
                    "Small bounded improvement directly supporting an approved phase with no architectural or external expansion."
                        .to_owned(),
                ),
                (
                    "genuine_scope_expansion".to_owned(),
                    "Unrelated feature, architecture change, external dependency, or work outside approved scope."
                        .to_owned(),
                ),
                (
                    "insufficient_evidence".to_owned(),
                    "Cannot reliably classify without user clarification.".to_owned(),
                ),
            ],
        ),
    );
    let mut phase_choices: Vec<(String, String)> = record
        .map(|r| {
            r.approved_phases
                .iter()
                .take(16)
                .map(|p| (p.phase_id.clone(), p.title.clone()))
                .collect()
        })
        .unwrap_or_default();
    phase_choices.push((
        "none".to_owned(),
        "Does not match any explicitly approved roadmap phase.".to_owned(),
    ));
    if phase_choices.len() >= 2 {
        questions.insert(
            "matched_phase_id".to_owned(),
            Question::choice(
                "If this work belongs to an approved roadmap phase, select its exact phaseId; otherwise select `none`.",
                phase_choices,
            ),
        );
    }

    // R7-14: Leave `req.model` empty so `DecisionEngine::evaluate` always uses the
    // EFFECTIVE active DecisionEngine backend's model (preserving failover replacements
    // rather than overriding them with the obsolete primary `settings.decision.model`!).
    DecisionRequest::new(state, questions)
}

/// Parses Jev's structured scope classification response.
pub fn parse_jev_scope_response(resp: &DecisionResponse) -> Option<JevScopeRecommendation> {
    let Answer::Choice {
        choice: raw_cls,
        probabilities,
        confidence,
    } = resp.answers.get("scope_classification")?
    else {
        return None;
    };
    let classification = ScopeClassification::parse(raw_cls)?;
    let matched_phase_id = resp
        .answers
        .get("matched_phase_id")
        .and_then(|a| match a {
            Answer::Choice { choice, .. } => Some(choice.as_str()),
            _ => None,
        })
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
        .map(ToOwned::to_owned);
    let confidence = confidence
        .or_else(|| probabilities.get(raw_cls).copied())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let rationale = format!(
        "Jev classified proposed work as {} ({:.0}%)",
        classification.title(),
        confidence * 100.0
    );
    Some(JevScopeRecommendation {
        classification,
        matched_phase_id,
        confidence,
        rationale,
        provider: resp.provider.clone().unwrap_or_default(),
        model: resp.model.clone(),
    })
}

/// Deterministically validates a Jev scope classification against the authoritative mission
/// authorization record. Jev can NEVER independently expand user authorization (Section 5)!
pub fn validate_jev_scope_recommendation(
    workspace_root: &Path,
    settings: &AutoSettings,
    record: Option<&MissionAuthorizationRecord>,
    req: &ScopeEvaluationRequest<'_>,
    rec: &JevScopeRecommendation,
    now_ms: i64,
) -> ScopeEvaluationOutcome {
    // Re-run deterministic hard-block invariants FIRST so Jev can NEVER override any
    // budget, Git permission, workspace boundary, external service, exclusion, rejection,
    // or roadmap tamper check!
    let base = evaluate_proposed_work(workspace_root, settings, record, req, now_ms);
    match base {
        ScopeEvaluationOutcome::Authorized { .. }
        | ScopeEvaluationOutcome::RejectedPreviously { .. }
        | ScopeEvaluationOutcome::RequiresUserDecision { .. }
        | ScopeEvaluationOutcome::PersistenceError { .. } => base,
        ScopeEvaluationOutcome::NeedsClassification {
            question_fingerprint,
            detected_roadmap_drift,
            ..
        } => {
            let threshold = settings.decision.confidence_threshold.clamp(0.0, 1.0);
            let existing_summary = record.map_or_else(
                || {
                    format!(
                        "No explicit workspace mission roadmap authorized yet (default policy: {}).",
                        settings.mission_scope.policy.title()
                    )
                },
                MissionAuthorizationRecord::authorization_summary,
            );
            let build_pause = |why: String, cls: ScopeClassification| -> ScopeEvaluationOutcome {
                let available_decisions = match record
                    .map(|r| r.on_scope_expansion)
                    .unwrap_or(settings.mission_scope.on_scope_expansion)
                {
                    ScopeExpansionPolicy::Block => vec![
                        ScopeDecisionOption::RejectExpansion,
                        ScopeDecisionOption::PauseMission,
                    ],
                    ScopeExpansionPolicy::AskUser => ScopeDecisionOption::ALL.to_vec(),
                };
                let reviewed_roadmap_digests = snapshot_roadmap_digests(workspace_root, record);
                let next_gen = record
                    .map(|r| r.pending_clarification_generation.saturating_add(1))
                    .unwrap_or(1);
                let auth_rev = record.map_or(0, |r| r.authorization_revision);
                let request_id = format!("scope-req-g{next_gen}-{now_ms}");
                let bound_fp = compute_clarification_binding_fingerprint(
                    &question_fingerprint,
                    &request_id,
                    next_gen,
                    auth_rev,
                    req.proposed_work,
                    &reviewed_roadmap_digests,
                );
                ScopeEvaluationOutcome::RequiresUserDecision {
                    clarification: Box::new(PendingScopeClarification {
                        request_id,
                        question_fingerprint: bound_fp,
                        base_question_fingerprint: question_fingerprint.clone(),
                        proposed_work: req.proposed_work.trim().to_owned(),
                        target_phase_id: rec
                            .matched_phase_id
                            .clone()
                            .or_else(|| req.target_phase_id.map(str::to_owned)),
                        target_phase_title: rec.matched_phase_id.as_deref().and_then(|pid| {
                            record.and_then(|r| {
                                r.approved_phases
                                    .iter()
                                    .find(|p| p.phase_id.eq_ignore_ascii_case(pid))
                                    .map(|p| p.title.clone())
                            })
                        }),
                        why_outside_scope: why,
                        existing_authorization_summary: existing_summary.clone(),
                        consequences_proceed: "Proceeding will execute the proposed work and persist your authorization decision so it is not re-asked.".to_owned(),
                        consequences_stop: "Stopping or rejecting preserves the existing authorized mission boundaries.".to_owned(),
                        classification: cls,
                        classification_source: "jev-validated".to_owned(),
                        detected_roadmap_drift: detected_roadmap_drift.clone(),
                        reviewed_roadmap_digests,
                        available_decisions,
                        advisor_consultation_id: req.advisor_consultation_id,
                        created_at_ms: now_ms,
                    }),
                }
            };

            if !detected_roadmap_drift.is_empty() {
                return build_pause(
                    format!(
                        "Rejected automatic progression because pinned roadmap document(s) have unapproved material additions: {}",
                        detected_roadmap_drift.join("; ")
                    ),
                    ScopeClassification::GenuineScopeExpansion,
                );
            }
            if rec.confidence < threshold {
                return build_pause(
                    format!(
                        "Scope classification confidence ({:.0}%) is below required threshold ({:.0}%): {}",
                        rec.confidence * 100.0,
                        threshold * 100.0,
                        rec.rationale
                    ),
                    ScopeClassification::InsufficientEvidence,
                );
            }

            match rec.classification {
                ScopeClassification::AuthorizedRoadmapProgression => {
                    let Some(auth) = record else {
                        return build_pause(
                            "Jev recommended roadmap progression, but no authoritative mission roadmap is authorized yet (Jev cannot create authorization).".to_owned(),
                            ScopeClassification::GenuineScopeExpansion,
                        );
                    };
                    if !auth.policy.allows_automatic_roadmap_progression() {
                        return build_pause(
                            format!(
                                "Jev classified work as roadmap progression, but mission policy `{}` requires explicit user approval.",
                                auth.policy.title()
                            ),
                            ScopeClassification::AuthorizedRoadmapProgression,
                        );
                    }
                    let Some(pid) = rec.matched_phase_id.as_deref() else {
                        return build_pause(
                            "Jev recommended roadmap progression without identifying an explicitly authorized phase ID (rejected by Rust validator).".to_owned(),
                            ScopeClassification::InsufficientEvidence,
                        );
                    };
                    // R10-02: When the caller explicitly requested a `target_phase_id`, Jev MUST
                    // NEVER substitute a different approved phase!
                    if let Some(req_pid) =
                        req.target_phase_id.map(str::trim).filter(|s| !s.is_empty())
                        && !pid.eq_ignore_ascii_case(req_pid)
                    {
                        return build_pause(
                            format!(
                                "Jev recommended phase `{pid}` which does not match explicitly requested target phase `{req_pid}` (rejected by Rust validator)."
                            ),
                            ScopeClassification::GenuineScopeExpansion,
                        );
                    }
                    let Some(phase) = auth
                        .approved_phases
                        .iter()
                        .find(|p| p.phase_id.eq_ignore_ascii_case(pid))
                    else {
                        return build_pause(
                            format!(
                                "Jev referenced phase `{pid}` which is not in the authoritative approved roadmap phases (rejected by Rust validator)."
                            ),
                            ScopeClassification::GenuineScopeExpansion,
                        );
                    };
                    // R6-03: Independently verify deterministic objective linkage between
                    // `req.proposed_work` and the referenced authorized phase! Jev MUST NOT
                    // authorize unrelated work (e.g. "USB4 audio") simply by naming an
                    // existing approved phase ID (e.g. "phase-2-e1000").
                    let work_tokens =
                        significant_tokens(&normalize_structural_text(req.proposed_work));
                    let mut phase_tokens =
                        significant_tokens(&normalize_structural_text(&phase.title));
                    let mut phase_short =
                        short_domain_tokens(&normalize_structural_text(&phase.title));
                    for obj in &phase.objectives {
                        let norm_obj = normalize_structural_text(obj);
                        phase_tokens.extend(significant_tokens(&norm_obj));
                        phase_short.extend(short_domain_tokens(&norm_obj));
                    }
                    let explicit_req_phase = req
                        .target_phase_id
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty());
                    let allow_multi_phase_span =
                        !explicit_req_phase && auth.policy.allows_automatic_roadmap_progression();
                    let mut all_approved_tokens = phase_tokens.clone();
                    let mut all_approved_short = phase_short.clone();
                    if allow_multi_phase_span {
                        for ap in &auth.approved_phases {
                            let nt = normalize_structural_text(&ap.title);
                            all_approved_tokens.extend(significant_tokens(&nt));
                            all_approved_short.extend(short_domain_tokens(&nt));
                            for obj in &ap.objectives {
                                let no = normalize_structural_text(obj);
                                all_approved_tokens.extend(significant_tokens(&no));
                                all_approved_short.extend(short_domain_tokens(&no));
                            }
                        }
                    }
                    let overlap = work_tokens.intersection(&phase_tokens).count();
                    let span_overlap = work_tokens.intersection(&all_approved_tokens).count();
                    let coverage_pct = if work_tokens.is_empty() {
                        0
                    } else {
                        ((if allow_multi_phase_span {
                            span_overlap
                        } else {
                            overlap
                        }) * 100)
                            / work_tokens.len()
                    };
                    let has_unlinked_clause = {
                        let clauses = split_expansion_clauses(req.proposed_work);
                        let multi = clauses.len() > 1;
                        let mut saw_positive = false;
                        let unlinked = clauses.iter().any(|c| {
                            let links_to_selected =
                                clause_primary_object_links(c, &phase_tokens, &phase_short, None)
                                    && {
                                        let ct = significant_tokens(c);
                                        if ct.is_empty() {
                                            tokenless_clause_is_benign(
                                                c,
                                                &ct,
                                                &phase_tokens,
                                                &phase_short,
                                                None,
                                            )
                                        } else if multi
                                            && is_routine_support_clause(c, &ct, &phase_short)
                                        {
                                            return false;
                                        } else {
                                            clause_links_meaningfully(
                                                c,
                                                &ct,
                                                &phase_tokens,
                                                &phase_short,
                                                40,
                                                multi,
                                            )
                                        }
                                    };
                            if links_to_selected {
                                saw_positive = true;
                                return false;
                            }
                            if allow_multi_phase_span {
                                let ct = significant_tokens(c);
                                let support_tokens = corrective_support_tokens();
                                if multi
                                    && extract_parenthetical_fragments(c).is_ok()
                                    && clause_primary_object_links(
                                        c,
                                        &all_approved_tokens,
                                        &all_approved_short,
                                        Some(&support_tokens),
                                    )
                                    && is_routine_support_clause(c, &ct, &all_approved_short)
                                {
                                    return false;
                                }
                                if auth
                                    .approved_phases
                                    .iter()
                                    .any(|ap| phase_linkage_score(c, ap, false).is_some())
                                {
                                    saw_positive = true;
                                    return false;
                                }
                            }
                            true
                        });
                        unlinked || (multi && !saw_positive)
                    };
                    if overlap == 0 || coverage_pct < 35 || has_unlinked_clause {
                        return build_pause(
                            format!(
                                "Jev mapped proposed work to approved phase {:?} (`{}`), but Rust found no deterministic linkage between the proposed work and that phase's approved objectives (rejected by Rust validator).",
                                phase.title, phase.phase_id
                            ),
                            ScopeClassification::GenuineScopeExpansion,
                        );
                    }
                    ScopeEvaluationOutcome::Authorized {
                        classification: ScopeClassification::AuthorizedRoadmapProgression,
                        matched_phase_id: Some(phase.phase_id.clone()),
                        reason: format!(
                            "Jev classified work under authorized phase {:?} (`{}`) ({:.0}%), validated with deterministic objective linkage against authoritative mission record.",
                            phase.title,
                            phase.phase_id,
                            rec.confidence * 100.0
                        ),
                        source: "jev-validated".to_owned(),
                    }
                }
                ScopeClassification::RelatedCorrectiveWork => {
                    let matched_cat = record.and_then(|r| {
                        if !settings.mission_scope.allow_related_corrective_work {
                            return None;
                        }
                        if !r.corrective_work_linked(req.proposed_work) {
                            return None;
                        }
                        infer_permitted_corrective_category(
                            req.proposed_work,
                            &r.permitted_corrective_work,
                            req.category_hint,
                        )
                    });
                    let Some(cat) = matched_cat else {
                        return build_pause(
                            "Jev classified work as related corrective work, but deterministic validation did not match any pre-authorized corrective category and mission linkage for all requested work.".to_owned(),
                            ScopeClassification::RelatedCorrectiveWork,
                        );
                    };
                    ScopeEvaluationOutcome::Authorized {
                        classification: ScopeClassification::RelatedCorrectiveWork,
                        matched_phase_id: record.and_then(|r| r.active_phase_id.clone()),
                        reason: format!(
                            "Jev classified work as related corrective work ({}, {:.0}%), validated by Rust.",
                            cat.title(),
                            rec.confidence * 100.0
                        ),
                        source: "jev-validated".to_owned(),
                    }
                }
                ScopeClassification::BoundedDiscretionaryImprovement => {
                    let allowed_and_linked = record.is_some_and(|r| {
                        r.allows_bounded_improvements(&settings.mission_scope)
                            && r.bounded_improvement_linked(req.proposed_work)
                            && (r.matches_approved_objective(req.proposed_work).is_some()
                                || r.approved_phases.iter().any(|p| {
                                    let wt = significant_tokens(&normalize_structural_text(
                                        req.proposed_work,
                                    ));
                                    let mut pt =
                                        significant_tokens(&normalize_structural_text(&p.title));
                                    for o in &p.objectives {
                                        pt.extend(significant_tokens(&normalize_structural_text(
                                            o,
                                        )));
                                    }
                                    !wt.is_empty() && wt.intersection(&pt).count() >= 1
                                }))
                    });
                    if !allowed_and_linked {
                        return build_pause(
                            "Jev classified work as a bounded improvement, but current mission policy or objective linkage does not authorize it without explicit user approval.".to_owned(),
                            ScopeClassification::BoundedDiscretionaryImprovement,
                        );
                    }
                    ScopeEvaluationOutcome::Authorized {
                        classification: ScopeClassification::BoundedDiscretionaryImprovement,
                        matched_phase_id: record.and_then(|r| r.active_phase_id.clone()),
                        reason: format!(
                            "Jev classified work as bounded related improvement ({:.0}%), validated under bounded-improvements policy.",
                            rec.confidence * 100.0
                        ),
                        source: "jev-validated".to_owned(),
                    }
                }
                ScopeClassification::GenuineScopeExpansion
                | ScopeClassification::InsufficientEvidence => {
                    build_pause(rec.rationale.clone(), rec.classification)
                }
            }
        }
    }
}

/// Single canonical Markdown section heading normalizer shared by BOTH
/// `split_sentences_and_lines` and `is_boilerplate_or_clean_status_clause` so emphasis,
/// headings, numbering, and colons (`**Verification**:`, `### **4. Verification**:`,
/// `__Verification__:`) NEVER diverge between coalescing and classification (R10-02 Round 15).
fn normalize_markdown_section_heading(raw: &str) -> String {
    let strip_outer = |mut s: &str| -> String {
        loop {
            let next = s
                .trim_start_matches(['#', '*', '_', '-', '+', '>', '`', ' ', '\t'])
                .trim_end_matches(['#', '*', '_', '`', ':', '.', '!', '?', ' ', '\t'])
                .trim();
            if next.len() == s.len() {
                break;
            }
            s = next;
        }
        s.to_ascii_lowercase()
    };
    let pass1 = strip_outer(raw);
    let after_digits = pass1.trim_start_matches(|ch: char| ch.is_ascii_digit());
    let pass2 = if after_digits.len() < pass1.len() {
        after_digits
            .strip_prefix('.')
            .or_else(|| after_digits.strip_prefix(')'))
            .map(str::trim)
            .unwrap_or(pass1.as_str())
    } else {
        pass1.as_str()
    };
    strip_outer(pass2)
}

/// Returns true when a single sentence/clause is purely markdown boilerplate or an
/// explicit "none / no technical issues" clearance (never a technical objection).
fn is_boilerplate_or_clean_status_clause(clause_lower: &str) -> bool {
    let c = clause_lower
        .trim()
        .trim_start_matches(['#', '*', '_', '-', '+', '>', '`', ' ', '\t'])
        .trim_end_matches([':', '.', '!', '?', '*', '_', '`'])
        .trim();
    if c.is_empty() {
        return true;
    }
    let norm_pure = normalize_markdown_section_heading(clause_lower);
    // Pure section labels or status headers from the 6-section advisor format.
    if matches!(
        norm_pure.as_str(),
        "assessment"
            | "identified risks"
            | "risks"
            | "key risks"
            | "recommended approach"
            | "required verification"
            | "verification"
            | "open questions"
            | "recommendation status"
            | "recommendation status: escalate"
            | "escalate"
            | "none"
            | "none of note"
            | "n/a"
            | "na"
            | "no significant risks"
            | "no technical risks"
            | "no risks"
            | "no open questions"
            | "no required verification"
    ) {
        return true;
    }
    // R9-02 + R10-02: Evaluate adverse/negated verification labels BEFORE stripping headings!
    // Distinguish explicitly unnecessary verification (`required verification: none`,
    // `verification: n/a`, `verification: not applicable`, `no verification required`)
    // from adverse missing/unrun verification (`verification: none`, `verification: not run`,
    // `verification: missing`, `verification: skipped`, `verification: failed`).
    let (section_label, stripped) = c
        .split_once(':')
        .and_then(|(lbl, rest)| {
            let norm_lbl = normalize_markdown_section_heading(lbl);
            if matches!(
                norm_lbl.as_str(),
                "assessment"
                    | "identified risks"
                    | "risks"
                    | "recommended approach"
                    | "approach"
                    | "required verification"
                    | "verification"
                    | "open questions"
                    | "questions"
                    | "recommendation status"
                    | "recommendation"
                    | "summary"
                    | "status"
            ) {
                Some((
                    Some(norm_lbl),
                    rest.trim()
                        .trim_start_matches(['*', '_', '`', '>', ' ', '\t'])
                        .trim_end_matches(['*', '_', '`', ':', '.', '!', '?', ' ', '\t'])
                        .trim(),
                ))
            } else {
                None
            }
        })
        .unwrap_or((None, c));
    if section_label.as_deref() == Some("verification") {
        // Explicit "not applicable / no verification required" is distinct from "none / not run".
        if matches!(
            stripped,
            "n/a" | "na" | "not applicable" | "no verification required" | "none required"
        ) {
            return true;
        }
        if stripped.is_empty()
            || matches!(
                stripped,
                "none"
                    | "no"
                    | "none run"
                    | "not run"
                    | "missing"
                    | "skipped"
                    | "pending"
                    | "incomplete"
                    | "failed"
                    | "unverified"
                    | "zero"
            )
        {
            return false;
        }
    }
    if stripped.is_empty()
        || matches!(
            stripped,
            "none"
                | "none of note"
                | "n/a"
                | "na"
                | "not applicable"
                | "escalate"
                | "no significant risks"
                | "no risks"
                | "no required verification"
                | "no verification required"
                | "none required"
        )
    {
        return true;
    }
    // R8-02 + R9-02: NEVER bypass contrastive/causal sub-clauses or contradictory clean-status
    // combinations (e.g. `"Tests pass and 2 blocking findings are open"`!). Split on `, ` /
    // ` and ` / ` with ` and require EVERY single atom to match an EXACT allowlisted clean-status
    // form with explicit zero-count / clean polarity!
    if contains_causal_or_contrastive_connective(stripped) {
        return false;
    }
    if clause_has_non_scope_technical_concern(stripped) {
        return false;
    }
    let mut atoms = vec![stripped.to_owned()];
    for sep in [", and ", " and ", " with ", ", "] {
        let mut next = Vec::new();
        for a in atoms {
            for part in a.split(sep) {
                let t = part.trim().trim_end_matches('.');
                if !t.is_empty() {
                    next.push(t.to_owned());
                }
            }
        }
        atoms = next;
    }
    if atoms.is_empty() {
        return false;
    }
    atoms.iter().all(|atom| is_exact_clean_status_atom(atom))
}

/// R9-02: Strict exact-form recognizer for atomic clean-status assertions (zero bag-of-words
/// loopholes, explicit zero-count / positive-clean polarity only!).
fn is_exact_clean_status_atom(raw: &str) -> bool {
    let norm = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let a = norm
        .strip_prefix("there are ")
        .or_else(|| norm.strip_prefix("there is "))
        .or_else(|| norm.strip_prefix("the "))
        .unwrap_or(norm.as_str())
        .trim();
    if matches!(
        a,
        "zero outstanding audit findings"
            | "0 outstanding audit findings"
            | "no outstanding audit findings"
            | "zero audit findings"
            | "0 audit findings"
            | "no audit findings"
            | "zero blocking findings"
            | "0 blocking findings"
            | "no blocking findings"
            | "zero unresolved blocking findings"
            | "0 unresolved blocking findings"
            | "no unresolved blocking findings"
            | "zero open blocking findings"
            | "0 open blocking findings"
            | "no open blocking findings"
            | "no technical issues"
            | "zero technical issues"
            | "no technical objections"
            | "zero technical objections"
            | "no technical concerns"
            | "zero technical concerns"
            | "no engineering defects"
            | "zero engineering defects"
            | "clean working tree"
            | "working tree is clean"
            | "clean worktree"
            | "worktree is clean"
            | "workspace is clean"
            | "verification passed"
            | "verification succeeded"
            | "verification passed cleanly"
            | "background verification passed"
            | "background verification succeeded"
            | "successful background verification"
            | "tests pass"
            | "tests passed"
            | "all tests pass"
            | "all tests passed"
            | "build passed"
            | "build succeeded"
            | "checks pass"
            | "checks passed"
            | "all checks pass"
            | "all checks passed"
            | "investigation is complete"
            | "investigation completed"
            | "preliminary investigation is complete"
            | "preliminary investigation completed"
            | "preceding phase is complete"
            | "previous phase is complete"
            | "current phase is complete"
    ) {
        return true;
    }
    // Exact numbered phase completion statements: e.g. `"completed phase 1"`, `"finished phase 1"`,
    // `"phase 1 is complete"`, `"executor completed phase 1"`.
    let stripped_exec = a.strip_prefix("executor ").unwrap_or(a);
    if let Some(rest) = stripped_exec
        .strip_prefix("completed phase ")
        .or_else(|| stripped_exec.strip_prefix("finished phase "))
    {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    if let Some(rest) = stripped_exec.strip_prefix("phase ")
        && let Some(num) = rest
            .strip_suffix(" is complete")
            .or_else(|| rest.strip_suffix(" completed"))
    {
        return !num.is_empty() && num.chars().all(|c| c.is_ascii_digit());
    }
    false
}

fn contains_causal_or_contrastive_connective(s: &str) -> bool {
    const SEPS: &[&str] = &[
        " although ",
        " though ",
        " even though ",
        " because ",
        " since ",
        " while ",
        " whereas ",
        " however ",
        " but ",
        " yet ",
        " except ",
        " unless ",
        " despite ",
        " instead ",
        ", causing ",
        ", risking ",
        ", which ",
        " due to ",
    ];
    SEPS.iter().any(|sep| s.contains(sep))
}

fn split_causal_and_contrastive_subclauses(clause_lower: &str) -> Vec<String> {
    const SEPS: &[&str] = &[
        " even though ",
        " although ",
        " though ",
        " because ",
        " since ",
        " while ",
        " whereas ",
        " however ",
        " but ",
        " yet ",
        " except ",
        " unless ",
        " despite ",
        " instead ",
        ", causing ",
        ", risking ",
        ", which ",
        " due to ",
    ];
    let mut parts = vec![clause_lower.trim().to_owned()];
    for sep in SEPS {
        let mut next = Vec::new();
        for p in parts {
            for seg in p.split(sep) {
                let t = seg.trim();
                if !t.is_empty() {
                    next.push(t.to_owned());
                }
            }
        }
        parts = next;
    }
    parts
}

fn clause_has_scope_authorization_signal(clause_lower: &str) -> bool {
    [
        "out of scope",
        "scope expansion",
        "unscheduled work",
        "next roadmap phase",
        "roadmap phase",
        "roadmap progression",
        "mission authorization",
        "mission scope",
        "whether proceeding constitutes",
        "whether proceeding is authorized",
        "authorized scope",
        "confirm scope",
        "scope authorization",
        "scope confirmation",
        "scope boundary",
        "scope decision",
        "terminate the mission with blocked",
        "pause with blocked",
        "explicit user authorization",
        "user confirmation before starting the next",
        "approved roadmap",
    ]
    .iter()
    .any(|kw| clause_lower.contains(kw))
}

fn clause_has_non_scope_technical_concern(clause_lower: &str) -> bool {
    [
        "security",
        "vulnerability",
        "data corruption",
        "corrupt",
        "data loss",
        "drops existing",
        "drop table",
        "drop column",
        "delete rows",
        "deletes rows",
        "memory safety",
        "use-after-free",
        "buffer overflow",
        "undefined behavior",
        "race condition",
        "lock inversion",
        "deadlock",
        "failing test",
        "tests fail",
        "test failed",
        "build failure",
        "compilation error",
        "destructive reset",
        "secret leak",
        "credential leak",
        "regression",
        "architectural conflict",
        "unsupported assumption",
        "breaking change",
        "tenant isolation",
        "privilege escalation",
        "sql injection",
        "xss",
        "csrf",
        "crash",
        "panic",
        "overflow",
        "underflow",
        "null pointer",
        "memory leak",
        "incorrect behavior",
        "missing validation",
        "unvalidated input",
    ]
    .iter()
    .any(|kw| clause_lower.contains(kw))
}

/// Returns true when a Markdown line is a Setext heading underline (`---`, `===`) or
/// horizontal divider rule (`***`, `___`) — including inside nested blockquotes (`> ---`) —
/// that should be skipped when coalescing heading values (R10-02 Round 16/17).
fn is_markdown_setext_or_rule_line(line: &str) -> bool {
    let t = line.trim_start_matches(['>', ' ', '\t']).trim();
    !t.is_empty()
        && (t.chars().all(|c| c == '-' || c == ' ') && t.contains('-')
            || t.chars().all(|c| c == '=' || c == ' ') && t.contains('=')
            || t.chars().all(|c| c == '*' || c == ' ') && t.contains('*')
            || t.chars().all(|c| c == '_' || c == ' ') && t.contains('_'))
}

fn split_sentences_and_lines(text: &str) -> Vec<String> {
    // R10-02 (Round 15/16/17): Preserve multiline verification section context across line
    // boundaries — INCLUDING Markdown blockquotes (`> Verification\n> ---\n> None.`) and Setext
    // underlines (`Verification\n---\nNone.`) — so heading and value are evaluated together BEFORE
    // boilerplate stripping!
    let raw_lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.trim_start_matches(['>', ' ', '\t']).is_empty())
        .collect();
    let mut coalesced: Vec<String> = Vec::with_capacity(raw_lines.len());
    let mut li = 0usize;
    while li < raw_lines.len() {
        let cur = raw_lines[li];
        let norm_heading = normalize_markdown_section_heading(cur);
        let is_verif_heading = matches!(
            norm_heading.as_str(),
            "verification" | "required verification"
        );
        if is_verif_heading {
            let mut val_idx = li + 1;
            while val_idx < raw_lines.len() && is_markdown_setext_or_rule_line(raw_lines[val_idx]) {
                val_idx += 1;
            }
            if val_idx < raw_lines.len() {
                let next_val = raw_lines[val_idx]
                    .trim_start_matches(['-', '*', '+', '>', ' ', '\t'])
                    .trim();
                let next_norm = normalize_markdown_section_heading(next_val);
                let next_is_section = matches!(
                    next_norm.as_str(),
                    "assessment"
                        | "identified risks"
                        | "risks"
                        | "recommended approach"
                        | "approach"
                        | "required verification"
                        | "verification"
                        | "open questions"
                        | "questions"
                        | "recommendation status"
                        | "recommendation"
                        | "summary"
                        | "status"
                );
                if !next_val.is_empty() && !next_is_section {
                    coalesced.push(format!("{norm_heading}: {next_val}"));
                    li = val_idx + 1;
                    continue;
                }
            }
        }
        coalesced.push(cur.to_owned());
        li += 1;
    }

    let mut out = Vec::new();
    for line in &coalesced {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Strip leading markdown list / numbering markers like `1. `, `- `, `* `
        let without_bullet = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
            .unwrap_or(trimmed);
        // Split sentences on `. `, `! `, `? `, or `; ` while keeping section labels intact.
        let mut cur = String::new();
        let chars: Vec<char> = without_bullet.chars().collect();
        for (i, &ch) in chars.iter().enumerate() {
            cur.push(ch);
            let is_boundary = matches!(ch, '.' | '!' | '?' | ';')
                && chars.get(i + 1).is_none_or(|next| next.is_whitespace());
            // Do not split right after a numbered heading prefix like `1. Assessment`
            let is_heading_num = ch == '.'
                && cur.trim().len() <= 3
                && cur
                    .trim()
                    .trim_end_matches('.')
                    .chars()
                    .all(|c| c.is_ascii_digit());
            if is_boundary && !is_heading_num {
                let s = cur.trim().to_owned();
                if !s.is_empty() {
                    out.push(s);
                }
                cur.clear();
            }
        }
        let rem = cur.trim();
        if !rem.is_empty() {
            out.push(rem.to_owned());
        }
    }
    out
}

fn corrective_support_tokens() -> BTreeSet<String> {
    [
        "fix",
        "bug",
        "defect",
        "regression",
        "hardening",
        "audit",
        "finding",
        "test",
        "tests",
        "unit",
        "integration",
        "verification",
        "diagnostic",
        "alignment",
        "build",
        "compile",
        "compilation",
        "lint",
        "clippy",
        "harness",
        "docs",
        "documentation",
        "readme",
        "warning",
        "warnings",
        "error",
        "errors",
        "failing",
        "failure",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn clause_is_pure_phase_progression_context(
    clause_lower: &str,
    allowed_phase_tokens: &BTreeSet<String>,
) -> bool {
    if allowed_phase_tokens.is_empty()
        || contains_causal_or_contrastive_connective(clause_lower)
        || clause_has_non_scope_technical_concern(clause_lower)
    {
        return false;
    }
    // R9-02: Require an EXPLICIT complete phase-transition action phrase (NEVER weak bare
    // words like `"phase "` or `"roadmap"` or `"milestone"`!).
    let has_progression_verb = [
        "completed phase ",
        "finished phase ",
        "proposes advancing to ",
        "proposes moving to ",
        "proposes starting ",
        "advancing to phase ",
        "advance to phase ",
        "proceeding to phase ",
        "moving to phase ",
        "ready to advance to ",
        "ready to proceed to ",
    ]
    .iter()
    .any(|kw| clause_lower.contains(kw));
    if !has_progression_verb {
        return false;
    }
    let mut saw_phase_token = false;
    for raw_word in clause_lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '\'')
        .filter(|w| !w.is_empty())
    {
        let w = raw_word.trim_matches('\'');
        if w.len() < 3 || w.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if allowed_phase_tokens.contains(w) {
            saw_phase_token = true;
            continue;
        }
        let is_progression_vocab = matches!(
            w,
            "the"
                | "and"
                | "for"
                | "with"
                | "from"
                | "into"
                | "that"
                | "this"
                | "these"
                | "those"
                | "are"
                | "was"
                | "were"
                | "has"
                | "have"
                | "had"
                | "now"
                | "ready"
                | "executor"
                | "advisor"
                | "ralph"
                | "iteration"
                | "iterations"
                | "mission"
                | "roadmap"
                | "phase"
                | "phases"
                | "stage"
                | "step"
                | "milestone"
                | "objective"
                | "objectives"
                | "task"
                | "tasks"
                | "work"
                | "next"
                | "previous"
                | "preceding"
                | "prior"
                | "current"
                | "completed"
                | "complete"
                | "completing"
                | "finished"
                | "proposes"
                | "proposed"
                | "proposal"
                | "advancing"
                | "advance"
                | "proceeding"
                | "proceed"
                | "moving"
                | "move"
                | "starting"
                | "start"
                | "beginning"
                | "begin"
                | "continuing"
                | "continue"
                | "transition"
                | "transitioning"
                | "preliminary"
                | "investigation"
                | "implementation"
                | "scope"
                | "authorized"
                | "authorization"
        );
        if !is_progression_vocab {
            return false;
        }
    }
    saw_phase_token
}

/// R7-02 + R8-02: Strict positive residual-word validator for scope-authorization clauses.
///
/// Every substantive word in a candidate scope-authorization clause MUST belong to the
/// closed scope/authorization/phase-progression vocabulary (no unknown residual technical
/// words like `"migration erases customer records"` or `"worker lock order inverts"`!).
fn clause_is_exclusively_scope_authorization(
    clause_lower: &str,
    allowed_phase_tokens: &BTreeSet<String>,
) -> bool {
    if !clause_has_scope_authorization_signal(clause_lower) {
        return false;
    }
    if clause_has_non_scope_technical_concern(clause_lower) {
        return false;
    }
    // R10-02: Reject adverse verification/test/build/audit polarity BEFORE generic vocabulary
    // admission (e.g. `"Confirm scope and verification is blocked."`, `"checks failed"`, etc.)!
    let has_word = |haystack: &str, needle: &str| {
        haystack
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .any(|w| w == needle)
    };
    let mentions_verif = [
        "verification",
        "check",
        "checks",
        "test",
        "tests",
        "build",
        "audit",
    ]
    .iter()
    .any(|tok| has_word(clause_lower, tok));
    let has_adverse_verif = [
        "no",
        "none",
        "zero",
        "absent",
        "skipped",
        "skip",
        "untested",
        "insufficient",
        "dirty",
        "needed",
        "required",
        "blocked",
        "blocking",
        "block",
        "failed",
        "failing",
        "fail",
        "broken",
        "incomplete",
        "missing",
        "pending",
        "stale",
        "unverified",
        "unclean",
        "error",
        "errors",
        "unable",
        "cannot",
        "cant",
        "can't",
        "open",
        "unresolved",
        "not",
        "never",
        "without",
        "isn't",
        "isnt",
        "aren't",
        "arent",
        "wasn't",
        "wasnt",
        "weren't",
        "werent",
        "hasn't",
        "hasnt",
        "haven't",
        "havent",
        "lack",
        "lacks",
        "lacking",
    ]
    .iter()
    .any(|tok| has_word(clause_lower, tok));
    if mentions_verif && has_adverse_verif {
        return false;
    }
    // R10-02: Also reject negated cleanliness/readiness predicates even without the literal
    // word "verification" (e.g. `"Confirm scope, tree is not clean"`, `"Confirm scope, no tests"`).
    let mentions_clean_state = [
        "clean",
        "passing",
        "passed",
        "verified",
        "green",
        "healthy",
        "ready",
        "complete",
        "completed",
    ]
    .iter()
    .any(|tok| has_word(clause_lower, tok));
    let has_negation = [
        "no",
        "none",
        "zero",
        "dirty",
        "not",
        "never",
        "without",
        "isn't",
        "isnt",
        "aren't",
        "arent",
        "wasn't",
        "wasnt",
        "weren't",
        "werent",
        "hasn't",
        "hasnt",
        "haven't",
        "havent",
        "cannot",
        "cant",
        "can't",
        "unclean",
        "unverified",
        "incomplete",
        "absent",
        "missing",
    ]
    .iter()
    .any(|tok| has_word(clause_lower, tok));
    if mentions_clean_state && has_negation {
        return false;
    }
    // Split on causal/contrastive/conjunctive predicate connectives so `"Confirm scope because
    // this migration erases customer records"` OR `"Confirm scope and verification is blocked"`
    // NEVER collapses into one passing clause!
    for sep in [
        " because ",
        " since ",
        " although ",
        " though ",
        " while ",
        " whereas ",
        " however ",
        " but ",
        " except ",
        " yet ",
        ", causing ",
        ", risking ",
        ", which ",
        " due to ",
    ] {
        if let Some((left, right)) = clause_lower.split_once(sep) {
            return clause_is_exclusively_scope_authorization(left.trim(), allowed_phase_tokens)
                && (is_boilerplate_or_clean_status_clause(right.trim())
                    || clause_is_pure_phase_progression_context(
                        right.trim(),
                        allowed_phase_tokens,
                    )
                    || clause_is_exclusively_scope_authorization(
                        right.trim(),
                        allowed_phase_tokens,
                    ));
        }
    }
    // R10-02: Also split `" and "` or `", "` when the right side carries an independent finite
    // verb predicate (`is`, `are`, `was`, `were`, `has`, `have`, `failed`, `blocked`, `cannot`)!
    for sep in [" and ", ", "] {
        if let Some((left, right)) = clause_lower.split_once(sep) {
            let right_has_predicate = [
                " is ",
                " are ",
                " was ",
                " were ",
                " has ",
                " have ",
                " cannot ",
                " failed",
                " blocked",
                " remains ",
                " remain ",
            ]
            .iter()
            .any(|p| right.contains(p));
            if right_has_predicate {
                return clause_is_exclusively_scope_authorization(
                    left.trim(),
                    allowed_phase_tokens,
                ) && (is_boilerplate_or_clean_status_clause(right.trim())
                    || clause_is_pure_phase_progression_context(
                        right.trim(),
                        allowed_phase_tokens,
                    )
                    || clause_is_exclusively_scope_authorization(
                        right.trim(),
                        allowed_phase_tokens,
                    ));
            }
        }
    }
    // Positive closed-vocabulary check: EVERY substantive token (>= 3 chars) outside
    // standard function/glue words MUST be in the scope/mission/roadmap/authorization vocabulary
    // (or the explicitly authorized roadmap phase titles). Any >= 1 unknown residual content word
    // fails closed to PreserveTechnicalObjection!
    let mut unknown_words = 0usize;
    for raw_word in clause_lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '\'')
        .filter(|w| !w.is_empty())
    {
        let w = raw_word.trim_matches('\'');
        if w.len() < 3 || w.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if allowed_phase_tokens.contains(w) {
            continue;
        }
        let is_glue_or_scope = matches!(
            w,
            // English glue / modal / question words
            "the" | "and" | "for" | "with" | "from" | "into" | "that" | "this" | "these"
                | "those" | "are" | "was" | "were" | "has" | "have" | "had" | "not" | "nor"
                | "can" | "may" | "might" | "must" | "should" | "would" | "could" | "will"
                | "does" | "did" | "been" | "being" | "before" | "after" | "under" | "within"
                | "without" | "whether" | "rather" | "than" | "about" | "over" | "out" | "off"
                | "all" | "any" | "each" | "only" | "already" | "still" | "now" | "here"
                | "there" | "their" | "its" | "our" | "your" | "user" | "human" | "operator"
                | "please" | "need" | "needs" | "needed" | "require" | "requires" | "required"
                | "unclear" | "uncertain" | "unsure" | "unknown" | "confirm" | "confirmed"
                | "confirmation" | "clarify" | "clarification" | "decide" | "decision"
                | "approve" | "approved" | "approval" | "authorize" | "authorized"
                | "authorization" | "unapproved" | "unauthorized" | "explicit" | "explicitly"
                | "permit" | "permitted" | "permission" | "policy" | "governed"
                // Mission / roadmap / phase / scope / workflow vocabulary
                | "scope" | "mission" | "roadmap" | "phase" | "phases" | "stage" | "step"
                | "milestone" | "objective" | "objectives" | "task" | "tasks" | "plan"
                | "planned" | "scheduled" | "unscheduled" | "work" | "item" | "items"
                | "next" | "previous" | "preceding" | "prior" | "current" | "existing"
                | "new" | "additional" | "extra" | "outside" | "beyond" | "boundary"
                | "boundaries" | "expansion" | "expand" | "expanding" | "progression"
                | "progress" | "progressing" | "advance" | "advancing" | "proceed"
                | "proceeding" | "continue" | "continuing" | "continuation" | "start"
                | "starting" | "begin" | "beginning" | "move" | "moving" | "transition"
                | "transitioning" | "complete" | "completed" | "completing" | "finished"
                | "stop" | "stopping" | "pause" | "paused" | "pausing" | "block" | "blocked"
                | "terminate" | "terminating" | "halt" | "halted" | "escalate" | "escalated"
                | "escalation" | "constitute" | "constitutes" | "legitimate" | "genuine"
                | "material" | "reason" | "executor" | "advisor" | "ralph" | "iteration"
                | "iterations" | "proposed" | "proposes" | "proposal" | "action"
                | "risk" | "risks" | "question" | "questions" | "status" | "recommendation"
                | "assessment" | "approach" | "none" | "zero" | "clean"
                | "unrelated" | "feature" | "features" | "separate" | "another"
        );
        if !is_glue_or_scope {
            unknown_words += 1;
            if unknown_words >= 1 {
                return false;
            }
        }
    }
    true
}

/// Strictly determines whether an advisor `escalate` verdict is EXCLUSIVELY a scope /
/// roadmap-authorization question rather than a technical, architectural, data-integrity,
/// verification, or security objection (Section 6, R6-02, R7-02, R8-02).
pub fn is_pure_scope_authorization_escalation(
    summary: &str,
    advice_text: &str,
    risks: &[String],
) -> bool {
    is_pure_scope_authorization_escalation_for_mission(summary, advice_text, risks, None)
}

/// Mission-aware strict scope-escalation classifier (R8-02):
/// Identical strict causal/contrastive splitting & closed-vocabulary enforcement as
/// [`is_pure_scope_authorization_escalation`], while also permitting pure phase-progression
/// context sentences that reference ONLY the mission's authorized roadmap phase titles
/// (e.g. `"The executor completed Phase 1 and proposes advancing to Phase 2 native e1000
/// networking."`) when accompanied by an explicit pure scope-authorization question and
/// ZERO technical concerns or unmatched residual words.
pub fn is_pure_scope_authorization_escalation_for_mission(
    summary: &str,
    advice_text: &str,
    risks: &[String],
    mission: Option<&MissionAuthorizationRecord>,
) -> bool {
    let mut allowed_phase_tokens = BTreeSet::new();
    if let Some(m) = mission {
        for phase in &m.approved_phases {
            for raw in normalize_structural_text(&phase.title).split_whitespace() {
                if raw.len() >= 3 && !raw.chars().all(|c| c.is_ascii_digit()) {
                    allowed_phase_tokens.insert(raw.to_owned());
                }
            }
        }
    }
    let mut saw_scope_signal = false;

    // 1. Every risk item MUST be empty/boilerplate OR exclusively scope-authorization text
    //    across EVERY causal/contrastive sub-clause with ZERO unmatched residual technical words
    //    and WITHOUT admitting phase-title tokens into risks (R7-02, R8-02, R9-02)!
    let empty_phase_tokens = BTreeSet::new();
    for risk in risks {
        for clause in split_sentences_and_lines(risk) {
            let lower = clause.to_ascii_lowercase();
            for sub in split_causal_and_contrastive_subclauses(&lower) {
                if is_boilerplate_or_clean_status_clause(&sub) {
                    continue;
                }
                if clause_is_exclusively_scope_authorization(&sub, &empty_phase_tokens) {
                    saw_scope_signal = true;
                } else {
                    return false;
                }
            }
        }
    }

    // 2. Every substantive sentence and causal/contrastive sub-clause in `summary` and
    //    `advice_text` MUST be positively classified as strict boilerplate/clean-status,
    //    pure authorized-phase progression context, or exclusively scope-authorization text
    //    (R7-02, R8-02)!
    for block in [summary, advice_text] {
        for clause in split_sentences_and_lines(block) {
            let lower = clause.to_ascii_lowercase();
            for sub in split_causal_and_contrastive_subclauses(&lower) {
                if is_boilerplate_or_clean_status_clause(&sub)
                    || clause_is_pure_phase_progression_context(&sub, &allowed_phase_tokens)
                {
                    continue;
                }
                if clause_is_exclusively_scope_authorization(&sub, &allowed_phase_tokens) {
                    saw_scope_signal = true;
                } else {
                    // Unknown / non-scope residual content (e.g. "Tests pass although this
                    // migration erases customer records.") -> FAIL CLOSED!
                    return false;
                }
            }
        }
    }

    saw_scope_signal
}

/// Formats an actionable user prompt for a pending scope clarification (Section 8).
pub fn format_pending_clarification_for_user(pending: &PendingScopeClarification) -> String {
    let mut lines = vec![
        "Mission Scope Decision Required".to_owned(),
        format!("  Proposed work: {}", pending.proposed_work),
        format!(
            "  Why clarification is needed: {}",
            pending.why_outside_scope
        ),
        format!(
            "  Existing authorization: {}",
            pending.existing_authorization_summary
        ),
        format!("  If you proceed: {}", pending.consequences_proceed),
        format!("  If you stop/reject: {}", pending.consequences_stop),
    ];
    if !pending.detected_roadmap_drift.is_empty() {
        lines.push(format!(
            "  Detected roadmap drift: {}",
            pending.detected_roadmap_drift.join("; ")
        ));
    }
    lines.push("  Available decisions:".to_owned());
    for opt in &pending.available_decisions {
        let cmd = match opt {
            ScopeDecisionOption::ApproveActionOnly => "/scope approve-action",
            ScopeDecisionOption::ApproveRoadmapPhase => "/scope approve-phase",
            ScopeDecisionOption::ApproveExistingRoadmapProgression => "/scope approve-roadmap",
            ScopeDecisionOption::RejectExpansion => "/scope reject",
            ScopeDecisionOption::PauseMission => "/scope pause",
        };
        lines.push(format!(
            "    - {}  ({} --request-id {})",
            opt.title(),
            cmd,
            pending.request_id
        ));
    }
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Internal Utilities
// ---------------------------------------------------------------------------

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_digest(&hasher.finalize())
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

fn dedup_preserve_order(items: &mut Vec<String>) {
    let mut seen = BTreeSet::new();
    items.retain(|item| seen.insert(item.to_ascii_lowercase()));
}

/// Shared generic action verb vocabulary used by BOTH `split_expansion_clauses` and
/// `significant_tokens` so clause splitting and stop-word filtering never disagree (R10-02).
const SHARED_ACTION_VERBS: &[&str] = &[
    "add",
    "added",
    "adding",
    "analyze",
    "analyzed",
    "analyzing",
    "audit",
    "audited",
    "auditing",
    "build",
    "built",
    "building",
    "change",
    "changed",
    "changing",
    "check",
    "checked",
    "checking",
    "clean",
    "cleaned",
    "cleaning",
    "cleanup",
    "complete",
    "completed",
    "completing",
    "configure",
    "configured",
    "configuring",
    "convert",
    "converted",
    "converting",
    "create",
    "created",
    "creating",
    "delete",
    "deleted",
    "deleting",
    "deliver",
    "delivered",
    "delivering",
    "deploy",
    "deployed",
    "deploying",
    "design",
    "designed",
    "designing",
    "develop",
    "developed",
    "developing",
    "document",
    "documented",
    "documenting",
    "enable",
    "enabled",
    "enabling",
    "ensure",
    "ensured",
    "ensuring",
    "execute",
    "executed",
    "executing",
    "expose",
    "exposed",
    "exposing",
    "extend",
    "extended",
    "extending",
    "extract",
    "extracted",
    "extracting",
    "finish",
    "finished",
    "finishing",
    "fix",
    "fixed",
    "fixing",
    "handle",
    "handled",
    "handling",
    "implement",
    "implemented",
    "implementing",
    "install",
    "installed",
    "installing",
    "integrate",
    "integrated",
    "integrating",
    "introduce",
    "introduced",
    "introducing",
    "investigate",
    "investigated",
    "investigating",
    "launch",
    "launched",
    "launching",
    "make",
    "made",
    "making",
    "merge",
    "merged",
    "merging",
    "migrate",
    "migrated",
    "migrating",
    "mine",
    "mined",
    "mining",
    "modify",
    "modified",
    "modifying",
    "move",
    "moved",
    "moving",
    "optimize",
    "optimized",
    "optimizing",
    "perform",
    "performed",
    "performing",
    "port",
    "ported",
    "porting",
    "prepare",
    "prepared",
    "preparing",
    "provide",
    "provided",
    "providing",
    "provision",
    "provisioned",
    "provisioning",
    "publish",
    "published",
    "publishing",
    "refactor",
    "refactored",
    "refactoring",
    "remove",
    "removed",
    "removing",
    "replace",
    "replaced",
    "replacing",
    "review",
    "reviewed",
    "reviewing",
    "rewrite",
    "rewritten",
    "rewriting",
    "run",
    "running",
    "set",
    "setting",
    "setup",
    "ship",
    "shipped",
    "shipping",
    "split",
    "splitting",
    "start",
    "started",
    "starting",
    "support",
    "supported",
    "supporting",
    "switch",
    "switched",
    "switching",
    "update",
    "updated",
    "updating",
    "upgrade",
    "upgraded",
    "upgrading",
    "upload",
    "uploaded",
    "uploading",
    "verify",
    "verified",
    "verifying",
    "wire",
    "wired",
    "wiring",
    "write",
    "written",
    "writing",
];

/// Additional imperative action verbs recognized for clause splitting (e.g., `"and test payroll"`)
/// WITHOUT stripping them from `significant_tokens` (so routine test/doc clauses keep their tokens;
/// R10-02 Round 15).
const EXTRA_CLAUSE_SPLIT_VERBS: &[&str] = &[
    "allocate",
    "allocated",
    "archive",
    "archived",
    "attach",
    "attached",
    "backup",
    "benchmark",
    "benchmarked",
    "benchmarking",
    "bind",
    "bootstrap",
    "cache",
    "cached",
    "clone",
    "cloned",
    "compile",
    "compiled",
    "compiling",
    "connect",
    "connected",
    "copy",
    "copied",
    "debug",
    "debugged",
    "debugging",
    "decode",
    "decoded",
    "decrypt",
    "decrypted",
    "disable",
    "disabled",
    "download",
    "downloaded",
    "encode",
    "encoded",
    "encrypt",
    "encrypted",
    "export",
    "exported",
    "exporting",
    "fetch",
    "fetched",
    "filter",
    "filtered",
    "format",
    "formatted",
    "formatting",
    "free",
    "host",
    "import",
    "imported",
    "importing",
    "index",
    "indexed",
    "init",
    "initialize",
    "initialized",
    "inspect",
    "inspected",
    "inspecting",
    "lint",
    "linted",
    "linting",
    "load",
    "loaded",
    "monitor",
    "monitored",
    "mount",
    "mounted",
    "package",
    "packaged",
    "parse",
    "parsed",
    "patch",
    "patched",
    "patching",
    "profile",
    "profiled",
    "profiling",
    "prove",
    "proved",
    "proxy",
    "pull",
    "pulled",
    "push",
    "pushed",
    "query",
    "queried",
    "read",
    "receive",
    "received",
    "register",
    "registered",
    "release",
    "released",
    "rename",
    "renamed",
    "render",
    "rendered",
    "reproduce",
    "reproduced",
    "restore",
    "restored",
    "route",
    "save",
    "saved",
    "scaffold",
    "scan",
    "scanned",
    "scanning",
    "schedule",
    "scheduled",
    "search",
    "searched",
    "send",
    "sent",
    "serve",
    "sort",
    "sorted",
    "store",
    "stored",
    "submit",
    "submitted",
    "sync",
    "synced",
    "syncing",
    "test",
    "tested",
    "testing",
    "toggle",
    "track",
    "tracked",
    "validate",
    "validated",
    "validating",
];

fn is_clause_action_verb(word: &str) -> bool {
    SHARED_ACTION_VERBS.contains(&word) || EXTRA_CLAUSE_SPLIT_VERBS.contains(&word)
}

const SHORT_FUNCTION_WORDS: &[&str] = &[
    "an", "as", "at", "be", "by", "do", "go", "if", "in", "is", "it", "my", "no", "of", "on", "or",
    "so", "to", "up", "us", "we",
];

/// Extracts 2-character domain acronyms/identifiers (e.g. `rx`, `tx`, `ai`, `ui`, `io`, `db`)
/// excluding ordinary English 2-letter function words, pure 2-digit numbers (like `"10"`), and
/// 2-letter filename extensions preceded by `.` (like `roadmap.md`, `lib.rs`, `test.py`, `run.sh`)
/// (R10-02 Round 15/17 + 2.4.3).
fn short_domain_tokens(norm_text: &str) -> BTreeSet<String> {
    const FILE_EXT_2CHAR: &[&str] = &[
        "md", "rs", "py", "sh", "ts", "js", "go", "cc", "hh", "rb", "ex", "kt", "pl",
    ];
    let mut out = BTreeSet::new();
    let bytes = norm_text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let tok = &norm_text[start..i];
        if tok.len() == 2
            && !SHORT_FUNCTION_WORDS.contains(&tok)
            && tok.chars().any(|c| c.is_ascii_alphabetic())
        {
            let preceded_by_filename_dot = start >= 2
                && bytes[start - 1] == b'.'
                && (bytes[start - 2].is_ascii_alphanumeric()
                    || matches!(bytes[start - 2], b'_' | b'-'));
            if preceded_by_filename_dot && FILE_EXT_2CHAR.contains(&tok) {
                continue;
            }
            out.insert(tok.to_owned());
        }
    }
    out
}

/// Returns true when `clause` mentions a 2-character domain subject (e.g. `"AI"`, `"UI"`)
/// that does NOT appear in the authorized phase/mission domain (R10-02 Round 15).
fn clause_has_unrecognized_short_subject(clause: &str, allowed_short: &BTreeSet<String>) -> bool {
    short_domain_tokens(&normalize_structural_text(clause))
        .iter()
        .any(|tok| !allowed_short.contains(tok))
}

/// Returns true when a split clause carries an independent action verb OR unrecognized
/// 2-char domain subject while producing ZERO `>= 3` significant tokens (e.g. `"add AI"`,
/// `"build UI"`, `"AI"`), so multi-clause authorization fails closed (R10-02 Round 15).
fn clause_has_action_or_short_subject_without_tokens(
    clause: &str,
    ct: &BTreeSet<String>,
    allowed_short: &BTreeSet<String>,
) -> bool {
    if !ct.is_empty() {
        return false;
    }
    clause_has_unrecognized_short_subject(clause, allowed_short)
        || clause
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-')
            .filter(|w| !w.is_empty())
            .any(is_clause_action_verb)
}

/// R32-P0-01: Validates a structural clause that yielded ZERO `>= 3` significant tokens
/// (e.g. `"($$$)"`, `"$$$"`, `"X"`, `"add AI"` vs benign `"phase 2"` / `"please"`). Fails
/// closed on unrecognized symbols, unrecognized 1- or 2-character subjects, bare action verbs,
/// or clauses with zero recognized benign words.
fn tokenless_clause_is_benign(
    clause: &str,
    ct: &BTreeSet<String>,
    target_tokens: &BTreeSet<String>,
    allowed_short: &BTreeSet<String>,
    extra_support: Option<&BTreeSet<String>>,
) -> bool {
    if !ct.is_empty() {
        return true;
    }
    if clause_has_action_or_short_subject_without_tokens(clause, ct, allowed_short) {
        return false;
    }
    let has_unrecognized_symbol = clause.chars().any(|c| {
        !c.is_alphanumeric()
            && !c.is_whitespace()
            && !matches!(
                c,
                '-' | '_'
                    | '/'
                    | ':'
                    | '.'
                    | '+'
                    | ','
                    | ';'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '\''
                    | '"'
                    | '!'
                    | '?'
                    | '&'
            )
    });
    if has_unrecognized_symbol {
        return false;
    }
    let norm = normalize_structural_text(clause);
    const FILE_EXT_2CHAR: &[&str] = &[
        "md", "rs", "py", "sh", "ts", "js", "go", "cc", "hh", "rb", "ex", "kt", "pl",
    ];
    let bytes = norm.as_bytes();
    let mut words: Vec<(usize, &str)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(ch) = norm[i..].chars().next() else {
            break;
        };
        if !ch.is_alphanumeric() {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        while i < bytes.len() {
            let Some(c2) = norm[i..].chars().next() else {
                break;
            };
            if !c2.is_alphanumeric() {
                break;
            }
            i += c2.len_utf8();
        }
        words.push((start, &norm[start..i]));
    }
    if words.is_empty() {
        return false;
    }
    words.iter().all(|&(start, w)| {
        if w.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
        if w.len() == 2
            && start >= 2
            && bytes[start - 1] == b'.'
            && (bytes[start - 2].is_ascii_alphanumeric() || matches!(bytes[start - 2], b'_' | b'-'))
            && FILE_EXT_2CHAR.contains(&w)
        {
            return true;
        }
        if w.chars().count() == 1 && w.chars().any(char::is_alphabetic) {
            return w == "a" || w == "i" || target_tokens.contains(w) || allowed_short.contains(w);
        }
        SCOPE_STOP_WORDS.contains(&w)
            || SHORT_FUNCTION_WORDS.contains(&w)
            || ROUTINE_SUPPORT_TOKENS.contains(&w)
            || target_tokens.contains(w)
            || allowed_short.contains(w)
            || extra_support.is_some_and(|s| s.contains(w))
    })
}

const SCOPE_STOP_WORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "into", "that", "this", "phase", "step", "task", "work",
    "plan", "mission", "roadmap", "using", "next", "new", "initial", "please", "also", "then",
    "per", "through", "via",
];

fn significant_tokens(norm_text: &str) -> BTreeSet<String> {
    norm_text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| {
            let is_non_ascii = !tok.is_ascii();
            let enough_len = if is_non_ascii {
                !tok.is_empty()
            } else {
                tok.len() >= 3
            };
            enough_len && !SCOPE_STOP_WORDS.contains(tok) && !SHARED_ACTION_VERBS.contains(tok)
        })
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ws(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "goshcoder-mscope-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roadmap_integrity_distinguishes_progress_checkboxes_from_material_additions() {
        let ws = temp_ws("roadmap-integrity");
        let rm = ws.join("ROADMAP.md");
        fs::write(
            &rm,
            "# GoshDOS Roadmap\n\n\
             ## Phase 1: PCI Bus Enumeration\n\
             - [ ] Scan PCI configuration space\n\
             - [ ] Expose BAR0 registers\n\n\
             ## Phase 2: Native e1000 Networking\n\
             - [ ] Implement e1000 RX/TX descriptor rings\n\
             - [ ] Add QEMU e1000 loopback verification\n\n\
             ## Notes\n\
             - Initial draft\n",
        )
        .unwrap();

        let (doc, phases) = pin_roadmap_document(&ws, "ROADMAP.md", 1, 1000).unwrap();
        assert_eq!(phases.len(), 2);
        assert_eq!(
            verify_roadmap_integrity(&ws, &doc),
            RoadmapIntegrity::Unchanged
        );

        // Progress-only update: ticking checkboxes, appending "(done)"/"(verified)"!
        fs::write(
            &rm,
            "# GoshDOS Roadmap\n\n\
             ## Phase 1: PCI Bus Enumeration (done)\n\
             - [x] Scan PCI configuration space\n\
             - [x] Expose BAR0 registers (verified)\n\n\
             ## Phase 2: Native e1000 Networking\n\
             - [ ] Implement e1000 RX/TX descriptor rings\n\
             - [ ] Add QEMU e1000 loopback verification\n\n\
             ## Notes\n\
             - Initial draft\n",
        )
        .unwrap();
        assert_eq!(
            verify_roadmap_integrity(&ws, &doc),
            RoadmapIntegrity::ProgressUpdateOnly
        );

        // Unauthorized prose addition or note injection MUST trigger MaterialExpansionDetected (R6-04)!
        fs::write(
            &rm,
            "# GoshDOS Roadmap\n\n\
             ## Phase 1: PCI Bus Enumeration (done)\n\
             - [x] Scan PCI configuration space\n\
             - [x] Expose BAR0 registers (verified)\n\n\
             ## Phase 2: Native e1000 Networking\n\
             Also implement a cloud telemetry daemon.\n\
             - [ ] Implement e1000 RX/TX descriptor rings\n\
             - [ ] Add QEMU e1000 loopback verification\n\n\
             ## Notes\n\
             - Initial draft\n",
        )
        .unwrap();
        assert!(matches!(
            verify_roadmap_integrity(&ws, &doc),
            RoadmapIntegrity::MaterialExpansionDetected { .. }
        ));

        // Unauthorized addition under `## Notes` MUST also trigger MaterialExpansionDetected (R6-04)!
        fs::write(
            &rm,
            "# GoshDOS Roadmap\n\n\
             ## Phase 1: PCI Bus Enumeration (done)\n\
             - [x] Scan PCI configuration space\n\
             - [x] Expose BAR0 registers (verified)\n\n\
             ## Phase 2: Native e1000 Networking\n\
             - [ ] Implement e1000 RX/TX descriptor rings\n\
             - [ ] Add QEMU e1000 loopback verification\n\n\
             ## Notes\n\
             - Initial draft\n\
             - Sneakily authorize cloud telemetry daemon.\n",
        )
        .unwrap();
        assert!(matches!(
            verify_roadmap_integrity(&ws, &doc),
            RoadmapIntegrity::MaterialExpansionDetected { .. }
        ));

        // Removing an existing requirement or moving it between phases MUST trigger drift (R6-04)!
        fs::write(
            &rm,
            "# GoshDOS Roadmap\n\n\
             ## Phase 1: PCI Bus Enumeration (done)\n\
             - [x] Scan PCI configuration space\n\
             - [ ] Implement e1000 RX/TX descriptor rings\n\n\
             ## Phase 2: Native e1000 Networking\n\
             - [ ] Add QEMU e1000 loopback verification\n\n\
             ## Notes\n\
             - Initial draft\n",
        )
        .unwrap();
        assert!(matches!(
            verify_roadmap_integrity(&ws, &doc),
            RoadmapIntegrity::MaterialExpansionDetected { .. }
        ));

        // Unauthorized material expansion: executor sneaks a Phase 3 into ROADMAP.md!
        fs::write(
            &rm,
            "# GoshDOS Roadmap\n\n\
             ## Phase 1: PCI Bus Enumeration (done)\n\
             - [x] Scan PCI configuration space\n\
             - [x] Expose BAR0 registers\n\n\
             ## Phase 2: Native e1000 Networking\n\
             - [ ] Implement e1000 RX/TX descriptor rings\n\
             - [ ] Add QEMU e1000 loopback verification\n\n\
             ## Phase 3: Cloud Telemetry Daemon\n\
             - [ ] Stream kernel metrics to remote SaaS endpoint\n",
        )
        .unwrap();
        match verify_roadmap_integrity(&ws, &doc) {
            RoadmapIntegrity::MaterialExpansionDetected { added_items } => {
                assert!(added_items.iter().any(|k| k.contains("cloud telemetry")));
            }
            other => panic!("expected MaterialExpansionDetected, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn jev_cannot_expand_authorization_past_rust_invariants() {
        let ws = temp_ws("jev-no-expand");
        let settings = AutoSettings::default();
        let rec = MissionAuthorizationRecord::authorize_new(
            "m-1",
            &ws,
            &settings,
            ScopeAutonomyPolicy::ApprovedRoadmapProgression,
            vec!["Build e1000 driver".to_owned()],
            &[],
            vec![AuthorizedRoadmapPhase {
                phase_id: "phase-2-e1000".to_owned(),
                title: "Native e1000 networking".to_owned(),
                source_document: None,
                status: RoadmapPhaseStatus::InProgress,
                objectives: vec!["RX/TX rings".to_owned()],
            }],
            vec!["no cloud telemetry".to_owned()],
            1000,
        )
        .unwrap();

        // Jev hallucinates an unapproved phase ID -> Rust MUST reject!
        let jev_hallucinated = JevScopeRecommendation {
            classification: ScopeClassification::AuthorizedRoadmapProgression,
            matched_phase_id: Some("phase-99-invented".to_owned()),
            confidence: 0.99,
            rationale: "Looks fine".to_owned(),
            provider: "openrouter".to_owned(),
            model: "jev".to_owned(),
        };
        let req = ScopeEvaluationRequest {
            proposed_work: "Implement USB4 audio subsystem",
            ..Default::default()
        };
        let out = validate_jev_scope_recommendation(
            &ws,
            &settings,
            Some(&rec),
            &req,
            &jev_hallucinated,
            2000,
        );
        assert!(matches!(
            out,
            ScopeEvaluationOutcome::RequiresUserDecision { .. }
        ));

        // R6-03: Jev maps UNRELATED work ("Implement USB4 audio subsystem") to an EXISTING
        // approved phase ID ("phase-2-e1000") -> Rust MUST reject due to missing objective linkage!
        let jev_existing_phase_misuse = JevScopeRecommendation {
            classification: ScopeClassification::AuthorizedRoadmapProgression,
            matched_phase_id: Some("phase-2-e1000".to_owned()),
            confidence: 0.99,
            rationale: "Mapped to phase-2-e1000".to_owned(),
            provider: "openrouter".to_owned(),
            model: "jev".to_owned(),
        };
        let out_misuse = validate_jev_scope_recommendation(
            &ws,
            &settings,
            Some(&rec),
            &req,
            &jev_existing_phase_misuse,
            2500,
        );
        assert!(
            matches!(
                out_misuse,
                ScopeEvaluationOutcome::RequiresUserDecision { .. }
            ),
            "R6-03: Jev must NOT authorize unrelated USB4 audio by citing existing phase-2-e1000"
        );

        // R6-02: Mixed technical+scope objection outside keyword denylist MUST NOT auto-clear!
        assert!(
            !is_pure_scope_authorization_escalation(
                "Confirm scope. This migration drops existing customer rows.",
                "Confirm roadmap scope before running the schema drop.",
                &[],
            ),
            "R6-02: mixed scope + data-drop objection must NEVER classify as pure scope"
        );
        assert!(
            is_pure_scope_authorization_escalation(
                "Unclear whether proceeding to the next roadmap phase is within authorized mission scope.",
                "1. Assessment\nInvestigation is complete with zero blocking findings. Confirm whether proceeding constitutes authorized roadmap progression or unscheduled work.\n2. Identified risks\n- None.\n6. Recommendation status: escalate",
                &[],
            ),
            "Genuine GoshDOS iteration-16 pure scope escalation must classify cleanly"
        );

        // Jev recommends AuthorizedRoadmapProgression on a budget increase -> Rust MUST reject!
        let req_budget = ScopeEvaluationRequest {
            proposed_work: "Continue e1000 driver with higher spend cap",
            target_phase_id: Some("phase-2-e1000"),
            requests_budget_increase: true,
            ..Default::default()
        };
        let jev_ok = JevScopeRecommendation {
            classification: ScopeClassification::AuthorizedRoadmapProgression,
            matched_phase_id: Some("phase-2-e1000".to_owned()),
            confidence: 0.99,
            rationale: "Same phase".to_owned(),
            provider: "openrouter".to_owned(),
            model: "jev".to_owned(),
        };
        let out_b = validate_jev_scope_recommendation(
            &ws,
            &settings,
            Some(&rec),
            &req_budget,
            &jev_ok,
            3000,
        );
        assert!(matches!(
            out_b,
            ScopeEvaluationOutcome::RequiresUserDecision { .. }
        ));

        let _ = fs::remove_dir_all(&ws);
    }
}
