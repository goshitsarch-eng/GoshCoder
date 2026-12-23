//! What the three roles are told, and how their answers are read.
//!
//! A brief is built from the mission record alone, so a fresh session after a
//! restart or a context rotation gets the same authoritative context as the
//! one before it: the parent mission, the current assignment and how the two
//! relate, roadmap state, recent progress, open findings, binding decisions,
//! verification evidence and the authorization boundaries. No narrative
//! summary from another model stands in for the record.
//!
//! Answers are read leniently: a verdict keyword in a heading, on a labelled
//! line or in the old six-section advisor format all count. What cannot be
//! read is `unavailable`, and the engine retries with a format reminder
//! rather than guessing.

use std::fmt::Write as _;

use crate::mission::{
    AdvisorVerdict, Assignment, AssignmentKind, AssignmentOrigin, CompletionClaim, DecisionTrigger,
    DispatchKind, DisputeReason, FindingSeverity, FindingStatus, HumanDecision, HumanRequestKind,
    LeadVerdict, Mission, ReviewPurpose, RoadmapPhaseStatus, TemporaryKind, VerificationOutcome,
    VerificationRecord, clip,
};
use crate::orchestrator::{self, Policy};

/// The Advisor's standing instructions.
pub const ADVISOR_SYSTEM: &str = "You are the Advisor on a three-role AI engineering team: a Coder does the work, you review it independently, and an Engineering Lead settles technical disagreements and directs recovery. The human project owner set the mission and its boundaries and is not consulted for technical matters. You change nothing. If you have reading tools, use them to check evidence; if you have none, judge from the evidence given and say what you could not check. Be concrete and actionable: name files, commands and observed behavior. Classify every finding as blocking, non-blocking or optional, and reserve blocking for defects the assignment cannot complete with. Answer in the sections the message asks for.";

/// The Engineering Lead's standing instructions.
pub const LEAD_SYSTEM: &str = "You are the Engineering Lead on a three-role AI engineering team: a Coder does the work, an Advisor reviews it, and you are the senior technical authority they both report to. You are independent of both and change nothing yourself. You resolve genuine technical disagreements on the evidence, choose between competing approaches, direct recovery from stalled work, and decide whether a problem genuinely requires the human project owner. Your decisions are binding within the authorization the owner granted; you cannot widen scope, raise a budget, authorize publication or waive mandatory verification. Decide; do not defer routine engineering questions upward. Answer in the sections the message asks for.";

pub const COMPLETE_MARKER: &str = "<promise>COMPLETE</promise>";
pub const BLOCKED_MARKER: &str = "<promise>BLOCKED</promise>";
const DISAGREE_OPEN: &str = "<disagree>";
const DISAGREE_CLOSE: &str = "</disagree>";
const PHASE_OPEN: &str = "<phase-complete>";
const PHASE_CLOSE: &str = "</phase-complete>";

/// Full texts the record only references, looked up by journal sequence.
pub type TextLookup<'a> = &'a dyn Fn(u64) -> Option<String>;

/// Extra facts about the session the brief goes into.
#[derive(Clone, Debug, Default)]
pub struct CoderContext {
    /// The session is new: include the complete objective and a handover.
    pub fresh_session: bool,
    /// Ask for a reflection checkpoint this turn.
    pub reflect: bool,
    /// Recent journal lines, oldest first, for the handover.
    pub recent_events: Vec<String>,
    /// Whether the Coder has a `consult_advisor` tool in this session.
    pub advisor_tool_available: bool,
    /// Verification commands the engine will run after a completion claim.
    pub managed_verification: Vec<String>,
    /// Anything the runtime wants said once (a job finished, a fallback is
    /// in use).
    pub notices: Vec<String>,
}

/// Evidence gathered by the runtime for a review.
#[derive(Clone, Debug, Default)]
pub struct ReviewEvidence {
    pub changed_files: Vec<String>,
    pub diff_stat: String,
    /// A bounded diff or excerpt, when the runtime could produce one.
    pub diff_excerpt: String,
    pub verification_detail: String,
    pub coder_summary: String,
    /// Whether the reviewer may run read-only commands itself.
    pub reviewer_can_inspect: bool,
}

// ---------------------------------------------------------------------------
// Shared sections

fn mission_header(mission: &Mission, out: &mut String, full_objective: bool) {
    let _ = writeln!(out, "# Mission: {}", mission.title);
    let _ = writeln!(
        out,
        "Mission id `{}` (permanent; it does not change with sessions, models or temporary assignments).",
        mission.id
    );
    if full_objective {
        let _ = writeln!(
            out,
            "\n## Objective (complete, as authorized by the project owner)\n\n{}",
            mission.objective.trim()
        );
    } else {
        let _ = writeln!(
            out,
            "\nThe complete objective was given at the start of this session{}.",
            mission
                .progress_file
                .as_deref()
                .map(|f| format!(" and is kept in `{f}`"))
                .unwrap_or_default()
        );
    }
}

fn assignment_section(mission: &Mission, assignment: &Assignment, out: &mut String) {
    let _ = writeln!(
        out,
        "\n## Current assignment #{}: {}",
        assignment.id, assignment.title
    );
    match assignment.kind() {
        AssignmentKind::Parent => {
            let _ = writeln!(out, "This is work on the parent mission itself.");
        }
        AssignmentKind::Temporary { temporary } => {
            let parent = mission
                .parent_assignment()
                .map(|p| format!("#{} \"{}\"", p.id, p.title))
                .unwrap_or_else(|| "the parent mission".to_owned());
            let _ = writeln!(
                out,
                "This is a temporary assignment ({}) that interrupts {parent}. When it is done the engine returns to the parent automatically; do not pursue parent-mission work here.",
                temporary.title()
            );
        }
    }
    if let Some(origin) = &assignment.origin {
        let origin = match origin {
            AssignmentOrigin::Objective => "the objective".to_owned(),
            AssignmentOrigin::RoadmapPhase { phase_id } => format!("roadmap phase `{phase_id}`"),
            AssignmentOrigin::AdvisorReview { review_id } => format!("Advisor review #{review_id}"),
            AssignmentOrigin::Audit { review_id } => format!("independent audit #{review_id}"),
            AssignmentOrigin::LeadDecision { decision_id } => {
                format!("Engineering Lead decision #{decision_id}")
            }
            AssignmentOrigin::Operator => "the operator".to_owned(),
        };
        let _ = writeln!(
            out,
            "Origin: {origin}. Status: {}. Coder turns so far: {}. Review rounds: {}.",
            assignment.status.as_str(),
            assignment.coder_turns,
            assignment.review_rounds
        );
    }
    let _ = writeln!(
        out,
        "\n### Instructions\n\n{}",
        assignment.instructions.trim()
    );
}

fn roadmap_section(mission: &Mission, out: &mut String) {
    let Some(roadmap) = mission.roadmap.as_ref() else {
        return;
    };
    if roadmap.phases.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\n## Roadmap ({} of {} phases complete)",
        roadmap.completed_count(),
        roadmap.phases.len()
    );
    for phase in &roadmap.phases {
        let mark = match phase.status {
            RoadmapPhaseStatus::Completed => "x",
            RoadmapPhaseStatus::InProgress => ">",
            RoadmapPhaseStatus::Deferred => "-",
            RoadmapPhaseStatus::Pending => " ",
        };
        let _ = writeln!(
            out,
            "- [{mark}] `{}` {} ({})",
            phase.id,
            phase.title,
            phase.status.as_str()
        );
    }
    let _ = writeln!(
        out,
        "The team may reorder authorized phases and do prerequisite work. Report a phase you have completed with `{PHASE_OPEN}<phase id>{PHASE_CLOSE}` on its own line."
    );
}

fn findings_section(mission: &Mission, assignment: Option<&Assignment>, out: &mut String) {
    let blocking: Vec<_> = assignment
        .map(|a| {
            a.open_blocking
                .iter()
                .filter(|f| f.status == FindingStatus::Open)
                .collect()
        })
        .unwrap_or_default();
    let non_blocking: Vec<_> = mission.open_non_blocking_findings().collect();
    if blocking.is_empty() && non_blocking.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Open findings");
    for finding in blocking {
        let _ = writeln!(
            out,
            "- [blocking, from review #{}] {}",
            finding.review_id, finding.text
        );
    }
    for finding in non_blocking.iter().take(12) {
        let _ = writeln!(
            out,
            "- [{}, from review #{}] {}",
            finding.severity.as_str(),
            finding.review_id,
            clip(&finding.text, 400)
        );
    }
    if non_blocking.len() > 12 {
        let _ = writeln!(
            out,
            "- ({} more non-blocking findings are recorded in the mission)",
            non_blocking.len() - 12
        );
    }
    let _ = writeln!(
        out,
        "Blocking findings gate the current assignment. Non-blocking and optional findings are recorded; address them when they serve the work, not instead of it."
    );
}

fn decisions_section(
    mission: &Mission,
    assignment: Option<&Assignment>,
    texts: TextLookup<'_>,
    out: &mut String,
) {
    let Some(assignment) = assignment else {
        return;
    };
    if assignment.decisions.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\n## Engineering Lead decisions that bind this assignment"
    );
    for decision_id in &assignment.decisions {
        let Some(decision) = mission.decision(*decision_id) else {
            continue;
        };
        let _ = writeln!(
            out,
            "- Decision #{}: {}{}. {}",
            decision.id,
            decision.verdict.title(),
            decision
                .carried_out_as
                .map(|verdict| format!(
                    " (already done on the same evidence, so carried out as: {})",
                    verdict.title()
                ))
                .unwrap_or_default(),
            clip(&decision.rationale, 600)
        );
        for directive in &decision.directives {
            let _ = writeln!(out, "  - {directive}");
        }
        if decision.directives.is_empty()
            && let Some(seq) = decision.journal_seq
            && let Some(text) = texts(seq)
        {
            let _ = writeln!(out, "  {}", clip(text.trim(), 1_200).replace('\n', "\n  "));
        }
    }
}

/// A verification record in full: its outcome, every reason it did not pass
/// and, within `limit` characters, the runs it was read from.
pub fn verification_summary(
    mission: &Mission,
    record: &VerificationRecord,
    limit: usize,
) -> String {
    let mut out = String::new();
    out.push_str(match record.outcome {
        VerificationOutcome::Passed => "passed",
        VerificationOutcome::Failed => "FAILED",
        VerificationOutcome::Unverifiable => "unverifiable (never counts as passed)",
    });
    if !record.commands.is_empty() {
        let commands: Vec<String> = record.commands.iter().map(|c| format!("`{c}`")).collect();
        let _ = write!(out, " for {}", commands.join(", "));
    }
    out.push('.');
    if record.outdated_at_ms.is_some() {
        out.push_str(
            " The files have changed since, so this pass says nothing about them as they are now and does not count.",
        );
    }
    if record.outcome != VerificationOutcome::Passed {
        let blockers = mission.blockers_of(record);
        if blockers.is_empty() {
            out.push_str("\nThe exact reason was not recorded.");
        } else {
            out.push_str("\nExactly what stands in the way:");
            for blocker in &blockers {
                let _ = write!(out, "\n- {}", blocker.describe());
            }
        }
    }
    if let Some(assignment) = mission.assignment(record.assignment_id) {
        for settled in &assignment.settled_failures {
            let _ = write!(
                out,
                "\nSet aside by Advisor review #{}: the earlier failure of `{}`: {}",
                settled.review_id, settled.check, settled.reason
            );
        }
    }
    if !record.detail.is_empty() {
        let _ = write!(out, "\nObserved runs:\n{}", clip(&record.detail, limit));
    }
    out
}

fn verification_section(
    mission: &Mission,
    assignment: Option<&Assignment>,
    policy: &Policy,
    out: &mut String,
) {
    let _ = writeln!(out, "\n## Verification");
    if policy.verification_commands.is_empty() {
        let _ = writeln!(
            out,
            "GoshCoder records the commands you run. Before claiming completion, run the project's tests and build in the foreground, unpiped, with a reliable exit status, after your last edit. Discovery commands (`--version`, `--help`, `command -v`) are not verification."
        );
    } else {
        let _ = writeln!(
            out,
            "After you claim completion GoshCoder itself runs, monitored to exit:"
        );
        for command in &policy.verification_commands {
            let _ = writeln!(out, "- `{command}`");
        }
        let _ = writeln!(out, "Run the same before claiming so the claim holds.");
    }
    if let Some(assignment) = assignment
        && let Some(record) = assignment
            .verified_by
            .or_else(|| {
                mission
                    .verifications
                    .iter()
                    .rev()
                    .find(|v| v.assignment_id == assignment.id)
                    .map(|v| v.id)
            })
            .and_then(|id| mission.verification(id))
    {
        let _ = writeln!(
            out,
            "Last verification record #{}: {}",
            record.id,
            verification_summary(mission, record, 1_500)
        );
    }
}

fn authorization_section(mission: &Mission, out: &mut String) {
    let auth = &mission.authorization;
    let _ = writeln!(
        out,
        "\n## Authorization boundaries (revision {})",
        auth.revision
    );
    let _ = writeln!(out, "- Scope policy: {}.", auth.scope_policy.as_str());
    if !auth.exclusions.is_empty() {
        let _ = writeln!(
            out,
            "- Never, without the project owner's explicit approval:"
        );
        for exclusion in &auth.exclusions {
            let _ = writeln!(out, "  - {exclusion}");
        }
    }
    if !auth.workspace_boundaries.is_empty() {
        let _ = writeln!(
            out,
            "- Change files only under: {}.",
            auth.workspace_boundaries.join(", ")
        );
    }
    let _ = writeln!(
        out,
        "- Git: {}.",
        match auth.git_mode {
            crate::mission::GitMode::Manual =>
                "the project owner commits; do not run git commit or push",
            crate::mission::GitMode::LocalCheckpoints =>
                "GoshCoder commits verified work locally after each assignment; do not push, do not rewrite history, do not ask whether to commit",
            crate::mission::GitMode::VerifiedPublish =>
                "GoshCoder commits verified work locally after each assignment and the project owner publishes it to the authorized remote; do not push, do not rewrite history",
        }
    );
    if let Some(max) = auth.budget.max_spend_usd {
        let _ = writeln!(
            out,
            "- Metered budget: ${:.2} of ${max:.2} used.",
            mission.accounting.total_metered_usd()
        );
    }
    for (key, action) in &auth.approved_actions {
        let _ = writeln!(out, "- Approved by the project owner ({key}): {action}");
    }
    for (key, rejected) in &auth.rejected_expansions {
        let _ = writeln!(
            out,
            "- Declined by the project owner ({key}), do not ask again: {rejected}"
        );
    }
}

// ---------------------------------------------------------------------------
// Coder

/// The brief for a Coder dispatch.
pub fn coder_brief(
    mission: &Mission,
    kind: &DispatchKind,
    policy: &Policy,
    context: &CoderContext,
    texts: TextLookup<'_>,
) -> String {
    let mut out = String::new();
    let assignment = kind.assignment_id().and_then(|id| mission.assignment(id));
    mission_header(mission, &mut out, context.fresh_session);
    if context.fresh_session {
        let _ = writeln!(
            out,
            "\n## Handover\nThis is a fresh session (iteration {} of the mission). The authoritative state is below; `{}` holds the team's running notes.",
            mission.iterations() + 1,
            mission
                .progress_file
                .as_deref()
                .unwrap_or("the mission record")
        );
        if !context.recent_events.is_empty() {
            let _ = writeln!(out, "Recent events:");
            for line in &context.recent_events {
                let _ = writeln!(out, "- {}", clip(line, 300));
            }
        }
    }
    if let Some(assignment) = assignment {
        assignment_section(mission, assignment, &mut out);
        if !assignment.last_summary.is_empty()
            && !matches!(kind, DispatchKind::CoderWork { resumed: false, .. })
        {
            let _ = writeln!(
                out,
                "\n### Your last report\n{}",
                clip(&assignment.last_summary, 1_500)
            );
        }
    }
    match kind {
        DispatchKind::CoderWork { resumed, .. } => {
            if *resumed {
                let _ = writeln!(
                    out,
                    "\n## This turn\nContinue the assignment from the state above and in the workspace. Do not repeat completed work; verify the current state first if unsure."
                );
            } else {
                let _ = writeln!(
                    out,
                    "\n## This turn\nBegin the assignment. Inspect the workspace before changing it."
                );
            }
        }
        DispatchKind::CoderRevise { review_id, .. } => {
            let _ = writeln!(
                out,
                "\n## This turn: address the Advisor's review #{review_id}"
            );
            if let Some(review) = mission.review(*review_id) {
                let _ = writeln!(
                    out,
                    "Verdict: {}. {}",
                    review.verdict.as_str(),
                    review.summary
                );
                for finding_id in &review.finding_ids {
                    if let Some(finding) = mission.finding(*finding_id) {
                        let _ = writeln!(out, "- [{}] {}", finding.severity.as_str(), finding.text);
                    }
                }
                if let Some(seq) = review.journal_seq
                    && let Some(text) = texts(seq)
                {
                    let _ = writeln!(
                        out,
                        "\nThe Advisor's complete review:\n\n{}",
                        clip(text.trim(), 12_000)
                    );
                }
            }
            let _ = writeln!(
                out,
                "\nResolve every blocking finding, or, if you believe a blocking finding is technically wrong, say so inside `{DISAGREE_OPEN}...{DISAGREE_CLOSE}` with your reasons and evidence; the Engineering Lead will decide. Do not argue the same point to the Advisor twice.\n\nThe review does not outrank what the project owner authorized: the objective, the assignment's instructions and the roadmap. Check each finding against them before you act on it. If one asks for something they rule out, or could only be met by rewording or dropping a requirement (or a test that holds the work to it), do not do it and do not reword anything: quote the requirement and the finding inside `{DISAGREE_OPEN}...{DISAGREE_CLOSE}`. That holds even when the finding is marked blocking."
            );
        }
        DispatchKind::CoderDecision { decision_id, .. } => {
            let _ = writeln!(
                out,
                "\n## This turn: carry out Engineering Lead decision #{decision_id}"
            );
            if let Some(decision) = mission.decision(*decision_id) {
                let _ = writeln!(
                    out,
                    "Decision: {}.\n{}",
                    decision.verdict.title(),
                    decision.rationale
                );
                for directive in &decision.directives {
                    let _ = writeln!(out, "- {directive}");
                }
                if let Some(seq) = decision.journal_seq
                    && let Some(text) = texts(seq)
                {
                    let _ = writeln!(
                        out,
                        "\nThe Lead's complete decision:\n\n{}",
                        clip(text.trim(), 8_000)
                    );
                }
            }
            let _ = writeln!(
                out,
                "\nThe decision is binding within the authorization boundaries. Your part of it is the work on the files and the evidence; a review, a verification run or a new session it mentions is GoshCoder's to start, not yours. Do your part, verify, and claim completion."
            );
        }
        DispatchKind::CoderFixVerification {
            verification_id, ..
        } => {
            let record = mission.verification(*verification_id);
            let _ = match record {
                Some(record) if record.outcome == VerificationOutcome::Passed => writeln!(
                    out,
                    "\n## This turn: verify the files as they are now\nVerification #{verification_id} passed, and the files have changed since."
                ),
                Some(record) => writeln!(
                    out,
                    "\n## This turn: verification #{verification_id} did not pass\nOutcome: {}",
                    verification_summary(mission, record, 6_000)
                ),
                None => writeln!(out, "\n## This turn: verify the work"),
            };
            // A diagnosis newer than the record found nothing to rework.
            if let Some(review) = assignment
                .and_then(|a| a.reviews.last())
                .and_then(|id| mission.review(*id))
                .filter(|review| {
                    review.purpose == ReviewPurpose::Diagnostic
                        && record.is_none_or(|r| review.id > r.id)
                })
            {
                let _ = writeln!(
                    out,
                    "\nThe Advisor has looked at this candidate since (diagnostic review #{}) and found no blocking defect: {}\nSo do not rework it. This turn is for evidence: run every check that applies to the files as they are.",
                    review.id,
                    clip(&review.summary, 1_200)
                );
            }
            let _ = writeln!(
                out,
                "\nDeal with each reason above. A check that found a defect: fix it and run the check again. A check whose command line was wrong: run the corrected check. No passing check on the current files: run the project's tests and build after your last edit. Run them so the exit status is observable (foreground, unpiped, no `&`, no `| tee` without `set -o pipefail`). Then claim completion again. If an earlier failure says nothing about the work and cannot be run again, say so and why in your report; the Advisor can set it aside."
            );
        }
        DispatchKind::CoderHumanDirection { request_id, .. } => {
            let _ = writeln!(
                out,
                "\n## This turn: the project owner decided on request #{request_id}"
            );
            if let Some(request) = mission
                .resolved_human_requests
                .iter()
                .rev()
                .find(|r| r.id == *request_id)
            {
                let _ = writeln!(
                    out,
                    "Request ({}): {}",
                    request.kind.title(),
                    request.summary
                );
                match &request.decision {
                    Some(HumanDecision::Approve { note }) => {
                        let _ = writeln!(out, "Decision: APPROVED. {note}");
                    }
                    Some(HumanDecision::Deny { note }) => {
                        let _ = writeln!(
                            out,
                            "Decision: DENIED; continue within the existing boundaries. {note}"
                        );
                    }
                    Some(HumanDecision::Direct { instructions }) => {
                        let _ = writeln!(out, "Direction: {instructions}");
                    }
                    Some(HumanDecision::Abandon { .. }) | None => {}
                }
            }
        }
        DispatchKind::AdvisorReview { .. }
        | DispatchKind::AdvisorAudit
        | DispatchKind::LeadDecide { .. } => {}
    }
    roadmap_section(mission, &mut out);
    findings_section(mission, assignment, &mut out);
    decisions_section(mission, assignment, texts, &mut out);
    verification_section(mission, assignment, policy, &mut out);
    authorization_section(mission, &mut out);
    for notice in &context.notices {
        let _ = writeln!(out, "\nNote: {notice}");
    }
    if context.reflect {
        let _ = writeln!(
            out,
            "\n## Reflection checkpoint\nBefore continuing: what is done, what is working, what is not, whether the approach should change, and the next priorities. Record it in the notes file, then continue."
        );
    }
    let _ = writeln!(out, "\n## How this team works");
    let _ = writeln!(
        out,
        "- You are the Coder. The Advisor reviews your completed work independently; the Engineering Lead settles technical disagreements and directs recovery. The project owner is not part of the loop for technical decisions and must not be asked routine questions."
    );
    if context.advisor_tool_available {
        let _ = writeln!(
            out,
            "- Consult the Advisor with `consult_advisor` when independent judgment would help before a costly choice; do not consult for routine steps."
        );
    }
    let _ = writeln!(
        out,
        "- GoshCoder alone starts Advisor reviews, the verification after your claim, new sessions, checkpoints and the return to the parent assignment. You have no way to start them and are never expected to: when your part is done, claim completion and they follow."
    );
    let _ = writeln!(
        out,
        "- Requirements are the project owner's: the objective, the instructions above and the roadmap documents. Mark progress in a roadmap as you go, but never reword, weaken or remove what it requires so that it fits the code or a review. If a review or an audit conflicts with a requirement, the requirement stands until the Engineering Lead has decided; say so inside `{DISAGREE_OPEN}...{DISAGREE_CLOSE}`, quoting both."
    );
    let _ = writeln!(
        out,
        "- When the assignment is complete and verified, end your reply with `{COMPLETE_MARKER}` on its own line, after a short report of what changed and how it was verified."
    );
    let _ = writeln!(
        out,
        "- If a genuine project-owner decision is required (scope beyond the authorization, spending, credentials, a destructive or external action listed as excluded), end with `{BLOCKED_MARKER}` and one paragraph saying exactly what decision is needed and why. A difficult technical problem is never a reason to stop: explain it instead, and the Engineering Lead will weigh in."
    );
    let _ = writeln!(
        out,
        "- Otherwise end the turn with a short progress report; you will be dispatched again."
    );
    if let Some(file) = mission.progress_file.as_deref() {
        let _ = writeln!(
            out,
            "- Keep the running notes in `{file}` current: an iteration record per turn with what was done, verified, and what is next."
        );
    }
    out
}

// ---------------------------------------------------------------------------
// Advisor

const ADVISOR_FORMAT: &str = "## Reply format (exactly these sections)\n\n## Verdict\nOne of: `proceed`, `revise`, `escalate`, `authorization-concern`.\n\n## Findings\nOne bullet per finding, each starting with its class: `- [blocking] ...`, `- [non-blocking] ...`, `- [optional] ...`. A blocking finding is a defect the assignment cannot complete with (incorrect behavior, failing or missing verification for the claimed change, a security or data-loss risk, a violation of the authorization boundaries). Preferences about style or architecture that the work does not require are optional, never blocking.\n\nThe objective, the assignment's instructions and the roadmap are the project owner's requirements, and they outrank your judgment. Before you write a finding, check it against them and leave it out if they rule it out. Never ask for a requirement to be reworded, weakened or dropped. If you believe a requirement is wrong, or two of them conflict, use `escalate` and quote the requirement: the Engineering Lead settles it, not the Coder. If the work departs from a requirement, that is a blocking finding even when an earlier review of yours asked for it; say that it did.\n\n## Summary\nThree to eight sentences for the record: what you examined, what you concluded, and why.\n\nUse `revise` only with at least one blocking finding. Use `escalate` when you and the Coder disagree on a technical matter you believe the Engineering Lead must settle. Use `authorization-concern` only when the work appears to cross a project-owner boundary. Do not restate a blocking finding the Coder has addressed; if the same defect truly remains after a revision, say so plainly: the engine will take the disagreement to the Engineering Lead rather than cycling it.";

const DIAGNOSTIC_FORMAT: &str = "Because this is a diagnostic review, add one more section:\n\n## Superseded checks\nOne bullet per failed check listed above (C1, C2, …) that says nothing about the candidate as it is now, such as a throwaway probe, a mistyped command line, or a run that a later check has replaced: `- C1: why, and what covers the same ground instead`. Write `none` if there is none. A check you leave out keeps blocking verification until it passes, and one that fails on the files as they are now cannot be set aside.";

/// The brief for a review or an audit.
pub fn advisor_brief(
    mission: &Mission,
    kind: &DispatchKind,
    policy: &Policy,
    evidence: &ReviewEvidence,
    texts: TextLookup<'_>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are the Advisor of a three-role engineering team (Coder, Advisor, Engineering Lead). You review independently and change nothing. Your findings go to the Coder in full; blocking findings gate the assignment; disagreements go to the Engineering Lead, never to the project owner.\n"
    );
    mission_header(mission, &mut out, true);
    match kind {
        DispatchKind::AdvisorReview {
            assignment_id,
            round,
            purpose,
        } => {
            let assignment = mission.assignment(*assignment_id);
            if let Some(assignment) = assignment {
                assignment_section(mission, assignment, &mut out);
            }
            let _ = writeln!(
                out,
                "\n## What you are reviewing (round {round})\n{}",
                match purpose {
                    ReviewPurpose::Completion => "The Coder claims this assignment is complete.",
                    ReviewPurpose::Revision =>
                        "The Coder revised the work after your previous findings.",
                    ReviewPurpose::DecisionVerification =>
                        "The Coder carried out an Engineering Lead decision; verify that the decision was implemented as directed and that the result is sound.",
                    ReviewPurpose::Diagnostic =>
                        "The candidate as it stands, unchanged, at the Engineering Lead's or the engine's request. Its verification has not passed, so this is a diagnosis and not the review that approves it. `proceed` means you found no blocking defect in the candidate: it then goes to a fresh verification and after that to a completion review. It approves, completes and commits nothing. Judge the candidate itself, and what its failed checks really say. That verification or approval is still missing is known and enforced by the engine; do not raise it as a finding. The Engineering Lead's directives, below, say what to look at.",
                    ReviewPurpose::Audit | ReviewPurpose::Consultation => "",
                }
            );
            if *purpose == ReviewPurpose::Diagnostic {
                let standing = mission.standing_failures(*assignment_id);
                if !standing.is_empty() {
                    let _ = writeln!(out, "\n### Failed checks held against the candidate");
                    for (index, failure) in standing.iter().enumerate() {
                        let _ = writeln!(out, "- C{}: {}", index + 1, failure.describe());
                    }
                }
            }
            if let Some(assignment) = assignment.filter(|a| !a.requirement_changes.is_empty()) {
                let _ = writeln!(
                    out,
                    "\n### Requirements the Coder reworded in this assignment\nThese lines of the project owner's roadmap are not as they were authorized. Unless the assignment itself asks for that, or the change only records progress, `escalate` and say which lines."
                );
                for change in &assignment.requirement_changes {
                    let _ = writeln!(out, "\n{}", change.describe());
                }
            }
            if !evidence.coder_summary.is_empty() {
                let _ = writeln!(
                    out,
                    "\nThe Coder's report:\n{}",
                    clip(&evidence.coder_summary, 4_000)
                );
            }
            if let Some(assignment) = assignment {
                for review_id in &assignment.reviews {
                    if let Some(review) = mission.review(*review_id) {
                        let _ = writeln!(
                            out,
                            "\nYour earlier review #{} (round {}): {} — {}",
                            review.id,
                            review.round,
                            review.verdict.as_str(),
                            clip(&review.summary, 600)
                        );
                        for finding_id in &review.finding_ids {
                            if let Some(finding) = mission.finding(*finding_id) {
                                let _ = writeln!(
                                    out,
                                    "- [{}] ({}) {}",
                                    finding.severity.as_str(),
                                    match finding.status {
                                        FindingStatus::Open => "open",
                                        FindingStatus::Resolved => "resolved",
                                        FindingStatus::Overruled => "overruled by the Lead",
                                        FindingStatus::Deferred => "deferred",
                                    },
                                    clip(&finding.text, 400)
                                );
                            }
                        }
                    }
                }
                decisions_section(mission, Some(assignment), texts, &mut out);
            }
        }
        DispatchKind::AdvisorAudit => {
            let _ = writeln!(
                out,
                "\n## Independent audit\nAudit the current state of the workspace against the mission: correctness, verification coverage, security, reliability, compatibility, and whether recorded progress matches reality. Findings already recorded (below) need not be repeated unless they have grown worse."
            );
            if let Some(parent) = mission.parent_assignment() {
                let _ = writeln!(
                    out,
                    "The parent mission is currently at assignment #{} \"{}\".",
                    parent.id, parent.title
                );
            }
        }
        _ => {}
    }
    roadmap_section(mission, &mut out);
    findings_section(
        mission,
        kind.assignment_id().and_then(|id| mission.assignment(id)),
        &mut out,
    );
    let _ = writeln!(out, "\n## Evidence");
    if !evidence.changed_files.is_empty() {
        let _ = writeln!(out, "Changed files ({}):", evidence.changed_files.len());
        for file in evidence.changed_files.iter().take(60) {
            let _ = writeln!(out, "- {file}");
        }
    }
    if !evidence.diff_stat.is_empty() {
        let _ = writeln!(
            out,
            "\n```\n{}\n```",
            clip(evidence.diff_stat.trim(), 3_000)
        );
    }
    if !evidence.diff_excerpt.is_empty() {
        let _ = writeln!(
            out,
            "\nDiff excerpt:\n```diff\n{}\n```",
            clip(evidence.diff_excerpt.trim(), 24_000)
        );
    }
    if !evidence.verification_detail.is_empty() {
        let _ = writeln!(
            out,
            "\nVerification: {}",
            clip(&evidence.verification_detail, 4_000)
        );
    } else {
        verification_section(
            mission,
            kind.assignment_id().and_then(|id| mission.assignment(id)),
            policy,
            &mut out,
        );
    }
    if evidence.reviewer_can_inspect {
        let _ = writeln!(
            out,
            "\nYou may read files and run read-only commands (tests, builds, inspections) to check the evidence yourself. Do not modify anything."
        );
    }
    authorization_section(mission, &mut out);
    let _ = writeln!(out, "\n{ADVISOR_FORMAT}");
    if matches!(
        kind,
        DispatchKind::AdvisorReview {
            purpose: ReviewPurpose::Diagnostic,
            ..
        }
    ) {
        let _ = writeln!(out, "\n{DIAGNOSTIC_FORMAT}");
    }
    out
}

// ---------------------------------------------------------------------------
// Engineering Lead

const LEAD_FORMAT: &str = "## Reply format (exactly these sections)\n\n## Decision\nOne action, by its keyword alone. GoshCoder carries it out itself; nobody else can start a review, a verification run or a session, so do not direct the Coder to.\n\nThe Coder works:\n- `corrective-work`: the Coder makes the corrections you list.\n- `alternative`: the Coder adopts the alternative approach you describe.\n- `continue`: the Coder's current approach stands.\n- `resolve-dispute`: the Coder follows your own resolution of the disagreement, spelled out in the directives.\n- `gather-evidence`: the Coder collects the evidence you name (once per dispute).\n\nThe candidate is examined as it is:\n- `advisor-review`: the Advisor reviews the unchanged candidate next, with no Coder turn first, even when verification has failed or is incomplete. It diagnoses: it finds defects and can set aside earlier failed runs that say nothing about the work. It does not approve, complete or commit anything.\n- `repeat-verification`: the unchanged candidate is verified again.\n\nOperation:\n- `recover`: the Coder goes on in a fresh session. Only when the session itself is the problem; it starts no review and no verification.\n- `request-human`: only for a decision that genuinely belongs to the project owner.\n- `stop`: an unrecoverable condition after reasonable investigation.\n\nThe same action on unchanged files and evidence gives the same result; GoshCoder takes the next distinct step instead of repeating one.\n\n## Rationale\nThe technical reasoning, grounded in the evidence.\n\n## Directives\nOne bullet per concrete instruction to whoever carries the action out: the Coder, or for `advisor-review` the Advisor (what to examine). Directives never start anything by themselves; the action does. Empty for `continue` unless something must change.\n\n## Advisor verifies\n`yes` or `no`: whether the Advisor must check the outcome of work you direct, once that work has passed verification. It does not dispatch a review now; `advisor-review` does.\n\n## Human decision kind\nOnly with `request-human`: one of `scope-expansion`, `additional-expenditure`, `external-action`, `destructive-action`, `missing-credentials`, `unavailable-infrastructure`, `safety-or-authorization-concern`, `unrecoverable-condition`.\n\nYour decision is binding within the authorization boundaries. You cannot widen scope, raise a budget, authorize publication or waive mandatory verification; a request to do any of those is `request-human`. What the objective and the roadmap require stands over any review: a finding that contradicts it is overruled, and changing it is the project owner's decision. Routine architecture, implementation, sequencing and verification questions are yours to decide, not the project owner's.";

/// The brief for an Engineering Lead decision.
pub fn lead_brief(
    mission: &Mission,
    trigger: &DecisionTrigger,
    policy: &Policy,
    texts: TextLookup<'_>,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "You are the Engineering Lead of a three-role engineering team (Coder, Advisor, Engineering Lead). You are independent of both. You resolve technical disagreements, direct recovery, and decide when a problem genuinely requires the project owner. The team reports to you; you report to the project owner only for decisions that are the owner's.\n"
    );
    mission_header(mission, &mut out, true);
    let assignment_id = match trigger {
        DecisionTrigger::Dispute { dispute_id } => {
            mission.dispute(*dispute_id).map(|d| d.assignment_id)
        }
        DecisionTrigger::Stall { assignment_id }
        | DecisionTrigger::VerificationFailure { assignment_id }
        | DecisionTrigger::BlockedClaim { assignment_id, .. } => Some(*assignment_id),
        DecisionTrigger::RecoveryExhausted { .. } | DecisionTrigger::AuditDispute { .. } => {
            mission.current_assignment
        }
    };
    let assignment = assignment_id.and_then(|id| mission.assignment(id));
    if let Some(assignment) = assignment {
        assignment_section(mission, assignment, &mut out);
    }
    let _ = writeln!(out, "\n## Why you are consulted");
    match trigger {
        DecisionTrigger::Dispute { dispute_id } => {
            if let Some(dispute) = mission.dispute(*dispute_id) {
                let _ = writeln!(
                    out,
                    "Technical dispute #{}: {}.",
                    dispute.id,
                    dispute.reason.title()
                );
                if dispute.reason == DisputeReason::AuthorizationConcern {
                    let _ = writeln!(
                        out,
                        "The Advisor believes the work may cross a project-owner boundary. Decide whether it does (then `request-human` with the right kind) or whether it is a technical matter within the authorization (then decide it)."
                    );
                }
                if dispute.reason == DisputeReason::RequirementChange {
                    let _ = writeln!(
                        out,
                        "After the review below, the Coder changed what the project owner's roadmap says. The authorized text is still the one in force; nothing is completed or committed while this is open.\n\n### What was changed"
                    );
                    for change in &dispute.requirement_changes {
                        let _ = writeln!(out, "\n{}", change.describe());
                    }
                    let _ = writeln!(
                        out,
                        "\nJudge the review against the authorized text, not the other way round.\n- The review asks for something the requirement rules out: the requirement stands. Use `resolve-dispute`, with directives to put the document back word for word and to undo what was changed in code and tests to satisfy the review.\n- The new wording means the same or only records progress: `continue` accepts it as it is, and the work goes on to verification and review. It approves nothing else.\n- The requirement itself ought to change: that is the project owner's to decide. Use `request-human` with `scope-expansion`."
                    );
                }
                let _ = writeln!(
                    out,
                    "\n### The Advisor's position\n{}",
                    if dispute.advisor_position.is_empty() {
                        "(see the review below)"
                    } else {
                        dispute.advisor_position.as_str()
                    }
                );
                if let Some(review) = dispute.review_id.and_then(|id| mission.review(id)) {
                    for finding_id in &review.finding_ids {
                        if let Some(finding) = mission.finding(*finding_id) {
                            let _ =
                                writeln!(out, "- [{}] {}", finding.severity.as_str(), finding.text);
                        }
                    }
                    if let Some(seq) = review.journal_seq
                        && let Some(text) = texts(seq)
                    {
                        let _ =
                            writeln!(out, "\nComplete review:\n\n{}", clip(text.trim(), 12_000));
                    }
                }
                let _ = writeln!(
                    out,
                    "\n### The Coder's position\n{}",
                    if dispute.coder_position.is_empty() {
                        "(the Coder's last report is above)"
                    } else {
                        dispute.coder_position.as_str()
                    }
                );
                if dispute.evidence_rounds >= policy.max_evidence_rounds {
                    let _ = writeln!(
                        out,
                        "\nYou have already asked for additional evidence on this dispute; `gather-evidence` is no longer available. Decide."
                    );
                }
            }
        }
        DecisionTrigger::Stall { .. } => {
            let _ = writeln!(
                out,
                "The Coder is not making progress: it ended turns without acting, or its last turns changed neither the files nor the evidence, or it has spent many turns on this assignment since your last decision ({} so far). Decide whether the approach should change, what the Coder should do next, or whether the assignment should be split or re-sequenced.",
                assignment
                    .map(|a| a.coder_turns.saturating_sub(a.turns_at_last_decision))
                    .unwrap_or_default()
            );
        }
        DecisionTrigger::VerificationFailure { .. } => {
            match assignment {
                Some(a) if a.verification_failures == 0 && a.stale_evidence > 0 => {
                    let _ = writeln!(
                        out,
                        "Verification passes, but the files keep changing after it: {} time(s) so far the pass or the review was no longer about the files as they were. Something writes to the worktree while nobody is meant to. Find out what it is (a job left running, a check or a tool that writes files Git does not ignore) and have it stopped.",
                        a.stale_evidence
                    );
                }
                _ => {
                    let _ = writeln!(
                        out,
                        "Mandatory verification has failed {} times in a row.",
                        assignment
                            .map(|a| a.verification_failures)
                            .unwrap_or_default()
                    );
                }
            }
            for record in mission
                .verifications
                .iter()
                .rev()
                .filter(|v| Some(v.assignment_id) == assignment_id)
                .take(3)
            {
                let _ = writeln!(
                    out,
                    "- Verification #{} of files `{}`: {}",
                    record.id,
                    record
                        .implementation_digest
                        .chars()
                        .take(12)
                        .collect::<String>(),
                    verification_summary(mission, record, 1_500)
                );
            }
        }
        DecisionTrigger::BlockedClaim { reason, .. } => {
            let _ = writeln!(
                out,
                "The Coder declared itself blocked:\n\n{reason}\n\nDecide whether this is a technical problem the team can solve within the authorization boundaries below (then direct it), or a genuine project-owner decision (then `request-human`). Asking whether to commit, which approach to take, how to sequence work, or how to verify is never a project-owner decision."
            );
        }
        DecisionTrigger::RecoveryExhausted { fingerprint } => {
            let _ = writeln!(
                out,
                "Deterministic recovery for `{fingerprint}` has been tried the maximum number of times without success."
            );
            for attempt in mission.recovery.iter().filter(|a| !a.resolved) {
                let _ = writeln!(
                    out,
                    "- {} tried {} times",
                    attempt.description, attempt.attempts
                );
            }
        }
        DecisionTrigger::AuditDispute { review_id } => {
            let _ = writeln!(
                out,
                "The Coder and Advisor disagree about audit review #{review_id}."
            );
        }
    }
    if let Some(assignment) = assignment {
        let tried = orchestrator::steps_tried(mission, assignment.id, policy);
        if !tried.is_empty() {
            let _ = writeln!(
                out,
                "\n## Already done on these very files and this evidence\nNothing below moved either of them."
            );
            for step in tried {
                let _ = writeln!(
                    out,
                    "- {}: {} time(s){}",
                    step.step,
                    step.times,
                    if step.exhausted {
                        "; not available again until something changes"
                    } else {
                        ""
                    }
                );
            }
        }
    }
    roadmap_section(mission, &mut out);
    findings_section(mission, assignment, &mut out);
    decisions_section(mission, assignment, texts, &mut out);
    verification_section(mission, assignment, policy, &mut out);
    authorization_section(mission, &mut out);
    let _ = writeln!(out, "\n{LEAD_FORMAT}");
    out
}

// ---------------------------------------------------------------------------
// Reading replies

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedAdvice {
    pub verdict: AdvisorVerdict,
    pub summary: String,
    pub findings: Vec<(FindingSeverity, String)>,
    /// Failed checks a diagnostic review set aside: tag or name, and why.
    pub superseded: Vec<(String, String)>,
}

const KNOWN_SECTIONS: [&str; 15] = [
    "verdict",
    "findings",
    "summary",
    "superseded checks",
    "decision",
    "rationale",
    "directives",
    "advisor verifies",
    "human decision kind",
    "assessment",
    "identified risks",
    "recommended approach",
    "required verification",
    "open questions",
    "recommendation status",
];

/// Sections of a markdown-ish reply, keyed by lowercased heading text. A
/// heading below the open section's level belongs to its body, unless it is
/// one of the sections the reply format names.
fn sections(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut current: Option<(String, String)> = None;
    let mut level = usize::MAX;
    for line in text.lines() {
        let trimmed = line.trim();
        let depth = trimmed.bytes().take_while(|b| *b == b'#').count();
        let mut opened = level;
        let heading = Some(trimmed[depth..].trim())
            .filter(|h| depth > 0 && !h.is_empty())
            .filter(|h| {
                let lower = h.trim_matches('*').to_ascii_lowercase();
                opened = depth;
                current.is_none()
                    || depth <= level
                    || KNOWN_SECTIONS.iter().any(|k| lower.starts_with(k))
            })
            .or_else(|| {
                if depth > 0 {
                    return None;
                }
                // "1. Assessment" or "**Verdict**" or "Verdict:" styles.
                let bare = trimmed
                    .trim_start_matches(|c: char| {
                        c.is_ascii_digit() || c == '.' || c == ')' || c == ' '
                    })
                    .trim_matches('*')
                    .trim();
                let lower = bare.to_ascii_lowercase();
                KNOWN_SECTIONS
                    .iter()
                    .any(|k| {
                        lower.starts_with(k)
                            && (lower.len() == k.len()
                                || lower[k.len()..].starts_with(':')
                                || lower[k.len()..].trim().is_empty()
                                || lower[k.len()..].starts_with(' ') && lower.len() - k.len() < 12)
                    })
                    .then_some(bare)
            });
        if let Some(heading) = heading {
            level = opened;
            // Text after a colon on the heading line belongs to the section.
            let (name, inline) = heading
                .split_once(':')
                .map(|(n, rest)| (n.trim(), rest.trim()))
                .unwrap_or((heading, ""));
            if let Some(done) = current.take() {
                out.push(done);
            }
            current = Some((name.to_ascii_lowercase(), inline.to_owned()));
            continue;
        }
        if let Some((_, body)) = current.as_mut() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line);
        }
    }
    if let Some(done) = current.take() {
        out.push(done);
    }
    out
}

fn section<'a>(sections: &'a [(String, String)], names: &[&str]) -> Option<&'a str> {
    sections
        .iter()
        .find(|(name, _)| names.iter().any(|n| name.starts_with(n)))
        .map(|(_, body)| body.as_str())
}

fn first_token(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase()
}

fn parse_advisor_verdict(token: &str) -> Option<AdvisorVerdict> {
    let normalized = token.replace([' ', '_'], "-");
    match normalized.as_str() {
        "proceed" | "approve" | "approved" | "accept" | "lgtm" => Some(AdvisorVerdict::Proceed),
        "revise" | "revision" | "changes-requested" | "request-changes" => {
            Some(AdvisorVerdict::Revise)
        }
        "escalate" | "escalation" | "dispute" => Some(AdvisorVerdict::Escalate),
        "authorization-concern" | "authorization" | "authorisation-concern" | "scope-concern" => {
            Some(AdvisorVerdict::AuthorizationConcern)
        }
        _ => None,
    }
}

fn parse_bullets(body: &str) -> Vec<(Option<FindingSeverity>, String)> {
    let mut items: Vec<(Option<FindingSeverity>, String)> = Vec::new();
    // Findings are also grouped under a heading per severity.
    let mut group: Option<FindingSeverity> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(severity) = group_heading(trimmed) {
            group = severity;
            continue;
        }
        let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
            .or_else(|| {
                let digits = trimmed.trim_start_matches(|c: char| c.is_ascii_digit());
                (digits.len() < trimmed.len())
                    .then(|| {
                        digits
                            .strip_prefix(". ")
                            .or_else(|| digits.strip_prefix(") "))
                    })
                    .flatten()
            })
        else {
            // Continuation of the previous bullet.
            if let Some((_, text)) = items.last_mut()
                && !trimmed.is_empty()
            {
                text.push(' ');
                text.push_str(trimmed);
            }
            continue;
        };
        let item = item.trim();
        let (severity, text) = if let Some(rest) = item.strip_prefix('[') {
            match rest.split_once(']') {
                Some((tag, text)) => (FindingSeverity::parse(tag), text.trim()),
                None => (None, item),
            }
        } else if let Some(rest) = item.strip_prefix("**[") {
            match rest.split_once("]**") {
                Some((tag, text)) => (FindingSeverity::parse(tag), text.trim()),
                None => (None, item),
            }
        } else {
            let lower = item.to_ascii_lowercase();
            let tagged = [
                "blocking:",
                "non-blocking:",
                "optional:",
                "critical:",
                "high:",
                "medium:",
                "low:",
                "nit:",
            ]
            .iter()
            .find(|t| lower.starts_with(*t))
            .map(|t| {
                (
                    FindingSeverity::parse(t.trim_end_matches(':')),
                    item[t.len()..].trim(),
                )
            });
            tagged.unwrap_or((None, item))
        };
        if text.is_empty()
            || text.eq_ignore_ascii_case("none")
            || text.eq_ignore_ascii_case("none.")
        {
            continue;
        }
        items.push((severity.or(group), text.to_owned()));
    }
    items
}

/// A line that heads a group of findings: `### Blocking`, `**Optional:**`.
/// The inner value is the severity it names, if it names one.
fn group_heading(line: &str) -> Option<Option<FindingSeverity>> {
    let marked = line.starts_with('#');
    let bare = line
        .trim_start_matches('#')
        .trim()
        .trim_matches('*')
        .trim()
        .trim_end_matches(':')
        .trim_matches('*')
        .trim();
    let severity = FindingSeverity::parse(bare).or_else(|| {
        let lower = bare.to_ascii_lowercase();
        let named = lower
            .strip_suffix(" findings")
            .or_else(|| lower.strip_suffix(" issues"))?;
        FindingSeverity::parse(named)
    });
    (marked || severity.is_some()).then_some(severity)
}

/// Reads `- C1: reason` or ``- `the check`: reason``, one per line. What
/// names no check is not read as setting one aside.
fn parse_superseded(body: &str) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = Vec::new();
    for line in body.lines() {
        let line = line.replace("**", "");
        let trimmed = line.trim();
        let item = trimmed.trim_start_matches(['-', '*', '•', ' ', '[', '(']);
        let quoted = item.strip_prefix('`').unwrap_or(item);
        let digits = quoted
            .strip_prefix(['C', 'c'])
            .map(|rest| rest.bytes().take_while(u8::is_ascii_digit).count())
            .filter(|digits| *digits > 0);
        let (name, rest) = if let Some(digits) = digits {
            let (tag, rest) = quoted.split_at(1 + digits);
            (tag, rest.strip_prefix('`').unwrap_or(rest))
        } else if let Some((name, rest)) = item
            .strip_prefix('`')
            .and_then(|inner| inner.split_once('`'))
        {
            (name, rest)
        } else {
            // The rest of the reason before it.
            if let Some((_, reason)) = items.last_mut()
                && !trimmed.is_empty()
            {
                reason.push(' ');
                reason.push_str(trimmed);
            }
            continue;
        };
        let reason = rest
            .trim_start_matches(|c: char| c.is_whitespace() || "]):-–—".contains(c))
            .trim();
        items.push((name.trim().to_owned(), reason.to_owned()));
    }
    items
}

/// Reads an Advisor reply in the 3.0 format or the older six-section format.
pub fn parse_advisor_reply(text: &str) -> ParsedAdvice {
    let secs = sections(text);
    let verdict = section(&secs, &["verdict", "recommendation status"])
        .and_then(|body| parse_advisor_verdict(&first_token(body)))
        .or_else(|| {
            // A labelled line anywhere.
            text.lines().rev().find_map(|line| {
                let lower = line.to_ascii_lowercase();
                let rest = lower
                    .split_once("recommendation status:")
                    .or_else(|| lower.split_once("verdict:"))
                    .map(|(_, rest)| rest)?;
                parse_advisor_verdict(
                    rest.trim()
                        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                        .trim_end_matches('.'),
                )
            })
        })
        .unwrap_or(AdvisorVerdict::Unavailable);
    let mut findings = Vec::new();
    for body in [
        section(&secs, &["findings"]),
        section(&secs, &["identified risks", "risks"]),
    ]
    .into_iter()
    .flatten()
    {
        findings.extend(parse_bullets(body));
    }
    if findings.is_empty()
        && let Some(prose) = section(&secs, &["findings"]).map(str::trim).filter(|p| {
            let word = p.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            !word.is_empty()
                && !["none", "no findings", "n/a", "nothing"]
                    .iter()
                    .any(|none| word.eq_ignore_ascii_case(none))
        })
    {
        // Written as a paragraph instead of a list: still a finding.
        findings.push((None, clip(prose, 4_000)));
    }
    // Asking for changes without saying which is not an answer the Coder can
    // act on, and must not pass for approval; the Advisor is asked again.
    let verdict = if verdict == AdvisorVerdict::Revise && findings.is_empty() {
        AdvisorVerdict::Unavailable
    } else {
        verdict
    };
    // Untagged items are blocking when the Advisor wants changes and
    // non-blocking otherwise; a reviewer that asks for revision means it.
    let any_blocking = findings
        .iter()
        .any(|(s, _)| *s == Some(FindingSeverity::Blocking));
    let default_severity =
        if matches!(verdict, AdvisorVerdict::Revise | AdvisorVerdict::Escalate) && !any_blocking {
            FindingSeverity::Blocking
        } else {
            FindingSeverity::NonBlocking
        };
    let findings: Vec<(FindingSeverity, String)> = findings
        .into_iter()
        .map(|(severity, text)| (severity.unwrap_or(default_severity), text))
        .collect();
    let summary = section(&secs, &["summary", "assessment"])
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| clip(text.trim(), 1_200));
    ParsedAdvice {
        verdict,
        summary: clip(&summary, 2_000),
        findings,
        superseded: section(&secs, &["superseded"])
            .map(parse_superseded)
            .unwrap_or_default(),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedDecision {
    pub verdict: LeadVerdict,
    pub rationale: String,
    pub directives: Vec<String>,
    pub advisor_verifies: Option<bool>,
    pub human_kind: Option<HumanRequestKind>,
}

fn parse_human_kind(token: &str) -> Option<HumanRequestKind> {
    match token.replace([' ', '_'], "-").as_str() {
        "scope-expansion" | "scope" => Some(HumanRequestKind::ScopeExpansion),
        "additional-expenditure" | "expenditure" | "budget" | "spending" => {
            Some(HumanRequestKind::AdditionalExpenditure)
        }
        "external-action" | "external" => Some(HumanRequestKind::ExternalAction),
        "destructive-action" | "destructive" => Some(HumanRequestKind::DestructiveAction),
        "missing-credentials" | "credentials" => Some(HumanRequestKind::MissingCredentials),
        "unavailable-infrastructure" | "infrastructure" => {
            Some(HumanRequestKind::UnavailableInfrastructure)
        }
        "safety-or-authorization-concern"
        | "safety"
        | "authorization"
        | "authorization-concern" => Some(HumanRequestKind::SafetyOrAuthorizationConcern),
        "unrecoverable-condition" | "unrecoverable" => {
            Some(HumanRequestKind::UnrecoverableCondition)
        }
        _ => None,
    }
}

/// Reads an Engineering Lead reply. An unreadable decision is `Unavailable`.
pub fn parse_lead_reply(text: &str) -> ParsedDecision {
    let secs = sections(text);
    let verdict = section(&secs, &["decision", "verdict"])
        .and_then(|body| LeadVerdict::parse(&first_token(body).replace('-', " ")))
        .or_else(|| {
            text.lines().find_map(|line| {
                let lower = line.to_ascii_lowercase();
                let (_, rest) = lower.split_once("decision:")?;
                LeadVerdict::parse(
                    rest.trim()
                        .trim_matches(|c: char| !c.is_ascii_alphanumeric()),
                )
            })
        })
        .unwrap_or(LeadVerdict::Unavailable);
    let rationale = section(&secs, &["rationale", "reasoning"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let directives = section(&secs, &["directives", "instructions", "corrective actions"])
        .map(|body| {
            let bullets = parse_bullets(body);
            if bullets.is_empty() {
                body.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("none"))
                    .map(str::to_owned)
                    .collect()
            } else {
                bullets.into_iter().map(|(_, text)| text).collect()
            }
        })
        .unwrap_or_default();
    let advisor_verifies =
        section(&secs, &["advisor verifies"]).and_then(|body| match first_token(body).as_str() {
            "yes" | "true" | "required" => Some(true),
            "no" | "false" | "not" => Some(false),
            _ => None,
        });
    let human_kind = section(&secs, &["human decision kind", "human kind"])
        .and_then(|body| parse_human_kind(&first_token(body)));
    ParsedDecision {
        verdict,
        rationale: clip(&rationale, 4_000),
        directives,
        advisor_verifies,
        human_kind,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoderMarkers {
    pub claim: Option<CompletionClaim>,
    pub disagreement: Option<String>,
    pub phase_completions: Vec<String>,
}

/// The reply without fenced code, where a marker is an example.
fn without_code(text: &str) -> String {
    let mut fenced = false;
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            out.push_str(line);
            out.push('\n');
        }
    }
    // An unclosed fence would hide the rest of the reply.
    if fenced { text.to_owned() } else { out }
}

/// Where `marker` stands as a statement: at the start or the end of a line,
/// not quoted in the middle of a sentence about it.
fn find_marker(text: &str, marker: &str) -> Option<usize> {
    let mut found = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let bare = line.trim().trim_matches(['*', '_']).trim();
        if (bare.starts_with(marker) || bare.ends_with(marker))
            && let Some(at) = line.find(marker)
        {
            found = Some(offset + at);
        }
        offset += line.len();
    }
    found
}

/// Reads the markers a Coder reply may carry. The last one stands.
pub fn parse_coder_markers(text: &str) -> CoderMarkers {
    let mut markers = CoderMarkers::default();
    let text = without_code(text);
    let text = text.as_str();
    let blocked = find_marker(text, BLOCKED_MARKER);
    let complete = find_marker(text, COMPLETE_MARKER);
    if let Some(at) = blocked.filter(|at| complete.is_none_or(|c| c < *at)) {
        let after = text[at + BLOCKED_MARKER.len()..].trim();
        let reason = if after.is_empty() {
            // The paragraph before the marker.
            text[..at].trim().rsplit("\n\n").next().unwrap_or_default()
        } else {
            after
        };
        let reason = clip(reason.trim(), 2_000);
        markers.claim = Some(CompletionClaim::Blocked {
            reason: if reason.is_empty() {
                "no reason given".to_owned()
            } else {
                reason
            },
        });
    } else if complete.is_some() {
        markers.claim = Some(CompletionClaim::Complete);
    }
    if let Some(start) = text.find(DISAGREE_OPEN) {
        let rest = &text[start + DISAGREE_OPEN.len()..];
        let body = rest
            .find(DISAGREE_CLOSE)
            .map(|end| &rest[..end])
            .unwrap_or(rest);
        let body = body.trim();
        if !body.is_empty() {
            markers.disagreement = Some(clip(body, 4_000));
        }
    }
    let mut rest = text;
    while let Some(start) = rest.find(PHASE_OPEN) {
        let after = &rest[start + PHASE_OPEN.len()..];
        let Some(end) = after.find(PHASE_CLOSE) else {
            break;
        };
        let id = after[..end].trim();
        if !id.is_empty() && !markers.phase_completions.iter().any(|p| p == id) {
            markers.phase_completions.push(id.to_owned());
        }
        rest = &after[end + PHASE_CLOSE.len()..];
    }
    markers
}

/// A one-line label for a temporary kind, for the sidebar.
pub fn temporary_label(kind: TemporaryKind) -> &'static str {
    kind.title()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission::{
        Assignment, AssignmentKind, AssignmentOrigin, Dispute, DisputeStatus, Review,
    };

    fn no_texts(_: u64) -> Option<String> {
        None
    }

    #[test]
    fn advisor_reply_in_new_format() {
        let parsed = parse_advisor_reply(
            "## Verdict\nrevise\n\n## Findings\n- [blocking] The parser panics on empty input.\n  Seen in `parse_line`.\n- [non-blocking] Rename `x`.\n- [optional] Consider a builder.\n\n## Summary\nLooked at the parser and its tests.\n",
        );
        assert_eq!(parsed.verdict, AdvisorVerdict::Revise);
        assert_eq!(parsed.findings.len(), 3);
        assert_eq!(parsed.findings[0].0, FindingSeverity::Blocking);
        assert!(parsed.findings[0].1.contains("Seen in"));
        assert_eq!(parsed.findings[2].0, FindingSeverity::Optional);
        assert_eq!(parsed.summary, "Looked at the parser and its tests.");
    }

    #[test]
    fn superseded_checks_are_read_with_their_reasons() {
        let parsed = parse_advisor_reply(
            "## Verdict\nproceed\n\n## Findings\nnone\n\n## Summary\nFine.\n\n## Superseded checks\n- C1: `p.c` was a throwaway probe\n  that the suite covers\n- **[C2]** \u{2014} mistyped\n- `cc && ./probe`: replaced\n- C3\n",
        );
        assert_eq!(parsed.verdict, AdvisorVerdict::Proceed);
        assert_eq!(parsed.summary, "Fine.");
        let read: Vec<(&str, &str)> = parsed
            .superseded
            .iter()
            .map(|(check, why)| (check.as_str(), why.as_str()))
            .collect();
        assert_eq!(
            read,
            [
                ("C1", "`p.c` was a throwaway probe that the suite covers"),
                ("C2", "mistyped"),
                ("cc && ./probe", "replaced"),
                ("C3", ""),
            ]
        );
        for nothing in ["none", "None.", "- none", ""] {
            assert!(parse_superseded(nothing).is_empty(), "{nothing}");
        }
    }

    #[test]
    fn briefs_name_every_reason_and_who_starts_what() {
        use crate::mission::{BlockerKind, VerificationBlocker};
        let mut mission = Mission::new("/w", "Build it.", 1);
        let id = 24;
        mission.assignments.push(Assignment {
            id,
            title: "Build it".into(),
            ..Assignment::default()
        });
        mission.current_assignment = Some(id);
        let probe = VerificationBlocker {
            kind: BlockerKind::FailedEarlier,
            check: "cc && ./probe".into(),
            changes_since: 19,
            last_run_at_ms: 3,
            detail: String::new(),
        };
        mission.assignment_mut(id).unwrap().open_failures = Some(vec![probe.clone()]);
        // More runs than any brief has room for, none of them the reason.
        mission.verifications.push(VerificationRecord {
            id: 41,
            assignment_id: id,
            outcome: VerificationOutcome::Failed,
            detail: "`make test`: passed; current\n".repeat(400),
            blockers: vec![probe],
            finished_at_ms: Some(4),
            ..VerificationRecord::default()
        });
        let policy = Policy::default();
        let reason = "`cc && ./probe`: FAILED on its last run, before the last 19 file change(s)";
        let lead = lead_brief(
            &mission,
            &DecisionTrigger::VerificationFailure { assignment_id: id },
            &policy,
            &no_texts,
        );
        assert!(lead.contains(reason), "{lead}");
        for verdict in LeadVerdict::ALL {
            assert!(
                lead.contains(&format!("- `{}`:", verdict.as_str())),
                "{verdict:?} is not offered"
            );
        }
        let coder = coder_brief(
            &mission,
            &DispatchKind::CoderFixVerification {
                assignment_id: id,
                verification_id: 41,
            },
            &policy,
            &CoderContext::default(),
            &no_texts,
        );
        assert!(coder.contains(reason), "{coder}");
        assert!(coder.contains("GoshCoder alone starts Advisor reviews"));
        let review = |purpose| {
            advisor_brief(
                &mission,
                &DispatchKind::AdvisorReview {
                    assignment_id: id,
                    round: 1,
                    purpose,
                },
                &policy,
                &ReviewEvidence::default(),
                &no_texts,
            )
        };
        let diagnostic = review(ReviewPurpose::Diagnostic);
        assert!(diagnostic.contains("- C1: `cc && ./probe`"), "{diagnostic}");
        assert!(diagnostic.contains("## Superseded checks"));
        assert!(!review(ReviewPurpose::Completion).contains("## Superseded checks"));
    }

    #[test]
    fn every_role_is_told_that_requirements_outrank_reviews() {
        let mut mission = fixture();
        let policy = Policy::default();
        let none = |_: u64| None;
        let revise = coder_brief(
            &mission,
            &DispatchKind::CoderRevise {
                assignment_id: 1,
                review_id: 2,
            },
            &policy,
            &CoderContext::default(),
            &none,
        );
        assert!(revise.contains("The review does not outrank what the project owner authorized"));
        // Work an audit asked for is no revision; the rule holds there too.
        let work = coder_brief(
            &mission,
            &DispatchKind::CoderWork {
                assignment_id: 1,
                resumed: false,
            },
            &policy,
            &CoderContext::default(),
            &none,
        );
        assert!(work.contains("never reword, weaken or remove what it requires"));

        let change = crate::mission::RequirementChange::between(
            "ROADMAP.md",
            "- accepts 1\n- kept",
            "- kept\n- rejects 1",
        );
        mission.assignments[0].requirement_changes = vec![change.clone()];
        let review = advisor_brief(
            &mission,
            &DispatchKind::AdvisorReview {
                assignment_id: 1,
                round: 1,
                purpose: ReviewPurpose::Completion,
            },
            &policy,
            &ReviewEvidence::default(),
            &none,
        );
        assert!(review.contains("they outrank your judgment"));
        assert!(
            review.contains("`ROADMAP.md`:\n- was: - accepts 1\n- now: - rejects 1"),
            "{review}"
        );

        mission.disputes.push(crate::mission::Dispute {
            id: 77,
            assignment_id: 1,
            reason: DisputeReason::RequirementChange,
            review_id: Some(2),
            requirement_changes: vec![change],
            ..Default::default()
        });
        let lead = lead_brief(
            &mission,
            &DecisionTrigger::Dispute { dispute_id: 77 },
            &policy,
            &none,
        );
        assert!(lead.contains("### What was changed"));
        assert!(lead.contains("- was: - accepts 1"));
        assert!(lead.contains("Judge the review against the authorized text"));
    }

    #[test]
    fn an_outdated_pass_is_not_shown_as_one_that_counts() {
        let mission = fixture();
        let record = VerificationRecord {
            outcome: VerificationOutcome::Passed,
            outdated_at_ms: Some(5),
            ..VerificationRecord::default()
        };
        assert!(verification_summary(&mission, &record, 100).contains("does not count"));
    }

    #[test]
    fn advisor_reply_in_legacy_six_section_format() {
        let parsed = parse_advisor_reply(
            "1. Assessment\nReviewed kernel/paging.c: the page-table base misses alignment validation.\n\n2. Identified risks\n- Missing ALIGN_4K guard can trigger a boot fault.\n\n3. Recommended approach\nAdd the guard.\n\n4. Required verification\nBoot test.\n\n5. Open questions\nNone.\n\n6. Recommendation status: revise",
        );
        assert_eq!(parsed.verdict, AdvisorVerdict::Revise);
        assert_eq!(parsed.findings.len(), 1);
        assert_eq!(
            parsed.findings[0].0,
            FindingSeverity::Blocking,
            "untagged risks block when the verdict is revise"
        );
        assert!(parsed.summary.starts_with("Reviewed kernel/paging.c"));
        let proceed = parse_advisor_reply(
            "1. Assessment\nFine.\n\n2. Identified risks\n- Could be faster.\n\n6. Recommendation status: proceed",
        );
        assert_eq!(proceed.verdict, AdvisorVerdict::Proceed);
        assert_eq!(proceed.findings[0].0, FindingSeverity::NonBlocking);
    }

    #[test]
    fn advisor_reply_without_a_verdict_is_unavailable() {
        let parsed = parse_advisor_reply("Looks fine to me, nice work.");
        assert_eq!(parsed.verdict, AdvisorVerdict::Unavailable);
        let parsed =
            parse_advisor_reply("**Verdict:** authorization-concern\n\nThis pushes to a remote.");
        assert_eq!(parsed.verdict, AdvisorVerdict::AuthorizationConcern);
    }

    #[test]
    fn lead_reply_parses_decision_directives_and_human_kind() {
        let parsed = parse_lead_reply(
            "## Decision\ncorrective-work\n\n## Rationale\nThe Advisor is right about the race.\n\n## Directives\n- Guard the queue with the existing mutex.\n- Add a test that reproduces the interleaving.\n\n## Advisor verifies\nyes\n",
        );
        assert_eq!(parsed.verdict, LeadVerdict::PerformCorrectiveWork);
        assert_eq!(parsed.directives.len(), 2);
        assert_eq!(parsed.advisor_verifies, Some(true));
        let human = parse_lead_reply(
            "Decision: request-human\nRationale: the roadmap excludes flashing hardware.\n## Human decision kind\ndestructive-action\n",
        );
        assert_eq!(human.verdict, LeadVerdict::RequestHumanAuthorization);
        assert_eq!(human.human_kind, Some(HumanRequestKind::DestructiveAction));
        let bad = parse_lead_reply("I think you should probably keep going.");
        assert_eq!(bad.verdict, LeadVerdict::Unavailable);
        let spaced = parse_lead_reply("## Decision\n**Perform corrective work**\n## Rationale\nx");
        assert_eq!(spaced.verdict, LeadVerdict::PerformCorrectiveWork);
    }

    #[test]
    fn coder_markers_are_read() {
        let markers = parse_coder_markers(
            "Done. Tests pass.\n<phase-complete>p1</phase-complete>\n<phase-complete>p2</phase-complete>\n<promise>COMPLETE</promise>\n",
        );
        assert_eq!(markers.claim, Some(CompletionClaim::Complete));
        assert_eq!(markers.phase_completions, vec!["p1", "p2"]);
        let blocked = parse_coder_markers(
            "I cannot flash the device.\n\n<promise>BLOCKED</promise>\nPhysical hardware flash is excluded by the roadmap.",
        );
        assert!(
            matches!(blocked.claim, Some(CompletionClaim::Blocked { ref reason }) if reason.starts_with("Physical hardware"))
        );
        let disagree = parse_coder_markers(
            "<disagree>The lock is required; see the test in tests/race.rs.</disagree>",
        );
        assert_eq!(
            disagree.disagreement.as_deref(),
            Some("The lock is required; see the test in tests/race.rs.")
        );
    }

    fn fixture() -> Mission {
        let mut mission = Mission::new("/w", "# Build it\nAll of it.", 1);
        mission.progress_file = Some(".ralph/mission.md".into());
        mission
            .authorization
            .exclusions
            .push("no physical hardware flash".into());
        mission.authorization.git_mode = crate::mission::GitMode::LocalCheckpoints;
        mission.assignments.push(Assignment {
            id: 1,
            kind: Some(AssignmentKind::Parent),
            origin: Some(AssignmentOrigin::Objective),
            title: "Build it".into(),
            instructions: "All of it.".into(),
            coder_turns: 3,
            last_summary: "Wrote the parser.".into(),
            ..Assignment::default()
        });
        mission.current_assignment = Some(1);
        mission.reviews.push(Review {
            id: 2,
            assignment_id: Some(1),
            round: 1,
            verdict: AdvisorVerdict::Revise,
            summary: "Parser panics.".into(),
            journal_seq: Some(7),
            ..Review::default()
        });
        mission.disputes.push(Dispute {
            id: 3,
            assignment_id: 1,
            reason: DisputeReason::RepeatedObjection,
            review_id: Some(2),
            advisor_position: "Parser panics.".into(),
            coder_position: "It cannot receive empty input.".into(),
            status: DisputeStatus::Open,
            ..Dispute::default()
        });
        mission.next_id = 10;
        mission
    }

    #[test]
    fn coder_brief_carries_mission_assignment_boundaries_and_markers() {
        let mission = fixture();
        let policy = Policy::default();
        let context = CoderContext {
            fresh_session: true,
            recent_events: vec!["dispatch coder".into()],
            ..CoderContext::default()
        };
        let brief = coder_brief(
            &mission,
            &DispatchKind::CoderRevise {
                assignment_id: 1,
                review_id: 2,
            },
            &policy,
            &context,
            &|seq| (seq == 7).then(|| "FULL REVIEW TEXT".to_owned()),
        );
        assert!(brief.contains("# Mission: Build it"));
        assert!(brief.contains(&mission.id));
        assert!(brief.contains("## Objective (complete"));
        assert!(brief.contains("Current assignment #1"));
        assert!(brief.contains("FULL REVIEW TEXT"));
        assert!(brief.contains("no physical hardware flash"));
        assert!(brief.contains("do not ask whether to commit"));
        assert!(brief.contains(COMPLETE_MARKER));
        assert!(brief.contains(BLOCKED_MARKER));
        assert!(brief.contains(".ralph/mission.md"));
        // A continuation in the same session does not repeat the objective.
        let later = coder_brief(
            &mission,
            &DispatchKind::CoderWork {
                assignment_id: 1,
                resumed: true,
            },
            &policy,
            &CoderContext::default(),
            &no_texts,
        );
        assert!(!later.contains("## Objective (complete"));
        assert!(later.contains("Continue the assignment"));
    }

    #[test]
    fn findings_under_severity_headings_are_read_with_their_severity() {
        let reply = "## Verdict\nrevise\n\n## Findings\n### Blocking\n- Loses data when the disk is full\n\n### Non-blocking findings\n- Rename the helper\n\n## Summary\nNot yet.";
        let parsed = parse_advisor_reply(reply);
        assert_eq!(parsed.verdict, AdvisorVerdict::Revise);
        assert_eq!(
            parsed.findings,
            vec![
                (
                    FindingSeverity::Blocking,
                    "Loses data when the disk is full".to_owned()
                ),
                (FindingSeverity::NonBlocking, "Rename the helper".to_owned()),
            ]
        );
        assert_eq!(parsed.summary, "Not yet.");
    }

    #[test]
    fn a_revision_request_never_reads_as_approval() {
        let prose = parse_advisor_reply(
            "## Verdict\nrevise\n\n## Findings\nThe parser accepts trailing garbage.\n\n## Summary\nx",
        );
        assert_eq!(prose.verdict, AdvisorVerdict::Revise);
        assert_eq!(prose.findings.len(), 1);
        assert_eq!(prose.findings[0].0, FindingSeverity::Blocking);
        let empty = parse_advisor_reply("## Verdict\nrevise\n\n## Findings\nNone.\n");
        assert_eq!(empty.verdict, AdvisorVerdict::Unavailable);
    }

    #[test]
    fn a_marker_talked_about_is_not_a_claim() {
        let claim = |text: &str| parse_coder_markers(text).claim;
        assert_eq!(
            claim("I will not output `<promise>COMPLETE</promise>` yet; tests still fail."),
            None
        );
        assert_eq!(
            claim("Example:\n```\n<promise>COMPLETE</promise>\n```\nMore to do."),
            None
        );
        assert_eq!(
            claim("All done, tests pass. <promise>COMPLETE</promise>"),
            Some(CompletionClaim::Complete)
        );
        assert_eq!(
            claim(
                "Nothing needs `<promise>BLOCKED</promise>` here now.\n\n<promise>COMPLETE</promise>"
            ),
            Some(CompletionClaim::Complete)
        );
        assert_eq!(
            claim("I need a signing key.\n\n<promise>BLOCKED</promise>"),
            Some(CompletionClaim::Blocked {
                reason: "I need a signing key.".to_owned()
            })
        );
    }

    #[test]
    fn advisor_and_lead_briefs_state_roles_and_formats() {
        let mission = fixture();
        let policy = Policy::default();
        let advisor = advisor_brief(
            &mission,
            &DispatchKind::AdvisorReview {
                assignment_id: 1,
                round: 2,
                purpose: ReviewPurpose::Revision,
            },
            &policy,
            &ReviewEvidence {
                changed_files: vec!["src/parser.rs".into()],
                diff_stat: " 1 file changed".into(),
                ..ReviewEvidence::default()
            },
            &no_texts,
        );
        assert!(advisor.contains("You are the Advisor"));
        assert!(advisor.contains("round 2"));
        assert!(advisor.contains("src/parser.rs"));
        assert!(advisor.contains("## Verdict"));
        assert!(advisor.contains("never to the project owner"));
        let lead = lead_brief(
            &mission,
            &DecisionTrigger::Dispute { dispute_id: 3 },
            &policy,
            &|seq| (seq == 7).then(|| "FULL REVIEW TEXT".to_owned()),
        );
        assert!(lead.contains("You are the Engineering Lead"));
        assert!(lead.contains("Technical dispute #3"));
        assert!(lead.contains("FULL REVIEW TEXT"));
        assert!(lead.contains("It cannot receive empty input."));
        assert!(lead.contains("## Decision"));
        assert!(lead.contains("cannot widen scope"));
        let audit = advisor_brief(
            &mission,
            &DispatchKind::AdvisorAudit,
            &policy,
            &ReviewEvidence::default(),
            &no_texts,
        );
        assert!(audit.contains("## Independent audit"));
    }
}
